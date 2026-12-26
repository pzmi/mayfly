//! How `mayfly` prints the daemon's answers: for a person by default, the answer's JSON with
//! `--json` (the documented fields of `mayfly_composition::operator::wire`, pretty-printed;
//! `events --json` prints one compact line per event). An answer this build cannot read for
//! a person (a much newer daemon) is printed as its JSON.

use std::io::Write;

use mayfly_composition::operator::wire::{
    self, EventLine, Following, Lagged, PoolList, PoolStatus, QuarantineList, QuarantineResolution,
    QuarantinedVm, Request, Reset, Status, Value, VmList, image_notes,
};

fn json(result: Option<&Value>, out: &mut dyn Write) {
    let text = result.map_or_else(String::new, wire::pretty);
    let _ = writeln!(out, "{text}");
}

/// Prints a served request's answer.
pub fn served(request: &Request, result: Option<&Value>, as_json: bool, out: &mut dyn Write) {
    if as_json {
        json(result, out);
        return;
    }
    let printed = match request {
        Request::Status => result
            .and_then(wire::read::<Status>)
            .map(|s| status(&s, out)),
        Request::PoolList => result.and_then(wire::read::<PoolList>).map(|l| {
            for pool in &l.pools {
                pool_lines(pool, out);
            }
        }),
        Request::VmList => result.and_then(wire::read::<VmList>).map(|l| vms(&l, out)),
        Request::PoolResetBreaker { pool, .. } => result.and_then(wire::read::<Reset>).map(|r| {
            let _ = writeln!(out, "pool {pool}: breaker reset for {}", r.reset.join(", "));
        }),
        Request::PoolPause { pool } => done(out, &format!("pool {pool} paused")),
        Request::PoolResume { pool } => done(out, &format!("pool {pool} resumed")),
        Request::PoolDrain { pool } => done(out, &format!("pool {pool} draining")),
        Request::HostDrain { .. } => done(out, "host draining"),
        Request::HostResume => done(out, "host resumed"),
        Request::QuarantineList => result.and_then(wire::read::<QuarantineList>).map(|l| {
            if l.cases.is_empty() {
                let _ = writeln!(out, "no quarantined VMs");
            }
            for case in &l.cases {
                case_line(case, out);
            }
        }),
        Request::QuarantineInspect { .. } => {
            result.and_then(wire::read::<QuarantinedVm>).map(|case| {
                case_line(&case, out);
                case_details(&case, out);
            })
        }
        Request::QuarantineResolve {
            attempt,
            resolution,
        } => done(
            out,
            &match resolution {
                QuarantineResolution::Delete => {
                    format!("attempt {attempt}: its VM will be stopped and deleted")
                }
                QuarantineResolution::Release => {
                    format!("attempt {attempt}: case closed, its VM is gone")
                }
                QuarantineResolution::Keep => {
                    format!("attempt {attempt}: case closed, its VM and its slot are kept")
                }
            },
        ),
        // `doctor` reads it; no command of the CLI's prints it alone
        Request::Events { .. } | Request::Reaper | Request::Trust => None,
    };
    if printed.is_none() {
        json(result, out);
    }
}

fn done(out: &mut dyn Write, line: &str) -> Option<()> {
    let _ = writeln!(out, "{line}");
    Some(())
}

