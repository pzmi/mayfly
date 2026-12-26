//! Quarantine (P16, `doc/domain-model.md` §7; CP-06; ADR 0025): each quarantined attempt has a
//! case that waits for an operator, its lease keeps holding what its VM uses, and the case grows
//! louder with time.
//!
//! **Nothing here acts on a VM.** The policy ([`QuarantinePolicy`]) and the escalation
//! ([`Escalation`]) write to the case and the lease only; the attempt saga stops the VM unless a
//! job is live (ADR 0076). A VM leaves quarantine for deletion only when an operator resolves its
//! case ([`resolve`]), and by itself only when an observation shows it gone (I28). Pinned by
//! `tests/store/quarantine.rs::should_keep_the_vm_when_time_and_escalations_pass`.
//!
//! **The policy is a durable consumer** of attempt streams ([`Consumer`]). It reads where the
//! attempt is now: while quarantined, the lease is held (in full, or its disk and slot once the
//! VM is stopped) and, for each `AttemptQuarantined`, a case is opened. Its commands' ids derive
//! from the event's, so a redelivery opens nothing again, after a resolution too (pinned by
//! `tests/store/quarantine.rs::should_open_nothing_again_when_the_quarantine_is_redelivered_after_a_resolution`).
//! An attempt an observation already took out of quarantine gets no case.
//!
//! **The escalation is a pass** over the open cases: what is due is read from the journaled
//! opening, so it survives a restart and repeats nothing.
//!
//! **A resolution checks what the aggregate cannot** (KER-10F): the case is addressed by its
//! attempt; a release rests on a complete listing asked for after the case opened that does not
//! list the VM ([`Inventories::absent_since`]); a delete retires the attempt only while its
//! recorded instance id, which the `DeleteVm` carries as its proof and the data plane compares
//! again (ADR 0026), is the one the case was resolved with. The case is saved first: a crash
//! between the two leaves a resolved case and a kept VM, and the same command again finishes it.
//!
//! The model is `formal/quarantine.qnt`; `mayfly-conformance`'s `quarantine` driver runs this
//! module.

use std::collections::BTreeMap;

use mayfly_control_domain::attempt::{
    Attempt, AttemptAbandoned, AttemptCommand, AttemptQuarantined, AttemptState, GuestOs, Phase,
    QuarantineReason, VmCondition, says_stopped,
};
use mayfly_control_domain::host::{Host, HostCommand};
use mayfly_control_domain::operations::quarantine::{
    Case, CasePhase, Disposition, EscalateAfter, EscalationLevel, Holds, QuarantineCase,
    QuarantineCaseCommand, QuarantineCaseState, level_due, next_escalation,
};
use mayfly_control_domain::{Actor, Aggregate, Command, DomainEvent as _, Rejection as _};
use mayfly_domain::{AttemptId, CommandId, Epoch, Millis, ObservationId};

use crate::commands::{CommandError, issue};
use crate::delivery::{Consumer, ConsumerError, Delivery};
use crate::ids::derive;
use crate::inventories::Inventories;
use crate::journal::Journal;
use crate::projection::ProjectionStore;
use crate::projection::views;
use crate::queries::{self, QueryError};
use crate::store::{AggregateStore, Clock, Outcome, Rng, SaveError, SaveRequest, StoreNotifier};

/// The policy's name: the delivery ledger's consumer and the actor of its commands.
pub const QUARANTINE_POLICY: &str = "quarantine_policy";

const ID_DOMAIN: &[u8] = b"mayfly-quarantine-policy-v1\n";

const POLICY: Actor = Actor::Automation {
    policy: QUARANTINE_POLICY,
};

// ---- P16: the case and the lease ---------------------------------------------------------------

/// The quarantine policy over an [`AggregateStore`], issuing under one run's epoch.
pub struct QuarantinePolicy<'s, J, C, R, N> {
    store: &'s AggregateStore<J, C, R, N>,
    run_epoch: Epoch,
}

impl<J, C, R, N> std::fmt::Debug for QuarantinePolicy<'_, J, C, R, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuarantinePolicy")
            .field("run_epoch", &self.run_epoch)
            .finish_non_exhaustive()
    }
}

