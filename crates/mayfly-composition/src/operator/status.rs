//! What `status`, `pool list` and `vm list` answer: the wire's read models
//! ([`super::wire`]) from the control plane's views (`mayfly_control::queries::fleet`, the
//! `HostRun` state) and the start-up sizing. Pure functions of what was read, so each mapping
//! is pinned without a daemon.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mayfly_control::projection::views::{
    AttemptRow, PendingEffectRow, PlacementRow, QuarantineCaseRow, Removal,
};
use mayfly_control::queries::FleetView;
use mayfly_control::unknown::limited;
use mayfly_control_domain::Aggregate;
use mayfly_control_domain::attempt::{QUESTIONS, Reobserve};
use mayfly_control_domain::host::Host;
use mayfly_control_domain::image::digest12;
use mayfly_control_domain::operations::hostrun::{HostRunState, RunPhase, SafeModeReason};
use mayfly_control_domain::operations::quarantine::Disposition;
use mayfly_control_domain::placement::policy::next_try;
use mayfly_control_domain::pool::Pool;
use mayfly_domain::{AttemptId, Millis};
use mayfly_protocol::{OpenBy, OpenEffect, OpenTarget};

use super::wire::{
    AttemptStatus, Desync, FolderVms, HeldBy, HostStatus, HostWait, ImageOnHost, OpenCase,
    PoolOnHost, PoolStatus, ProviderLimited, QuarantinedVm, RunStatus, SilentGuest, SizingValue,
    Tripped, UnreadFolder, Vm, desync_note,
};
use crate::sizing::SizingReport;
use crate::tart_folders::{Folders, waited_for};

/// The instance a projection row key of `A`'s streams names (`pool-mac` → `mac`).
fn instance_of<A: Aggregate>(key: &str) -> Option<&str> {
    key.strip_prefix(&format!("{}-", A::NAME.replace('_', "-")))
}

/// A `snake_case` serde form, without its quotes.
pub(crate) fn code<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        Ok(other) => other.to_string(),
        Err(_) => String::from("unknown"),
    }
}

/// The run's part of a status. Pinned by
/// `tests::should_name_the_phase_and_the_safe_mode_reason_when_a_run_is_mapped`.
#[must_use]
pub fn run(state: &HostRunState, ready: bool, cleanup: bool) -> RunStatus {
    let phase = match state.phase {
        RunPhase::NotStarted => "not_started",
        RunPhase::Starting => "starting",
        RunPhase::Recovering => "recovering",
        RunPhase::Operating => "operating",
        RunPhase::ShuttingDown => "shutting_down",
        RunPhase::Ended => "ended",
    };
    RunStatus {
        number: state.run_no,
        epoch: state.epoch.get(),
        phase: phase.to_owned(),
        ready,
        cleanup: cleanup && !ready && state.safe_mode.is_none(),
        safe_mode: state.safe_mode.map(|safe| {
            match safe.reason {
                SafeModeReason::EpochBelowFloor => "epoch_below_floor",
                SafeModeReason::UnknownEventKind => "unknown_event_kind",
                SafeModeReason::VerificationFailed => "verification_failed",
                SafeModeReason::CrashLoop => "crash_loop",
            }
            .to_owned()
        }),
        safe_mode_detail: None,
        unnoted: None,
    }
}

/// The sizing values as the start-up report has them.
#[must_use]
pub fn sizing(report: &SizingReport) -> Vec<SizingValue> {
    report
        .values
        .iter()
        .map(|sized| SizingValue {
            key: sized.key.to_owned(),
            value: sized.value.to_string(),
            source: sized.source.as_str().to_owned(),
            reason: sized.reason.map(str::to_owned),
        })
        .collect()
}