fn status(s: &Status, out: &mut dyn Write) {
    let ready = if s.run.ready {
        "ready"
    } else if s.run.cleanup {
        "not ready (cleaning up, nothing is admitted)"
    } else {
        "not ready"
    };
    let _ = write!(
        out,
        "host {}  mayflyd {}  run {} epoch {} {} {ready}",
        s.host, s.version, s.run.number, s.run.epoch, s.run.phase
    );
    match &s.run.safe_mode {
        Some(reason) => {
            let _ = writeln!(out, "  SAFE MODE ({reason})");
        }
        None => {
            let _ = writeln!(out);
        }
    }
    for line in [&s.run.safe_mode_detail, &s.run.unnoted]
        .into_iter()
        .flatten()
    {
        let _ = writeln!(out, "{line}");
    }
    for pool in &s.pools {
        pool_lines(pool, out);
    }
    for folder in &s.vm_folders {
        let _ = writeln!(
            out,
            "Tart folder {}: {}",
            folder.folder,
            folder.vms.join(" ")
        );
    }
    for folder in &s.settling_bases {
        let _ = writeln!(
            out,
            "Tart folder {folder}: a base there is still being settled; keep the folder"
        );
    }
    for former in &s.quarantined_former_bases {
        let _ = writeln!(
            out,
            "Tart folder {}: the base {} there is quarantined; mayfly keeps it",
            former.folder, former.base
        );
    }
    for problem in &s.tart_folders {
        let _ = writeln!(out, "Tart folders: {}", problem.message);
    }
    for host in &s.hosts {
        let admission = if host.admission_open {
            "open"
        } else {
            "closed"
        };
        let unknown = if host.unknown_placements > 0 {
            format!(", unknown placements {}", host.unknown_placements)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "host {}: admission {admission}, drain {}, leases {}{unknown}",
            host.host, host.drain, host.leases
        );
        if let Some(failing) = &host.failing_listing {
            let waits = if failing.recovery_waits {
                "; recovery waits for it"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "host {}: {} listing failing for {} s{waits}: see `mayfly doctor`",
                host.host, failing.listing, failing.failing_for_secs
            );
        }
        for image in &host.images {
            for note in image_notes(image) {
                let _ = writeln!(out, "host {}: image {}: {note}", host.host, image.image);
            }
        }
    }
    let phases: Vec<String> = s
        .attempts
        .by_phase
        .iter()
        .map(|(phase, n)| format!("{phase}={n}"))
        .collect();
    let _ = writeln!(
        out,
        "attempts: {}; unknown effects {}",
        if phases.is_empty() {
            "none".to_owned()
        } else {
            phases.join(" ")
        },
        s.attempts.unknown_effects
    );
    for desync in &s.attempts.desync {
        let _ = writeln!(
            out,
            "desync: attempt {} (pool {}, vm {}): {}",
            desync.attempt, desync.pool, desync.vm, desync.note
        );
    }
    for case in &s.attempts.quarantine_cases {
        let level = case
            .level
            .as_ref()
            .map_or_else(String::new, |level| format!(", {level}"));
        let waits = if case.resolution.is_some() {
            "its delete was cut off and its VM is still kept: resolve it with --delete again"
        } else {
            "its VM is kept until an operator resolves the case"
        };
        let _ = writeln!(
            out,
            "quarantine: attempt {} ({}{level}): {waits}",
            case.attempt, case.reason
        );
    }
    for limited in &s.attempts.provider_limited {
        let _ = writeln!(
            out,
            "unanswered: attempt {} (pool {}, {}): {}",
            limited.attempt, limited.pool, limited.directive, limited.note
        );
    }
    for guest in &s.attempts.silent_guests {
        let _ = writeln!(
            out,
            "no answer: attempt {} (pool {}, vm {}): {}",
            guest.attempt, guest.pool, guest.vm, guest.note
        );
    }
    for unread in &s.attempts.unread_folders {
        let _ = writeln!(
            out,
            "vm not read: attempt {} (pool {}, vm {}): {}",
            unread.attempt, unread.pool, unread.vm, unread.note
        );
    }
    let sizing: Vec<String> = s
        .sizing
        .iter()
        .map(|v| match &v.reason {
            Some(reason) => format!("{}={} ({}, {reason})", v.key, v.value, v.source),
            None => format!("{}={} ({})", v.key, v.value, v.source),
        })
        .collect();
    let _ = writeln!(out, "sizing: {}", sizing.join(", "));
    for digest in &s.unmeasured_images {
        let _ = writeln!(
            out,
            "sizing: image {digest} not measured (its disk is unknown)"
        );
    }
    if let Some(address) = &s.metrics {
        let _ = writeln!(out, "metrics: http://{address}/metrics (loopback only)");
    }
}