impl<'s, J: Journal, C: Clock, R: Rng, N: StoreNotifier> QuarantinePolicy<'s, J, C, R, N> {
    /// A policy over `store`, issuing under `run_epoch`.
    pub const fn new(store: &'s AggregateStore<J, C, R, N>, run_epoch: Epoch) -> Self {
        Self { store, run_epoch }
    }

    /// Resolves the open case of an abandoned attempt as given up, once. Pinned by
    /// `tests/store/quarantine.rs::should_resolve_the_case_as_given_up_when_its_attempt_is_abandoned`.
    async fn give_up(&self, instance: &str, event_id: u128) -> Result<(), ConsumerError> {
        let case = self
            .store
            .load::<QuarantineCase>(instance)
            .await
            .map_err(|_| ConsumerError::new("case_unreadable"))?;
        if !matches!(case.phase, CasePhase::Open | CasePhase::Inspected) {
            return Ok(());
        }
        if case.epoch > self.run_epoch {
            return Err(ConsumerError::new("stale_run"));
        }
        self.issue::<QuarantineCase>(
            instance,
            derive(ID_DOMAIN, &[b"given_up", &event_id.to_be_bytes()]),
            QuarantineCaseCommand::ResolveCase {
                disposition: Disposition::GivenUp,
                absence: None,
            },
        )
        .await
    }

    /// Issues `body`; a refusal is the aggregate's answer and handled. The caller read the
    /// stream's epoch first: a stale refusal saved here would answer the newer run too.
    async fn issue<A: Aggregate>(
        &self,
        instance: &str,
        id: u128,
        body: A::Body,
    ) -> Result<(), ConsumerError> {
        let command = Command::new(
            CommandId::from_u128(id),
            self.store.clock().now(),
            self.run_epoch,
            POLICY,
            body,
        );
        match self
            .store
            .execute::<A>(SaveRequest::new(instance, command))
            .await
        {
            Ok(Outcome::Accepted { .. } | Outcome::Refused { .. })
            | Err(SaveError::CommandIdReused { .. }) => Ok(()),
            Err(error) if error.is_retryable() => Err(ConsumerError::new("conflict")),
            Err(_) => Err(ConsumerError::new("save_failed")),
        }
    }
}

impl<J: Journal, C: Clock, R: Rng, N: StoreNotifier> Consumer for QuarantinePolicy<'_, J, C, R, N> {
    const NAME: &'static str = QUARANTINE_POLICY;

    /// Holds the lease and opens the case (see the module docs). Pinned by
    /// `tests/store/quarantine.rs::should_open_one_case_and_hold_the_slot_when_an_attempt_is_quarantined`,
    /// `should_open_no_case_when_an_observation_ended_the_quarantine_first` and
    /// `should_leave_the_case_to_the_newer_run_when_its_stream_moved_past_this_one`.
    async fn handle(&self, delivery: Delivery<'_>) -> Result<(), ConsumerError> {
        let event = delivery.event;
        let Some(instance) = event.stream.as_str().strip_prefix("attempt-") else {
            return Ok(());
        };
        let kind = event.kind.event_type.as_str();
        let quarantined = kind == AttemptQuarantined::EVENT_TYPE;
        if kind == AttemptAbandoned::EVENT_TYPE {
            return self.give_up(instance, event.event_id.as_u128()).await;
        }
        if !quarantined && !says_stopped(kind) {
            return Ok(());
        }
        let attempt = self
            .store
            .load::<Attempt>(instance)
            .await
            .map_err(|_| ConsumerError::new("attempt_unreadable"))?;
        let (Phase::Quarantined { reason, vm }, Some(identity)) =
            (attempt.phase, attempt.identity.as_ref())
        else {
            return Ok(());
        };
        let host = self
            .store
            .load::<Host>(identity.host_id.as_str())
            .await
            .map_err(|_| ConsumerError::new("host_unreadable"))?;
        if host.epoch > self.run_epoch {
            return Err(ConsumerError::new("stale_run"));
        }
        let id = |tag: &[u8]| derive(ID_DOMAIN, &[tag, &event.event_id.as_u128().to_be_bytes()]);
        let vm_running = vm != VmCondition::Stopped;
        let lease = host.leases.get(&identity.attempt_id);
        self.issue::<Host>(
            identity.host_id.as_str(),
            id(b"lease"),
            HostCommand::QuarantineLease {
                attempt_id: identity.attempt_id,
                vm_running,
            },
        )
        .await?;
        // a vanished VM is a desync, never a case (DEC-07): an old journal may still hold one
        // quarantined for it, whose case the aggregate refuses
        if !quarantined {
            return Ok(());
        }
        let case = self
            .store
            .load::<QuarantineCase>(instance)
            .await
            .map_err(|_| ConsumerError::new("case_unreadable"))?;
        if case.epoch > self.run_epoch {
            return Err(ConsumerError::new("stale_run"));
        }
        self.issue::<QuarantineCase>(
            instance,
            id(b"open"),
            QuarantineCaseCommand::OpenCase {
                attempt_id: identity.attempt_id,
                reason,
                instance_id: attempt.instance_id.clone(),
                holds: Holds {
                    disk_bytes: lease.map_or(0, |l| l.resources.disk_bytes),
                    memory_bytes: lease
                        .filter(|_| vm_running)
                        .map(|l| l.resources.memory_bytes),
                    macos_guest: lease.is_some_and(|l| l.os == GuestOs::Macos),
                },
                evidence: vec![event.event_id],
            },
        )
        .await
    }
}