/// Every pool of `view`, by name, each with its place on every host (VER-09's signal). Pinned
/// by `tests::should_show_a_pool_admitted_on_a_host_when_its_terms_are_open_and_its_base_is_materialised`.
#[must_use]
pub fn pools(view: &FleetView) -> Vec<PoolStatus> {
    let mut out: Vec<PoolStatus> = view
        .pools
        .iter()
        .filter_map(|(key, row)| {
            let name = instance_of::<Pool>(key)?;
            let hosts = view
                .hosts
                .iter()
                .filter_map(|(host_key, host)| {
                    let id = instance_of::<Host>(host_key)?;
                    let placement = row.image_pin.as_ref().and_then(|pin| {
                        view.placements
                            .values()
                            .find(|p| p.host_id.as_str() == id && &p.digest == pin)
                            .map(|p| p.phase.clone())
                    });
                    let leases = view.leases.get(host_key).map_or(0, |slots| {
                        slots.iter().filter(|s| s.pool.as_str() == name).count()
                    });
                    Some(PoolOnHost {
                        host: id.to_owned(),
                        terms_open: host.terms.iter().any(|t| t.pool.as_str() == name && t.open),
                        placement,
                        leases: u32::try_from(leases).unwrap_or(u32::MAX),
                    })
                })
                .collect();
            Some(PoolStatus {
                name: name.to_owned(),
                mode: row.mode.clone(),
                image: row.image_pin.as_ref().map(|d| d.as_str().to_owned()),
                max_running: row.max_running,
                min_prepared: row.min_prepared,
                tripped: row
                    .tripped
                    .iter()
                    .map(|t| Tripped {
                        digest: t.digest.as_str().to_owned(),
                        at: t.at.get(),
                    })
                    .collect(),
                hosts,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// What the host's last listing had.
#[derive(Debug, Clone, Default)]
pub struct Listed {
    /// What was still at work on an image or a base.
    pub open: Vec<OpenEffect>,
    /// Its VMs.
    pub vms: BTreeSet<String>,
}

/// The part of `row` that needs a look at `now`, with what the last listing has of its image and bases;
/// `None` when nothing does. What only a pin would bring about is left out of an image that no pool pins,
/// and a leftover that is gone too, or nothing could end the warning. Pinned by
/// `tests::should_show_an_image_only_when_it_needs_a_look` and
/// `tests::should_show_nothing_of_an_image_when_nothing_can_come_of_it`.
fn image(row: &PlacementRow, pinned: bool, listed: &Listed, now: Millis) -> Option<ImageOnHost> {
    // every base of an image has its digest in the name
    let bases = format!("mfb-{}-", digest12(&row.digest));
    let held_by: Vec<HeldBy> = listed
        .open
        .iter()
        .filter_map(|effect| {
            let base = match &effect.on {
                OpenTarget::Image(digest) if *digest == row.digest => None,
                OpenTarget::Base(name) if name.as_str().starts_with(&bases) => {
                    Some(name.as_str().to_owned())
                }
                OpenTarget::Image(_) | OpenTarget::Base(_) => return None,
            };
            let (by, pid) = match effect.by {
                OpenBy::Queue => ("queue", None),
                OpenBy::Process { pid } => ("process", pid),
            };
            let by = by.to_owned();
            Some(HeldBy { base, by, pid })
        })
        .collect();
    // what is queued beside a directive is that directive's own work
    let is_held = held_by
        .iter()
        .any(|held| held.by == "process" || row.pending.is_none());
    // whether another try is to come: a pull or a build needs a pin, and an eviction none
    let goes_on = match row.phase.as_str() {
        "evicting" => true,
        "materialised" => !pinned || row.wanted != row.base,
        _ => pinned,
    };
    let waiting = row.waiting.filter(|_| goes_on);
    let stall = row.stall.as_ref().filter(|_| goes_on);
    let waiting_for_host = waiting.map(|wait| HostWait {
        reason: wait.reason.code().to_owned(),
        dimension: wait.dimension.map(|d| d.code().to_owned()),
        since: wait.since.get(),
        declines: wait.declines,
    });
    let next_try_in_secs = next_try(waiting, stall)
        .filter(|at| row.pending.is_none() && *at > now)
        .map(|at| at.get().saturating_sub(now.get()).div_ceil(1_000));
    let left_behind: Vec<String> = row
        .left_behind
        .iter()
        .filter(|name| listed.vms.contains(*name))
        .cloned()
        .collect();
    let unknown_since = row.pending.and_then(|p| p.unknown_since).map(Millis::get);
    let needs_a_look = waiting_for_host.is_some()
        || stall.is_some()
        || unknown_since.is_some()
        || is_held
        || !left_behind.is_empty()
        || (pinned && row.phase == "failed");
    needs_a_look.then(|| ImageOnHost {
        image: row.digest.as_str().to_owned(),
        phase: row.phase.clone(),
        pinned,
        waiting_for_host,
        unknown_since,
        fruitless_tries: stall.map(|stall| stall.tries),
        next_try_in_secs,
        left_behind,
        held_by,
    })
}

/// Every host of `view`, by id, with its placements of unknown outcome counted and its images that
/// need a look at `now`, by the last listing. Pinned by
/// `tests::should_count_a_hosts_placements_of_unknown_outcome_when_hosts_are_mapped`.
#[must_use]
pub fn hosts(view: &FleetView, listed: &Listed, now: Millis) -> Vec<HostStatus> {
    let mut out: Vec<HostStatus> = view
        .hosts
        .iter()
        .filter_map(|(key, row)| {
            let host = instance_of::<Host>(key)?;
            let unknown = view
                .placements
                .values()
                .filter(|p| p.host_id.as_str() == host)
                .filter(|p| {
                    p.pending
                        .is_some_and(|pending| pending.unknown_since.is_some())
                })
                .count();
            Some(HostStatus {
                host: host.to_owned(),
                admission_open: row.admission_open,
                drain: row.drain.clone(),
                leases: u32::try_from(view.leases.get(key).map_or(0, Vec::len)).unwrap_or(u32::MAX),
                unknown_placements: u32::try_from(unknown).unwrap_or(u32::MAX),
                failing_listing: None,
                images: view
                    .placements
                    .values()
                    .filter(|p| p.host_id.as_str() == host)
                    .filter_map(|p| {
                        let mut pools = view.pools.values();
                        let pinned = pools.any(|pool| pool.image_pin.as_ref() == Some(&p.digest));
                        image(p, pinned, listed, now)
                    })
                    .collect(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.host.cmp(&b.host));
    out
}

/// The attempts' counts and desyncs, the effects of unknown outcome, and what waits for a
/// person: the open cases, the ones whose delete was cut off, and the effects the provider cannot
/// answer, as `now` has them. Pinned by
/// `tests::should_name_a_desync_in_plain_words_when_a_vm_vanished`,
/// `should_show_the_open_cases_and_what_the_provider_cannot_answer_when_attempts_are_mapped` and
/// `should_ask_for_the_delete_again_when_it_was_cut_off`.
#[must_use]
pub fn attempts(
    view: &FleetView,
    effects: &[PendingEffectRow],
    cases: &BTreeMap<AttemptId, QuarantineCaseRow>,
    now: Millis,
    folders: &Folders,
) -> AttemptStatus {
    let unknown = effects.iter().filter(|e| e.unknown_since.is_some()).count();
    let mut by_phase: BTreeMap<String, u32> = BTreeMap::new();
    let mut desync = Vec::new();
    for row in view.attempts.values() {
        *by_phase.entry(row.phase.clone()).or_default() += 1;
        if let Some(found) = row.desync {
            let discovered_by = code(&found);
            desync.push(Desync {
                attempt: row.attempt_id.to_string(),
                pool: row.pool.as_str().to_owned(),
                vm: row.vm_name.to_string(),
                note: desync_note(&discovered_by),
                discovered_by,
            });
        }
    }
    AttemptStatus {
        by_phase,
        unknown_effects: u32::try_from(unknown).unwrap_or(u32::MAX),
        desync,
        quarantine_cases: cases
            .values()
            .filter(|case| {
                case.open
                    || view
                        .attempts
                        .get(&case.attempt_id)
                        .is_some_and(|attempt| cut_off(case, attempt))
            })
            .map(|case| OpenCase {
                attempt: case.attempt_id.to_string(),
                reason: code(&case.reason),
                opened_at: case.opened_at.get(),
                level: case.escalation.map(|level| code(&level)),
                resolution: case.resolution.map(|resolution| code(&resolution)),
            })
            .collect(),
        provider_limited: limited(effects, Reobserve::default(), now)
            .into_iter()
            .map(|effect| ProviderLimited {
                attempt: effect.attempt_id.to_string(),
                pool: effect.pool.as_str().to_owned(),
                directive: effect.directive.clone(),
                since: effect.unknown_since.map_or(0, Millis::get),
                note: match effect.directive.as_str() {
                    LAUNCH => launch_note(view, effect.attempt_id).map(str::to_owned),
                    VERIFICATION => Some(format!(
                        "this VM's guest does not answer: mayfly asks again by itself and keeps the slot; \
                         after {QUESTIONS} unanswered checks it gives this VM up and deletes it"
                    )),
                    _ => None,
                }
                .unwrap_or_else(|| LIMITED_NOTE.to_owned()),
            })
            .collect(),
        silent_guests: view
            .attempts
            .values()
            .filter(|row| row.home_unseen.is_none())
            .filter_map(silent_guest)
            .collect(),
        unread_folders: view
            .attempts
            .values()
            .filter_map(|row| unread_folder(row, folders))
            .collect(),
    }
}

/// What `row`'s guest left unanswered, if it did. Pinned by
/// `tests::should_say_what_becomes_of_a_vm_when_its_guest_does_not_answer`.
fn silent_guest(row: &AttemptRow) -> Option<SilentGuest> {
    let asked = row.given_up.or(row.unanswered)?;
    Some(SilentGuest {
        attempt: row.attempt_id.to_string(),
        pool: row.pool.as_str().to_owned(),
        vm: row.vm_name.to_string(),
        asked,
        never_began: row.never_began,
        gives_up_after: QUESTIONS,
        given_up: row.given_up.is_some(),
        note: silence_note(row)?,
    })
}

/// The same in plain words, for `status` and `vm list`: before the VM is given up, how often mayfly
/// asked, how many checks never began, and when it stops; afterwards, that it did and why. No runner was ever started in such a VM.
fn silence_note(row: &AttemptRow) -> Option<String> {
    if NO_VM.contains(&row.phase.as_str()) || row.phase == "lost" {
        return None;
    }
    if let Some(asked) = row.given_up {
        let then = match row.phase.as_str() {
            QUARANTINED => "it could not be deleted safely and is in quarantine",
            "backoff" => "it is deleted once GitHub has removed its runner's registration",
            _ => "it is being deleted, and a waiting job gets another VM",
        };
        return Some(format!(
            "mayfly gave this VM up: its guest answered none of {asked} checks, and what is wrong in it \
             is not known; {then}"
        ));
    }
    let asked = match row.unanswered? {
        0 => "mayfly could not ask this guest yet whether it is ready".to_owned(),
        1 => "mayfly asked this guest once whether it is ready and has no answer".to_owned(),
        n => format!("mayfly asked this guest {n} times whether it is ready and has no answer"),
    };
    let never_began = match row.never_began {
        0 => String::new(),
        1 => "; 1 more check never began and does not count".to_owned(),
        n => format!("; {n} more checks never began and do not count"),
    };
    Some(format!(
        "{asked}{never_began}; after {QUESTIONS} unanswered checks it gives this VM up and deletes it; no job runs in \
         it"
    ))
}

/// `quarantine list`: every open case, and every resolved one whose VM is still quarantined.
/// Pinned by `tests::should_list_the_open_cases_and_the_kept_vms_when_cases_are_mapped`.
#[must_use]
pub fn quarantined(
    view: &FleetView,
    cases: &BTreeMap<AttemptId, QuarantineCaseRow>,
) -> Vec<QuarantinedVm> {
    cases
        .values()
        .filter_map(|case| {
            let attempt = view.attempts.get(&case.attempt_id)?;
            (case.open || attempt.phase == QUARANTINED || given_up(case))
                .then(|| case_of(case, attempt))
        })
        .collect()
}

const QUARANTINED: &str = "quarantined";

/// Whether the case was resolved with its folder.
fn given_up(case: &QuarantineCaseRow) -> bool {
    case.resolution == Some(Disposition::GivenUp)
}

/// Whether an operator's delete was recorded on the case and never reached the attempt, as a
/// crash between the two saves leaves it: only the same delete again goes on.
fn cut_off(case: &QuarantineCaseRow, attempt: &AttemptRow) -> bool {
    case.resolution == Some(Disposition::DeleteWithProof) && attempt.phase == QUARANTINED
}

/// How a resolved case was resolved, and what is left to do; `None` for an open one. Pinned by
/// `crates/mayfly-composition/tests/operator.rs::should_name_the_recorded_resolution_when_a_resolved_case_is_resolved_again`.
#[must_use]
pub fn already_resolved(case: &QuarantineCaseRow, attempt: &AttemptRow) -> Option<String> {
    let resolution = case.resolution?;
    if given_up(case) {
        return Some(format!("the case is closed: {GIVEN_UP_NOTE}"));
    }
    let left = if cut_off(case, attempt) {
        CUT_OFF_NOTE
    } else if attempt.phase == QUARANTINED {
        "its VM is kept; --delete or --release resolves it anew"
    } else {
        "its VM is no longer in quarantine, and nothing is left to resolve"
    };
    Some(format!(
        "the case is already resolved, as {}: {left}",
        code(&resolution)
    ))
}

/// A case and its attempt, as `quarantine list` and `quarantine inspect` answer them.
#[must_use]
pub fn case_of(case: &QuarantineCaseRow, attempt: &AttemptRow) -> QuarantinedVm {
    let note = if given_up(case) {
        Some(GIVEN_UP_NOTE.to_owned())
    } else if let Some(found) = &attempt.desync {
        Some(format!("{}; {GONE_NOTE}", desync_note(&code(found))))
    } else if case.open && attempt.phase != QUARANTINED {
        Some(GONE_NOTE.to_owned())
    } else if cut_off(case, attempt) {
        Some(CUT_OFF_NOTE.to_owned())
    } else if case.instance_id.is_none() {
        Some(NO_PROOF_NOTE.to_owned())
    } else {
        None
    };
    QuarantinedVm {
        attempt: case.attempt_id.to_string(),
        pool: attempt.pool.as_str().to_owned(),
        host: attempt.host_id.as_str().to_owned(),
        vm: attempt.vm_name.to_string(),
        reason: code(&case.reason),
        current_reason: attempt.quarantine.map(|reason| code(&reason)),
        open: case.open,
        inspected: case.inspected,
        opened_at: case.opened_at.get(),
        level: case.escalation.map(|level| code(&level)),
        resolution: case.resolution.map(|resolution| code(&resolution)),
        phase: attempt.phase.clone(),
        pending: attempt.pending.clone(),
        pending_unknown: attempt.pending_unknown,
        disk_bytes: case.holds.disk_bytes,
        memory_bytes: case.holds.memory_bytes,
        macos_guest: case.holds.macos_guest,
        instance_id: case.instance_id.as_ref().map(ToString::to_string),
        evidence: case.evidence.iter().map(ToString::to_string).collect(),
        note,
    }
}

/// A case resolved with its folder.
const GIVEN_UP_NOTE: &str = "resolved by mayfly, with its folder, which was given up: nothing is left to resolve, and mayfly \
     never acts on its VM; if the folder turns up, stop and delete the VM with `tart`";

/// An open case whose VM an observation already took out of quarantine.
const GONE_NOTE: &str = "the VM is no longer in quarantine: `mayfly quarantine resolve <attempt> \
     --release` closes the case";

/// A case resolved as a delete whose VM is still held.
const CUT_OFF_NOTE: &str = "the delete was cut off before the VM left quarantine: `mayfly \
     quarantine resolve <attempt> --delete` again finishes it";

/// A case without a recorded instance id.
const NO_PROOF_NOTE: &str = "no instance id was recorded, so nothing proves this VM is mayfly's \
     and mayfly never deletes it: remove it by hand if it is yours, then resolve the case with \
     --release";

/// What [`ProviderLimited`] says in plain words.
const LIMITED_NOTE: &str = "the VM provider cannot say whether this took effect: mayfly keeps \
     asking and keeps the slot, and assumes neither outcome";

/// Why a new VM waits although Tart answers (CP-26). Pinned by
/// `tests::should_say_that_a_vm_waits_for_its_tart_folder_when_the_folder_cannot_be_read`.
pub(super) const BASE_IN_USE: &str = "Or, if that answers and the VM is new, its base is in use: a \
     `tart` that an earlier mayflyd started still works on it (`mayfly status` names it at the image), \
     or mayfly's lock file cannot be used (`image_lock_unusable` in the log).";

/// What a VM waits for that mayfly could not read through Tart in `folders` (CP-35), or whose base it may
/// not use yet: "not begun" does not say which, so the note names no single reason.
fn unread_note(folders: &[&Path]) -> String {
    let named: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
    format!(
        "mayfly has not begun the next step for this VM. Either it cannot read the VM through Tart in \
         {}: the disk may not be mounted, mayflyd's user may not read it, or `tart` itself fails; try \
         `tart list`. {} mayfly tries again by itself; until it can go on, the VM keeps its slot and a \
         job it was started for waits",
        named.join(" and "),
        BASE_IN_USE
    )
}

/// `row`'s VM, while it waits for a Tart folder. Pinned by
/// `tests::should_say_that_a_vm_waits_for_its_tart_folder_when_the_folder_cannot_be_read`.
fn unread_folder(row: &AttemptRow, folders: &Folders) -> Option<UnreadFolder> {
    let since = row.home_unseen?.get();
    let vm = row.vm_name.to_string();
    let waited = waited_for(folders, &vm);
    Some(UnreadFolder {
        attempt: row.attempt_id.to_string(),
        pool: row.pool.as_str().to_owned(),
        since,
        folders: waited.iter().map(|f| f.display().to_string()).collect(),
        note: unread_note(&waited),
        vm,
    })
}

/// The launch, as the read side names it.
const LAUNCH: &str = "launch_runner";

/// mayfly's check of a guest before a launch, as the read side names it.
const VERIFICATION: &str = "verify_guest";

/// What a launch of unknown outcome waits for (CP-17): GitHub's answer to the removal of its runner,
/// if its registration is not settled. Each says to leave the VM alone: a job may run in it whatever
/// GitHub last said, for as long as nothing has said that the runner is gone. Pinned by
/// `tests::should_say_what_an_unanswered_launch_waits_for_when_its_removal_stands_anywhere`.
fn launch_note(view: &FleetView, attempt: AttemptId) -> Option<&'static str> {
    Some(match view.removals.get(&attempt)? {
        None => {
            "mayfly got no answer to this launch and is about to ask GitHub to remove its runner; do \
             not remove this VM: a job may be running in it"
        }
        Some(Removal::Asked) => {
            "mayfly asked GitHub to remove its runner and has no answer yet; it asks again by itself; \
             do not remove this VM: a job may be running in it"
        }
        Some(Removal::AskedAfterBusy) => {
            "its runner was busy with a job when GitHub last answered, and mayfly has asked again; do \
             not remove this VM: a job may be running in it"
        }
        Some(Removal::Busy) => {
            "GitHub says its runner is busy with a job; mayfly asks again by itself; do not remove \
             this VM: a job may be running in it"
        }
    })
}

/// The phases in which an attempt has no VM to list: never started, deleted, closed.
const NO_VM: &[&str] = &["not_started", "deleted", "closed"];

/// `vm list`: every attempt whose VM may exist or vanished, by attempt id.
#[must_use]
pub fn vms(view: &FleetView, folders: &Folders) -> Vec<Vm> {
    view.attempts
        .values()
        .filter(|row| !NO_VM.contains(&row.phase.as_str()))
        .map(|row| {
            let desync = row.desync.map(|found| code(&found));
            let vm = row.vm_name.to_string();
            Vm {
                attempt: row.attempt_id.to_string(),
                pool: row.pool.as_str().to_owned(),
                host: row.host_id.as_str().to_owned(),
                tart_folder: folders.of_vm.get(&vm).map(|f| f.display().to_string()),
                phase: row.phase.clone(),
                pending: row.pending.clone(),
                pending_unknown: row.pending_unknown,
                job: row.job.map(|job| job.0),
                note: desync.as_deref().map(desync_note).or_else(|| {
                    (row.pending_unknown && row.pending.as_deref() == Some(LAUNCH))
                        .then(|| launch_note(view, row.attempt_id))
                        .flatten()
                        .map(str::to_owned)
                        .or_else(|| {
                            row.home_unseen
                                .map(|_| unread_note(&waited_for(folders, &vm)))
                        })
                        .or_else(|| silence_note(row))
                }),
                desync,
                vm,
            }
        })
        .collect()
}

/// [`Status::vm_folders`]: the VMs of `seen` (each VM's folder by its name), by folder.
#[must_use]
pub fn by_folder(seen: &BTreeMap<String, PathBuf>) -> Vec<FolderVms> {
    let mut folders: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (vm, folder) in seen {
        folders
            .entry(folder.display().to_string())
            .or_default()
            .push(vm.clone());
    }
    folders
        .into_iter()
        .map(|(folder, vms)| FolderVms { folder, vms })
        .collect()
}

#[cfg(test)]
mod tests {
    use mayfly_control::projection::views::{
        AttemptRow, HostRow, HostTermsRow, PlacementRow, PoolRow, SlotRow,
    };
    use mayfly_control_domain::attempt::{GuestOs, QuarantineReason, VanishDiscovery};
    use mayfly_control_domain::operations::hostrun::SafeMode;
    use mayfly_control_domain::operations::quarantine::{Disposition, EscalationLevel, Holds};
    use mayfly_domain::{
        AttemptId, Deadline, DirectiveId, Epoch, Generation, HostId, ImageDigest, Millis,
        OwnedVmName, PoolName, ProviderInstanceId, Resources, Sample as _, Slot,
    };

    use mayfly_control_domain::capacity::Dimension;
    use mayfly_control_domain::placement::{Stall, WaitReason, Waiting};
    use mayfly_protocol::BaseName;

    use super::*;

    fn pool_row(pin: Option<ImageDigest>) -> PoolRow {
        PoolRow {
            mode: "active".to_owned(),
            config_revision: Some(1),
            tier: None,
            os: Some(GuestOs::Linux),
            vm_resources: None,
            max_running: Some(2),
            min_prepared: Some(1),
            image_pin: pin,
            pin_revision: None,
            tripped: Vec::new(),
            revision: 3,
        }
    }

    fn host_row(open: bool) -> HostRow {
        HostRow {
            report_id: None,
            report_epoch: None,
            report: None,
            reserves: Resources::new(0, 0),
            admission_open: true,
            drain: "open".to_owned(),
            terms: vec![HostTermsRow {
                pool: PoolName::sample(),
                revision: 1,
                open,
                max_running: 2,
            }],
            revision: 4,
        }
    }

    fn folder() -> Folders {
        Folders {
            current: "/vms/tart".into(),
            ..Folders::default()
        }
    }

    fn note() -> String {
        unread_note(&[Path::new("/vms/tart")])
    }

    fn attempt_row(n: u128, phase: &str) -> AttemptRow {
        AttemptRow {
            attempt_id: AttemptId::from_u128(n),
            pool: PoolName::sample(),
            host_id: HostId::sample(),
            slot: Slot::new(0),
            generation: Generation::FIRST,
            vm_name: OwnedVmName::sample(),
            image_digest: ImageDigest::sample(),
            phase: phase.to_owned(),
            backoff_stage: None,
            backoff: None,
            quarantine: None,
            pending: None,
            pending_unknown: false,
            job: None,
            retire_reason: None,
            desync: None,
            refused: None,
            vm_gone: None,
            capacity_refused_at: None,
            launch_refused_at: None,
            retirement_requested: None,
            unanswered: None,
            given_up: None,
            never_began: 0,
            home_unseen: None,
            takes_retirement: true,
            prepared_at: None,
            revision: 5,
            updated_at: Millis::new(1),
        }
    }

    fn case_row(n: u128, open: bool) -> QuarantineCaseRow {
        QuarantineCaseRow {
            attempt_id: AttemptId::from_u128(n),
            open,
            inspected: false,
            reason: QuarantineReason::OwnershipDoubt,
            instance_id: None,
            holds: Holds {
                disk_bytes: 1,
                memory_bytes: None,
                macos_guest: false,
            },
            evidence: Vec::new(),
            opened_at: Millis::new(9),
            escalation: Some(EscalationLevel::Ticket),
            resolution: None,
            revision: 1,
        }
    }

    fn placement(phase: &str) -> PlacementRow {
        PlacementRow {
            host_id: HostId::sample(),
            digest: ImageDigest::sample(),
            phase: phase.to_owned(),
            wanted: None,
            base: None,
            base_name: None,
            disk_bytes: None,
            pending: None,
            previous: None,
            eviction: None,
            waiting: None,
            stall: None,
            issued_for: None,
            left_behind: Vec::new(),
            eviction_refused: None,
            revision: 2,
        }
    }

    fn view(open: bool, phase: &str, leases: usize) -> FleetView {
        let host_key = format!("host-{}", HostId::sample());
        let slots = (0..leases)
            .map(|n| SlotRow {
                attempt_id: AttemptId::from_u128(u128::try_from(n).unwrap_or(0) + 1),
                generation: Generation::FIRST,
                pool: PoolName::sample(),
                os: GuestOs::Linux,
                resources: Resources::new(0, 0),
                phase: "reserved".to_owned(),
                holds: None,
            })
            .collect();
        FleetView {
            hosts: [(host_key.clone(), host_row(open))].into_iter().collect(),
            leases: [(host_key, slots)].into_iter().collect(),
            pools: [(
                format!("pool-{}", PoolName::sample()),
                pool_row(Some(ImageDigest::sample())),
            )]
            .into_iter()
            .collect(),
            placements: [("placement-1".to_owned(), placement(phase))]
                .into_iter()
                .collect(),
            ..FleetView::default()
        }
    }

    #[test]
    fn should_show_a_pool_admitted_on_a_host_when_its_terms_are_open_and_its_base_is_materialised()
    {
        // given
        let admitted = view(true, "materialised", 1);
        let pulling = view(false, "pulling", 0);

        // when
        let (admitted, pulling) = (pools(&admitted), pools(&pulling));

        // then
        let on_host = |terms_open, placement: &str, leases| PoolOnHost {
            host: HostId::sample().as_str().to_owned(),
            terms_open,
            placement: Some(placement.to_owned()),
            leases,
        };
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].name, PoolName::sample().as_str());
        assert_eq!(admitted[0].hosts, [on_host(true, "materialised", 1)]);
        assert_eq!(pulling[0].hosts, [on_host(false, "pulling", 0)]);
    }

    #[test]
    fn should_count_a_hosts_placements_of_unknown_outcome_when_hosts_are_mapped() {
        // given: the host's placement with its pull unknown, then in flight
        let pending = |unknown_since| {
            Some(mayfly_control::projection::views::PlacementPendingRow {
                directive_id: mayfly_domain::DirectiveId::from_u128(7),
                directive: mayfly_control_domain::placement::PlacementDirective::PullImage,
                deadline: mayfly_domain::Deadline::at(Millis::new(9)),
                sent: true,
                unknown_since,
            })
        };
        let mut unknown = view(true, "pulling", 0);
        let mut in_flight = unknown.clone();
        for (fleet, since) in [(&mut unknown, Some(Millis::new(5))), (&mut in_flight, None)] {
            for row in fleet.placements.values_mut() {
                row.pending = pending(since);
            }
        }

        // when
        let map = |fleet| hosts(fleet, &Listed::default(), Millis::new(10));
        let (unknown, in_flight) = (map(&unknown), map(&in_flight));

        // then
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].unknown_placements, 1);
        assert_eq!(in_flight[0].unknown_placements, 0);
    }

    #[test]
    fn should_show_an_image_only_when_it_needs_a_look() {
        // given: a base that serves, a build that waits, one that was cut off twice, and one that left a VM
        // behind
        let serves = view(true, "materialised", 0);
        let mut waits = view(true, "pulled", 0);
        let mut stalled = view(true, "pulled", 0);
        let mut left = view(true, "failed", 0);
        for row in stalled.placements.values_mut() {
            row.stall = Some(Stall {
                tries: 2,
                at: Millis::new(2_000),
                resting: true,
            });
        }
        for row in waits.placements.values_mut() {
            row.waiting = Some(Waiting {
                reason: WaitReason::InsufficientResources,
                dimension: Some(Dimension::Disk),
                since: Millis::new(1_000),
                last: Millis::new(2_000),
                declines: 1,
                epoch: Epoch::new(1),
            });
        }
        for row in left.placements.values_mut() {
            row.left_behind = vec!["mfb-1".to_owned()];
        }
        let name = format!("mfb-{}-r2-330-0", digest12(&ImageDigest::sample()));
        let open = |by| Listed {
            open: vec![OpenEffect {
                on: OpenTarget::Base(BaseName::new(&name).unwrap_or_else(|e| panic!("{e}"))),
                by,
            }],
            ..Listed::default()
        };
        let there = Listed {
            vms: BTreeSet::from(["mfb-1".to_owned()]),
            ..Listed::default()
        };

        // when
        let images = |fleet, listed: &_| hosts(fleet, listed, Millis::new(3_000)).remove(0).images;
        let quiet = images(&serves, &Listed::default());
        let held =
            [OpenBy::Process { pid: None }, OpenBy::Queue].map(|by| images(&serves, &open(by)));
        let waits = images(&waits, &Listed::default());
        let stalled = images(&stalled, &Listed::default());
        let left = images(&left, &there);

        // then
        assert_eq!(quiet, []);
        for held in held {
            assert_eq!(held[0].held_by[0].base.as_deref(), Some(name.as_str()));
        }
        let wait = waits[0].waiting_for_host.as_ref();
        assert_eq!(
            wait.map(|w| (w.reason.as_str(), w.dimension.as_deref(),)),
            Some(("insufficient_resources", Some("disk")))
        );
        assert_eq!(waits[0].next_try_in_secs, Some(59));
        assert_eq!(
            (stalled[0].fruitless_tries, stalled[0].next_try_in_secs),
            (Some(2), Some(119))
        );
        assert_eq!(left[0].left_behind, ["mfb-1"]);
    }

    #[test]
    fn should_show_nothing_of_an_image_when_nothing_can_come_of_it() {
        // given: an image that failed, one that waits and one whose build was cut off, each once a pool pins
        // it and once none does; and a base whose eviction was refused before a pool pinned the image again
        let waiting = Waiting {
            reason: WaitReason::Busy,
            dimension: None,
            since: Millis::new(1_000),
            last: Millis::new(2_000),
            declines: 1,
            epoch: Epoch::new(1),
        };
        let stall = Stall {
            tries: 1,
            at: Millis::new(2_000),
            resting: true,
        };
        let shown = |phase, pinned: bool, waiting, stall| {
            let mut fleet = view(true, phase, 0);
            for row in fleet.placements.values_mut() {
                row.waiting = waiting;
                row.stall.clone_from(&stall);
                // the operator removed it
                row.left_behind = vec!["mfb-1".to_owned()];
            }
            if !pinned {
                for pool in fleet.pools.values_mut() {
                    pool.image_pin = None;
                }
            }
            let hosts = hosts(&fleet, &Listed::default(), Millis::new(3_000));
            hosts[0].images.first().map(|image| image.left_behind.len())
        };

        // when
        let of = |pinned| {
            [
                shown("failed", pinned, None, None),
                shown("wanted", pinned, Some(waiting), None),
                shown("pulled", pinned, None, Some(stall.clone())),
                shown("materialised", pinned, None, Some(stall.clone())),
            ]
        };
        let (used, unused) = (of(true), of(false));

        // then: a leftover that is gone is named by none; only the eviction goes on without a pin
        assert_eq!(used, [Some(0), Some(0), Some(0), None]);
        assert_eq!(unused, [None, None, None, Some(0)]);
    }

    #[test]
    fn should_name_a_desync_in_plain_words_when_a_vm_vanished() {
        // given
        let mut row = attempt_row(7, "lost");
        let id = row.attempt_id;
        row.desync = Some(VanishDiscovery::StopVm);
        let fleet = FleetView {
            attempts: [(id, row)].into_iter().collect(),
            ..FleetView::default()
        };

        // when
        let (status, listed) = (
            attempts(&fleet, &[], &BTreeMap::new(), Millis::new(0), &folder()),
            vms(&fleet, &folder()),
        );

        // then
        assert_eq!(status.by_phase.get("lost"), Some(&1));
        assert_eq!(status.desync.len(), 1);
        assert_eq!(status.desync[0].discovered_by, "stop_vm");
        assert!(
            status.desync[0]
                .note
                .starts_with("the VM vanished outside mayfly (found by stop_vm): a desync"),
            "{:?}",
            status.desync
        );
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].desync.as_deref(), Some("stop_vm"));
    }

    #[test]
    fn should_say_what_an_unanswered_launch_waits_for_when_its_removal_stands_anywhere() {
        // given: CP-17, launches unknown for 15 minutes, their runner's removal not asked for, asked,
        // and refused as busy; one whose registration is settled; and a stop of unknown outcome
        let pending = |n, tag: &str| AttemptRow {
            pending: Some(tag.to_owned()),
            pending_unknown: true,
            ..attempt_row(n, "activating")
        };
        let rows = [
            pending(1, "launch_runner"),
            pending(2, "launch_runner"),
            pending(3, "launch_runner"),
            pending(4, "launch_runner"),
            pending(5, "launch_runner"),
            pending(6, "stop_vm"),
            pending(7, "verify_guest"),
        ];
        let effects = rows.clone().map(|row| PendingEffectRow {
            attempt_id: row.attempt_id,
            pool: row.pool,
            host_id: row.host_id,
            directive_id: DirectiveId::from_u128(1),
            directive: row.pending.unwrap_or_default(),
            sent: true,
            unknown_since: Some(Millis::new(0)),
            deadline: Deadline::at(Millis::new(0)),
            questions: 0,
            folder_unseen: false,
        });
        let removals = [
            None,
            Some(Removal::Asked),
            Some(Removal::AskedAfterBusy),
            Some(Removal::Busy),
        ];
        let fleet = FleetView {
            attempts: rows.into_iter().map(|r| (r.attempt_id, r)).collect(),
            removals: (1..)
                .map(AttemptId::from_u128)
                .zip(removals)
                .chain([(AttemptId::from_u128(6), None)])
                .collect(),
            ..FleetView::default()
        };

        // when
        let listed: Vec<_> = vms(&fleet, &folder())
            .into_iter()
            .map(|vm| vm.note)
            .collect();
        let now = Millis::new(15 * 60_000);
        let limited: Vec<_> = attempts(&fleet, &effects, &BTreeMap::new(), now, &folder())
            .provider_limited
            .into_iter()
            .map(|l| l.note)
            .collect();

        // then: each launch by where the removal stands, with the warning, the same in both; one
        // without a registration and the stop as before, and a guest's check with its own end
        for (n, words) in [
            (0, "about to ask GitHub"),
            (1, "has no answer yet"),
            (2, "was busy with a job when GitHub last answered"),
            (3, "is busy with a job"),
        ] {
            let note = listed[n].as_deref().unwrap_or_default();
            assert!(note.contains(words), "{note}");
            assert!(
                note.ends_with("do not remove this VM: a job may be running in it"),
                "{note}"
            );
            assert_eq!(limited[n], note);
        }
        assert_eq!((&listed[4], &listed[5]), (&None, &None));
        assert_eq!(limited[4..6], [LIMITED_NOTE, LIMITED_NOTE]);
        assert!(
            limited[6].ends_with("after 3 unanswered checks it gives this VM up and deletes it")
        );
    }

    #[test]
    fn should_say_that_a_vm_waits_for_its_tart_folder_when_the_folder_cannot_be_read() {
        // given: a VM in cleanup whose folder hangs, and one that has nothing to say
        let hung = AttemptRow {
            home_unseen: Some(Millis::new(7)),
            ..attempt_row(1, "deleting")
        };
        let fleet = FleetView {
            attempts: [hung, attempt_row(2, "deleting")]
                .into_iter()
                .map(|r| (r.attempt_id, r))
                .collect(),
            ..FleetView::default()
        };

        // when
        let status = attempts(&fleet, &[], &BTreeMap::new(), Millis::new(9), &folder());
        let notes: Vec<_> = vms(&fleet, &folder())
            .into_iter()
            .map(|vm| vm.note)
            .collect();

        // then
        let [waiting] = status.unread_folders.as_slice() else {
            panic!("{:?}", status.unread_folders);
        };
        assert_eq!(waiting.attempt, AttemptId::from_u128(1).to_string());
        assert_eq!(waiting.folders, ["/vms/tart"]);
        assert!(waiting.note.contains("through Tart in /vms/tart:"));
        for cause in [
            "has not begun the next step",
            "still works on it",
            "`image_lock_unusable`",
        ] {
            assert!(waiting.note.contains(cause), "{cause}");
        }
        assert_eq!((waiting.since, waiting.note.as_str()), (7, note().as_str()));
        assert_eq!(notes, [Some(note()), None]);
    }

    #[test]
    fn should_name_the_vms_own_folder_when_a_former_one_is_away() {
        // given: a VM in cleanup left in a former folder, whose disk is away
        let row = AttemptRow {
            home_unseen: Some(Millis::new(7)),
            ..attempt_row(1, "deleting")
        };
        let vm = row.vm_name.to_string();
        let fleet = FleetView {
            attempts: BTreeMap::from([(row.attempt_id, row)]),
            ..FleetView::default()
        };
        let folders = Folders {
            current: "/vms/tart".into(),
            several: true,
            of_vm: BTreeMap::from([(vm, PathBuf::from("/former"))]),
            unread: vec!["/former".into()],
        };

        // when
        let status = attempts(&fleet, &[], &BTreeMap::new(), Millis::new(9), &folders);
        let listed = vms(&fleet, &folders);

        // then
        let expected = unread_note(&[Path::new("/former")]);
        assert!(!expected.contains("/vms/tart"));
        assert_eq!(status.unread_folders[0].folders, ["/former"]);
        assert_eq!(status.unread_folders[0].note, expected);
        assert_eq!(listed[0].tart_folder.as_deref(), Some("/former"));
        assert_eq!(listed[0].note.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn should_say_that_a_check_waits_for_the_folder_when_the_guest_could_not_be_asked() {
        // given: a verification asked once and never carried out since, its folder away
        let row = AttemptRow {
            pending: Some(VERIFICATION.to_owned()),
            pending_unknown: true,
            unanswered: Some(1),
            never_began: 2,
            home_unseen: Some(Millis::new(7)),
            ..attempt_row(1, "verifying")
        };
        let fleet = FleetView {
            attempts: [(row.attempt_id, row)].into_iter().collect(),
            ..FleetView::default()
        };

        // when
        let status = attempts(&fleet, &[], &BTreeMap::new(), Millis::new(9), &folder());
        let notes: Vec<_> = vms(&fleet, &folder())
            .into_iter()
            .map(|vm| vm.note)
            .collect();

        // then: nothing says that it is given up soon
        assert_eq!(
            (status.unread_folders.len(), status.silent_guests.len()),
            (1, 0)
        );
        assert_eq!(notes, [Some(note())]);
    }

    #[test]
    fn should_say_what_becomes_of_a_vm_when_its_guest_does_not_answer() {
        // given: asked once, and twice with one and with two more that never began; given up, and then quarantined, waiting for GitHub, or gone;
        // and a VM with nothing to say
        let row = |n, phase: &str, unanswered, given_up| AttemptRow {
            unanswered,
            given_up,
            ..attempt_row(n, phase)
        };
        let never_began = |never_began, row| AttemptRow { never_began, ..row };
        let rows = [
            row(1, "verifying", Some(1), None),
            never_began(1, row(2, "verifying", Some(2), None)),
            never_began(2, row(3, "verifying", Some(2), None)),
            row(4, "retiring", None, Some(3)),
            row(5, "quarantined", None, Some(3)),
            row(6, "backoff", None, Some(3)),
            row(7, "lost", None, Some(3)),
            row(8, "verifying", None, None),
        ];
        let fleet = FleetView {
            attempts: rows.into_iter().map(|r| (r.attempt_id, r)).collect(),
            ..FleetView::default()
        };

        // when
        let status = attempts(&fleet, &[], &BTreeMap::new(), Millis::new(0), &folder());
        let listed: Vec<_> = vms(&fleet, &folder())
            .into_iter()
            .map(|vm| vm.note)
            .collect();

        // then: `vm list` says the same
        let silent = &status.silent_guests;
        assert_eq!(
            silent
                .iter()
                .map(|s| (s.asked, s.never_began, s.gives_up_after, s.given_up))
                .collect::<Vec<_>>(),
            [
                (1, 0, 3, false),
                (2, 1, 3, false),
                (2, 2, 3, false),
                (3, 0, 3, true),
                (3, 0, 3, true),
                (3, 0, 3, true)
            ]
        );
        for (guest, words) in silent.iter().zip([
            "asked this guest once whether it is ready and has no answer; after 3 unanswered checks",
            "asked this guest 2 times whether it is ready and has no answer; 1 more check never began and \
             does not count; after 3",
            "2 more checks never began and do not count",
            "answered none of 3 checks, and what is wrong in it is not known; it is being deleted",
            "is in quarantine",
            "once GitHub has removed its runner's registration",
        ]) {
            assert!(guest.note.contains(words), "{}", guest.note);
        }
        let notes: Vec<_> = silent.iter().map(|s| Some(s.note.clone())).collect();
        assert_eq!(listed[..6], notes);
        assert_eq!(listed[6..], [None, None]);
    }

    #[test]
    fn should_show_the_open_cases_and_what_the_provider_cannot_answer_when_attempts_are_mapped() {
        // given: an open case, a resolved one, and effects unknown for 15 minutes and for less
        let case = |n, open| {
            let row = case_row(n, open);
            (row.attempt_id, row)
        };
        let cases = [case(1, true), case(2, false)].into_iter().collect();
        let effect = |n, unknown_since| PendingEffectRow {
            attempt_id: AttemptId::from_u128(n),
            pool: PoolName::sample(),
            host_id: HostId::sample(),
            directive_id: DirectiveId::from_u128(n),
            directive: "stop_vm".to_owned(),
            sent: true,
            unknown_since,
            deadline: Deadline::at(Millis::new(5)),
            questions: 0,
            folder_unseen: false,
        };
        let effects = [
            effect(3, Some(Millis::new(1))),
            effect(4, Some(Millis::new(2))),
            effect(5, None),
        ];

        // when
        let now = Millis::new(15 * 60_000 + 1);
        let status = attempts(&FleetView::default(), &effects, &cases, now, &folder());

        // then
        assert_eq!(status.unknown_effects, 2);
        assert_eq!(
            status.quarantine_cases,
            [OpenCase {
                attempt: AttemptId::from_u128(1).to_string(),
                reason: "ownership_doubt".to_owned(),
                opened_at: 9,
                level: Some("ticket".to_owned()),
                resolution: None,
            }]
        );
        let limited: Vec<_> = status
            .provider_limited
            .iter()
            .map(|l| (l.attempt.clone(), l.directive.as_str(), l.since))
            .collect();
        assert_eq!(
            limited,
            [(AttemptId::from_u128(3).to_string(), "stop_vm", 1)]
        );
    }

    #[test]
    fn should_ask_for_the_delete_again_when_it_was_cut_off() {
        // given: deletes recorded on the case, one never heard of by its attempt, and a kept VM
        let given = [
            (1, "quarantined", Disposition::DeleteWithProof),
            (2, "retiring", Disposition::DeleteWithProof),
            (3, "quarantined", Disposition::Keep),
        ];
        let mut view = FleetView::default();
        let mut cases = BTreeMap::new();
        for (n, phase, resolution) in given {
            let attempt = attempt_row(n, phase);
            let mut case = case_row(n, false);
            case.resolution = Some(resolution);
            view.attempts.insert(attempt.attempt_id, attempt);
            cases.insert(case.attempt_id, case);
        }

        // when
        let status = attempts(&view, &[], &cases, Millis::new(0), &folder());
        let listed = quarantined(&view, &cases);

        // then
        let waiting: Vec<_> = status
            .quarantine_cases
            .iter()
            .map(|c| (c.attempt.clone(), c.resolution.as_deref()))
            .collect();
        let id = AttemptId::from_u128(1).to_string();
        assert_eq!(waiting, [(id, Some("delete_with_proof"))]);
        assert_eq!(listed[0].note.as_deref(), Some(CUT_OFF_NOTE));
    }

    #[test]
    fn should_show_both_reasons_when_the_attempts_changed_since_the_case_opened() {
        // given
        let mut attempt = attempt_row(1, "quarantined");
        attempt.quarantine = Some(QuarantineReason::DeleteRefusedRepeatedly);

        // when
        let shown = case_of(&case_row(1, true), &attempt);

        // then
        assert_eq!(shown.reason, "ownership_doubt");
        assert_eq!(
            shown.current_reason.as_deref(),
            Some("delete_refused_repeatedly")
        );
    }

    #[test]
    fn should_list_the_open_cases_and_the_kept_vms_when_cases_are_mapped() {
        // given: cases of a held VM, one seen gone, one kept, one deleted, and one without proof
        let kept = Some(Disposition::Keep);
        let given = [
            (1, "quarantined", None, true),
            (2, "closed", None, true),
            (3, "quarantined", kept, true),
            (4, "deleted", Some(Disposition::DeleteWithProof), true),
            (5, "quarantined", None, false),
        ];
        let mut view = FleetView::default();
        let mut cases = BTreeMap::new();
        for (n, phase, resolution, proof) in given {
            let mut attempt = attempt_row(n, phase);
            attempt.desync = (n == 2).then_some(VanishDiscovery::Inventory);
            let mut case = case_row(n, resolution.is_none());
            case.resolution = resolution;
            case.instance_id = proof.then(ProviderInstanceId::sample);
            view.attempts.insert(attempt.attempt_id, attempt);
            cases.insert(case.attempt_id, case);
        }

        // when
        let listed = quarantined(&view, &cases);

        // then
        let brief: Vec<_> = listed
            .iter()
            .map(|c| {
                let n = c.attempt.parse::<AttemptId>().map(AttemptId::as_u128);
                (n.ok(), c.open, c.phase.as_str(), c.resolution.as_deref())
            })
            .collect();
        assert_eq!(
            brief,
            [
                (Some(1), true, "quarantined", None),
                (Some(2), true, "closed", None),
                (Some(3), false, "quarantined", Some("keep")),
                (Some(5), true, "quarantined", None),
            ]
        );
        let notes: Vec<_> = listed.iter().map(|c| c.note.as_deref()).collect();
        assert_eq!((notes[0], notes[2]), (None, None));
        let gone = notes[1].unwrap_or_default();
        assert!(
            gone.starts_with("the VM vanished outside mayfly (found by inventory): a desync")
                && gone.ends_with("--release` closes the case"),
            "{gone}"
        );
        assert_eq!(notes[3], Some(NO_PROOF_NOTE));
    }

    #[test]
    fn should_name_the_phase_and_the_safe_mode_reason_when_a_run_is_mapped() {
        // given
        let state = HostRunState {
            phase: RunPhase::Recovering,
            run_no: 2,
            epoch: Epoch::new(5),
            safe_mode: Some(SafeMode {
                reason: SafeModeReason::EpochBelowFloor,
                since: Millis::new(1),
                entered_run: 2,
                needs_plan: true,
            }),
            ..HostRunState::initial()
        };

        // when: the cleanup was still marked as safe mode was entered
        let mapped = run(&state, false, true);

        // then: safe mode holds every delete, so nothing is cleaned up
        assert_eq!(
            mapped,
            RunStatus {
                number: 2,
                epoch: 5,
                phase: "recovering".to_owned(),
                ready: false,
                cleanup: false,
                safe_mode: Some("epoch_below_floor".to_owned()),
                safe_mode_detail: None,
                unnoted: None,
            }
        );
    }
}