fn pool_lines(pool: &PoolStatus, out: &mut dyn Write) {
    let _ = write!(
        out,
        "pool {}: {}, image {}",
        pool.name,
        pool.mode,
        pool.image.as_deref().unwrap_or("none")
    );
    if pool.tripped.is_empty() {
        let _ = writeln!(out);
    } else {
        let tripped: Vec<&str> = pool.tripped.iter().map(|t| t.digest.as_str()).collect();
        let _ = writeln!(out, ", breaker tripped for {}", tripped.join(", "));
    }
    for on in &pool.hosts {
        let terms = if on.terms_open { "open" } else { "closed" };
        let _ = writeln!(
            out,
            "  on host {}: terms {terms}, placement {}, leases {}",
            on.host,
            on.placement.as_deref().unwrap_or("none"),
            on.leases
        );
    }
}

fn vms(list: &VmList, out: &mut dyn Write) {
    if list.vms.is_empty() {
        let _ = writeln!(out, "no VMs");
    }
    for vm in &list.vms {
        let _ = write!(
            out,
            "{} {} {} {} {}",
            vm.attempt, vm.pool, vm.host, vm.vm, vm.phase
        );
        if let Some(folder) = &vm.tart_folder {
            let _ = write!(out, " in {folder}");
        }
        if let Some(pending) = &vm.pending {
            let unknown = if vm.pending_unknown {
                " (outcome unknown)"
            } else {
                ""
            };
            let _ = write!(out, " waiting on {pending}{unknown}");
        }
        match &vm.note {
            Some(note) => {
                let _ = writeln!(out, ": {note}");
            }
            None => {
                let _ = writeln!(out);
            }
        }
    }
}

fn case_line(case: &QuarantinedVm, out: &mut dyn Write) {
    let state = match (&case.resolution, &case.level) {
        (Some(resolution), _) => resolution.as_str(),
        (None, Some(level)) => level.as_str(),
        (None, None) if case.inspected => "inspected",
        (None, None) => "open",
    };
    let _ = write!(
        out,
        "{} {} {} {} {} {state} since {}",
        case.attempt, case.pool, case.host, case.vm, case.reason, case.opened_at
    );
    match &case.note {
        Some(note) => {
            let _ = writeln!(out, ": {note}");
        }
        None => {
            let _ = writeln!(out);
        }
    }
}

fn case_details(case: &QuarantinedVm, out: &mut dyn Write) {
    let unknown = if case.pending_unknown {
        " (outcome unknown)"
    } else {
        ""
    };
    let memory = case
        .memory_bytes
        .map_or_else(String::new, |bytes| format!(", {} MiB memory", bytes >> 20));
    let macos = if case.macos_guest {
        ", a macOS guest slot"
    } else {
        ""
    };
    if let Some(now) = case.current_reason.as_ref().filter(|r| **r != case.reason) {
        let _ = writeln!(out, "  reason now {now}");
    }
    let _ = writeln!(
        out,
        "  phase {}{}\n  held {} GiB disk{memory}{macos}\n  instance {}\n  evidence {}",
        case.phase,
        case.pending
            .as_ref()
            .map_or_else(String::new, |p| format!(", waiting on {p}{unknown}")),
        case.disk_bytes >> 30,
        case.instance_id.as_deref().unwrap_or("not recorded"),
        if case.evidence.is_empty() {
            "none".to_owned()
        } else {
            case.evidence.join(", ")
        }
    );
}

/// Prints one streamed `events` answer; `false` once the output cannot be written.
pub fn event(result: &Value, as_json: bool, out: &mut dyn Write) -> bool {
    if wire::read::<Following>(result).is_some() {
        return true;
    }
    let line = if as_json {
        result.to_string()
    } else if let Some(lagged) = wire::read::<Lagged>(result) {
        format!(
            "({} committed units not shown: this follower fell behind)",
            lagged.lagged
        )
    } else if let Some(event) = wire::read::<EventLine>(result) {
        format!(
            "{} {}@{} {} v{} {}",
            event.recorded_at,
            event.stream,
            event.revision,
            event.kind,
            event.schema_version,
            event.payload
        )
    } else {
        result.to_string()
    };
    writeln!(out, "{line}").is_ok() && out.flush().is_ok()
}