/// A case raised to a level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raised {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Why it is quarantined.
    pub reason: QuarantineReason,
    /// The level.
    pub level: EscalationLevel,
}

/// What one escalation pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Escalated {
    /// The cases raised.
    pub raised: Vec<Raised>,
    /// When the next escalation is due.
    pub next_due: Option<Millis>,
}

/// The escalation of open cases (P16's `T_q1` and `T_q2`).
pub struct Escalation<'s, J, C, R, N> {
    store: &'s AggregateStore<J, C, R, N>,
    run_epoch: Epoch,
    after: EscalateAfter,
}

impl<J, C, R, N> std::fmt::Debug for Escalation<'_, J, C, R, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Escalation")
            .field("run_epoch", &self.run_epoch)
            .field("after", &self.after)
            .finish_non_exhaustive()
    }
}

impl<'s, J, C, R, N> Escalation<'s, J, C, R, N>
where
    J: Journal + ProjectionStore,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
{
    /// An escalation over `store`, issuing under `run_epoch`.
    pub const fn new(
        store: &'s AggregateStore<J, C, R, N>,
        run_epoch: Epoch,
        after: EscalateAfter,
    ) -> Self {
        Self {
            store,
            run_epoch,
            after,
        }
    }

    /// Raises every open case whose attempt is still quarantined to the level its age is due. A
    /// save that fails is made up for by the next pass. Pinned by
    /// `tests/store/quarantine.rs::should_escalate_once_per_level_when_a_case_ages`
    /// and `should_name_no_next_instant_when_a_level_could_not_be_raised`.
    ///
    /// # Errors
    /// [`QueryError`].
    pub async fn pass(&self) -> Result<Escalated, QueryError> {
        let reads = self.store.journal();
        let cases = queries::quarantine_cases(reads).await?;
        let mut out = Escalated::default();
        if cases.values().all(|case| !case.open) {
            return Ok(out);
        }
        let attempts: BTreeMap<AttemptId, String> = queries::all_rows::<views::Attempts, J>(reads)
            .await?
            .into_iter()
            .map(|(_, row)| (row.attempt_id, row.phase))
            .collect();
        let now = self.store.clock().now();
        for row in cases.into_values().filter(|case| case.open) {
            let held = attempts
                .get(&row.attempt_id)
                .is_some_and(|phase| phase == "quarantined");
            if !held {
                continue;
            }
            let case = Case {
                attempt_id: row.attempt_id,
                reason: row.reason,
                instance_id: row.instance_id,
                holds: row.holds,
                evidence: row.evidence,
                opened_at: row.opened_at,
            };
            let mut level = row.escalation;
            if let Some(due) = level_due(self.after, &case, now)
                && level < Some(due)
            {
                if !self.raise(&case, due).await {
                    // tried again at the caller's own interval: a due time in the past would spin
                    continue;
                }
                level = Some(due);
                out.raised.push(Raised {
                    attempt_id: case.attempt_id,
                    reason: case.reason,
                    level: due,
                });
            }
            let next = next_escalation(self.after, &case, level);
            out.next_due = match (out.next_due, next) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        Ok(out)
    }

    async fn raise(&self, case: &Case, level: EscalationLevel) -> bool {
        let instance = case.attempt_id.to_string();
        let tag: &[u8] = match level {
            EscalationLevel::Ticket => b"ticket",
            EscalationLevel::Page => b"page",
        };
        let id = derive(
            ID_DOMAIN,
            &[
                tag,
                instance.as_bytes(),
                &case.opened_at.get().to_be_bytes(),
                &self.run_epoch.get().to_be_bytes(),
            ],
        );
        let command = Command::new(
            CommandId::from_u128(id),
            self.store.clock().now(),
            self.run_epoch,
            POLICY,
            QuarantineCaseCommand::EscalateCase { level },
        );
        matches!(
            self.store
                .execute::<QuarantineCase>(SaveRequest::new(instance, command))
                .await,
            Ok(Outcome::Accepted { .. })
        )
    }
}

// ---- the operator --------------------------------------------------------------------------------

/// How an operator resolves a case (`mayfly quarantine resolve`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// Delete the VM, with its proof.
    Delete,
    /// Close the case of a VM a listing proves gone.
    Release,
    /// Keep the VM, and what it holds, as it is.
    Keep,
}

/// `mayfly quarantine inspect`: the operator looked at the open case. Pinned by
/// `tests/store/quarantine.rs::should_record_the_operator_when_a_case_is_inspected`.
///
/// # Errors
/// [`CommandError`]: `not_open`, `resolved`, `operator_only`, `stale_run`.
pub async fn inspect<J, C, R, N>(
    store: &AggregateStore<J, C, R, N>,
    attempt: AttemptId,
    actor: Actor,
    run_epoch: Epoch,
) -> Result<(), CommandError>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
{
    issue::<QuarantineCase, J, C, R, N>(
        store,
        &attempt.to_string(),
        &[b"inspect_case"],
        actor,
        run_epoch,
        QuarantineCaseCommand::InspectCase,
    )
    .await
}

/// `mayfly quarantine resolve`, of the case of `attempt` (see the module docs). A VM once kept
/// may be taken up again: its case is opened anew first, so a release then needs a listing
/// asked for after that. Pinned by
/// `tests/store/quarantine.rs::should_refuse_the_release_when_the_listing_does_not_prove_the_absence`,
/// `should_delete_with_the_resolved_instance_id_when_an_operator_resolves`,
/// `should_finish_the_delete_when_a_crash_cut_it_off` and
/// `should_reopen_the_case_when_a_kept_vm_is_resolved_again`.
///
/// # Errors
/// [`CommandError`]: a refusal by its code. Of the case: `not_open`, `resolved`,
/// `operator_only`, `no_proof`, `stale_run`. Of a release: `not_this_host` and
/// [`crate::inventories::NotProven`]'s. Of a delete: `instance_mismatch`, and the attempt's own
/// (`not_quarantined`, a pending directive's). Nothing is recorded on the case of a delete the
/// attempt would refuse.
pub async fn resolve<J, C, R, N>(
    store: &AggregateStore<J, C, R, N>,
    inventories: &Inventories,
    attempt: AttemptId,
    resolution: Resolution,
    actor: Actor,
    run_epoch: Epoch,
) -> Result<(), CommandError>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
{
    let instance = attempt.to_string();
    let load = || async {
        let case = store.load::<QuarantineCase>(&instance).await?;
        Ok((case, store.load::<Attempt>(&instance).await?))
    };
    let (mut case, state) = load().await.map_err(CommandError::Save)?;
    // no resolution is an operator's to make of a case whose folder they gave up, also before
    // the policy has recorded that: its VM is in no listing, and may be there all the same
    if state.abandoned {
        return Err(CommandError::Refused("given_up_with_folder"));
    }
    let held = matches!(state.phase, Phase::Quarantined { .. });
    if resolution == Resolution::Delete {
        retirable(&case, &state, store.clock().now(), actor, run_epoch)?;
    }
    if case.phase == CasePhase::Resolved(Disposition::Keep)
        && held
        && resolution != Resolution::Keep
        && let Some(kept) = case.case.clone()
    {
        operate(
            store,
            attempt,
            b"reopen_case",
            actor,
            run_epoch,
            reopening(kept),
        )
        .await?;
        case = load().await.map_err(CommandError::Save)?.0;
    }
    let (disposition, absence) = match resolution {
        Resolution::Delete => (Disposition::DeleteWithProof, None),
        Resolution::Release => (
            Disposition::ReleasedObservedAbsent,
            Some(proof_of_absence(inventories, &case, &state)?),
        ),
        Resolution::Keep => (Disposition::Keep, None),
    };
    // resolved as a delete before, and the attempt still quarantined: only the second half is left
    let cut_off = resolution == Resolution::Delete
        && case.phase == CasePhase::Resolved(Disposition::DeleteWithProof);
    if !cut_off {
        operate(
            store,
            attempt,
            b"resolve_case",
            actor,
            run_epoch,
            QuarantineCaseCommand::ResolveCase {
                disposition,
                absence,
            },
        )
        .await?;
    }
    if resolution == Resolution::Delete {
        issue::<Attempt, J, C, R, N>(
            store,
            &instance,
            &[b"resolve_quarantine"],
            actor,
            run_epoch,
            AttemptCommand::ResolveQuarantine,
        )
        .await?;
    }
    Ok(())
}

/// Saves an operator's command on the case of `attempt`.
async fn operate<J, C, R, N>(
    store: &AggregateStore<J, C, R, N>,
    attempt: AttemptId,
    name: &[u8],
    actor: Actor,
    run_epoch: Epoch,
    body: QuarantineCaseCommand,
) -> Result<(), CommandError>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
{
    // what is asked is part of the id: two resolutions against one revision are two commands
    let asked = match &body {
        QuarantineCaseCommand::ResolveCase {
            disposition,
            absence,
        } => format!("{disposition:?}/{absence:?}"),
        QuarantineCaseCommand::OpenCase { .. }
        | QuarantineCaseCommand::InspectCase
        | QuarantineCaseCommand::EscalateCase { .. } => String::new(),
    };
    issue::<QuarantineCase, J, C, R, N>(
        store,
        &attempt.to_string(),
        &[name, asked.as_bytes()],
        actor,
        run_epoch,
        body,
    )
    .await
}

fn reopening(kept: Case) -> QuarantineCaseCommand {
    QuarantineCaseCommand::OpenCase {
        attempt_id: kept.attempt_id,
        reason: kept.reason,
        instance_id: kept.instance_id,
        holds: kept.holds,
        evidence: kept.evidence,
    }
}

/// Whether a delete may go on: the attempt would accept its retirement now, and its recorded
/// instance id is the case's (a case without one has no proof, which the aggregate refuses).
fn retirable(
    case: &QuarantineCaseState,
    attempt: &AttemptState,
    now: Millis,
    actor: Actor,
    run_epoch: Epoch,
) -> Result<(), CommandError> {
    let Some(opened) = case.case.as_ref() else {
        return Err(CommandError::Refused("not_open"));
    };
    let probe = Command::new(
        CommandId::from_u128(0),
        now,
        run_epoch,
        actor,
        AttemptCommand::ResolveQuarantine,
    );
    Attempt::decide(attempt, probe).map_err(|r| CommandError::Refused(r.code()))?;
    let matches = opened.instance_id.is_none() || opened.instance_id == attempt.instance_id;
    if matches {
        Ok(())
    } else {
        Err(CommandError::Refused("instance_mismatch"))
    }
}

/// The complete listing that proves the VM of `attempt` absent since its case opened.
fn proof_of_absence(
    inventories: &Inventories,
    case: &QuarantineCaseState,
    attempt: &AttemptState,
) -> Result<ObservationId, CommandError> {
    let (Some(opened), Some(identity)) = (case.case.as_ref(), attempt.identity.as_ref()) else {
        return Err(CommandError::Refused("not_open"));
    };
    if identity.host_id != *inventories.host() {
        return Err(CommandError::Refused("not_this_host"));
    }
    inventories
        .absent_since(&identity.vm_name.to_string(), opened.opened_at)
        .map_err(|why| CommandError::Refused(why.code()))
}
