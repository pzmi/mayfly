//! The lifecycle driver (ver §6.2 item 3): `formal/lifecycle.qnt` against the `Attempt`
//! aggregate, every stimulus a command saved through the control plane's one write path,
//! [`AggregateStore::save`], over the in-memory journal, and every observation read back from
//! the journal (the stream folded with the aggregate's `evolve`), never from the model.
//!
//! # What is compared
//!
//! [`expected`] projects the model's attempt record `a`; [`LifecycleDriver::observe`] projects
//! the folded `AttemptState`. The fields, by name:
//!
//! | Field | Model (`a`) | Implementation (`AttemptState`) |
//! |:--|:--|:--|
//! | `phase` | `phase` | `phase`'s variant (`Backoff`, `Quarantined` without their data) |
//! | `stage` | `stage` while `Backoff`, else `-` | the `Backoff` stage, else `-` |
//! | `tries` | `tries` | `tries` |
//! | `pending` | `pending` | the pending directive's tag, or `none` |
//! | `unknown` | `unknown` | the pending outcome is `Unknown` |
//! | `sent` | `sent` while a directive is pending, else `false` | the pending directive is sent (`DirectiveSent`) |
//! | `name` | `name` | `identity.slot` (the driver starts slot `name`) |
//! | `generation` | `generation` | `identity.generation` |
//! | `instance` | `instance` (0: none) | `instance_id`, mapped back to the model's number |
//! | `vm_running` | `vmRunning` | `vm_running` |
//! | `epoch` | `epoch` | `epoch` |
//! | `granted` | `granted` | `grant_ref` is set |
//! | `fresh_verification` | `freshEpoch == epoch` | `fresh_verification` |
//! | `jit` | `jit` | `jit`'s variant |
//! | `job` | `job` (0: none) | `job_binding` |
//! | `retire_requested` | `retireRequested` | `retirement_requested` is set |
//! | `diagnostics` | `diagnostics` | `diagnostics` |
//! | `runner_exited` | `runnerExited` | `runner_exited` |
//! | `vanished` | `vanished` | `vanished` is set (`VmVanished` recorded) |
//! | `abandoned` | `abandoned` | `abandoned` (`AttemptAbandoned` recorded, OPS-01C) |
//! | `dereg` | `dereg` | `stop_deregistration` (`none`, `requested`, `confirmed`, `busy`) |
//! | `hold` | `hold` | `cleanup_held` (`CleanupHeld` recorded, `CleanupReleased` not after it) |
//! | `issues_while_held` | `false`: `nextDirective` answers none while `hold` | `cleanup_held` and the saga's table (`next_step`, or a control's) answers `Issue` |
//! | `refused` | `-`: every model step is an accepted transition | the last command's refusal code, else `-` |
//!
//! # What is abstracted
//!
//! - The ghost `g` (history for the invariants) and the provider's world `w` are not compared:
//!   `w` is the environment, read only where [`LifecycleDriver::MODEL_READS`] declares it (the
//!   instance id a clone got and the inventory's listing), and the invariants are checked by
//!   Quint while the trace is made.
//! - `jitLeaked` has no field in the aggregate: a launch of unknown outcome is `jit = taken`,
//!   an orphaned handle `jit = orphaned`, and the consequence (no job is ever bound) shows as a
//!   refusal only if the model offers `bindJob`, which it never does then.
//! - `freshEpoch` is compared as "fresh in the current epoch"; the aggregate keeps no number.
//! - `heldBeforeAdoption` is not compared: it stands for start-up's hold decided under the next
//!   run's epoch (the driver sends `HoldCleanup` under it) before the adoption reaches that run,
//!   which the aggregate shows only as a `ReleaseCleanup` refused `not_adopted`, a step the model
//!   never takes. `issues_while_held` is the saga half of the hold; the sink half (the relay's
//!   `LinkSink`) is not driven, and is pinned by the Rust tests only.
//! - `vanished` is the model's flag, set with `Lost` and never cleared (its
//!   `vanishedClosedForGood`, DEC-07), and the aggregate's recorded `VmVanished`; how the
//!   absence was found (`VanishDiscovery`) is the driver's, not the model's.
//! - `effectApplied` (the data plane executed the pending directive and its reply has not
//!   come, or never will: the run that sent it died, CP-04D) changes only `w`, so it drives
//!   nothing; the reply, the adoption or the inventory that follows is the stimulus. So does
//!   `lateCloneLands` (a superseded clone's VM appearing under the name).
//! - `listingIncomplete` is two stimuli in one: the inventory's `InventoryIncomplete`, which is
//!   never routed to an attempt (I25), and the data plane's `Unknown{listing_incomplete}` for a
//!   directive it re-observes. The driver sends the latter, `OutcomeUnknown`, only when the
//!   folded attempt has a clone, start, stop or delete in flight, and nothing otherwise.
//! - DP-10's race between `tart list` and `tart get` happens inside the data plane's listing:
//!   `vmVanishedBeforeGet` (the get answered that the VM does not exist) reaches the attempt as
//!   the inventory's absence, `VmAbsent`, exactly as `inventoryAbsent` does, and `getFailed`
//!   (any other failure of the get) as `listingIncomplete` does; the world's removal in the same
//!   step is environment.
//! - `jobCompletes` and `runnerDeregistered` (GH-12) change only `w`: GitHub's `JobCompleted` and
//!   the runner's removal are recorded on the registration, never on the attempt, so they drive
//!   nothing. What the policy read there
//!   reaches the attempt as the retirement's reason: `retireJobDone` is
//!   `RequestRetirement{job_done}` and `retireExitedMidJob` `RequestRetirement{guest_died}`,
//!   which the aggregate decides by. The grace and the probe are the registration manager's
//!   and are not driven (`mayfly-control`'s `tests/store/registration/job_end.rs` pins them).
//! - Ids, deadlines, refusal and quarantine reasons, any other retirement's reason, guest facts
//!   and diagnostics digests are minted by the driver; the model has none of them.
//! - Rust-only rows (`NotStarted`, stale observations, the run-epoch fence of I18, actor
//!   checks other than `ResolveQuarantine`) are never driven: the model starts at `Reserved` and
//!   every command is issued in the driver's current run epoch.
//!
//! # Stimuli
//!
//! The model's `issueNext` is the saga's decision: the driver reads the folded attempt with the
//! saga's pure table, `attempt::next_step` (CP-02), and saves `IssueNext` only when it answers
//! `Issue`; any other step is recorded as the refusal `saga_idle`, so a model state where the
//! saga would not issue shows as a divergence on `refused` (and `pending`). The consumer around
//! the table (ids, timers) is not driven. Observations carry the driver's current run epoch, as answers
//! re-delivered in the session after an adoption would. `prepareAtOnce` is the sequence of
//! stimuli it stands for, compared once at its end.
//!
//! The aggregate is a type parameter: the negative controls swap in a wrapper that answers one
//! row differently (`tests/lifecycle.rs`).

use std::marker::PhantomData;

use mayfly_control::journal::{Journal, StreamId};
use mayfly_control::store::{
    AggregateStore, NoNotifier, Outcome, SaveError, SaveRequest, decode_event, stream_of,
};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, AttemptState, Diagnostics, DirectiveTag, Fact,
    GuestFacts, GuestOs, GuestRejection, Jit, Observation as Seen, Outcome as PendingOutcome,
    Phase, QuarantineReason, RefusalReason, RetireReason, RunnerRequestId, SagaStep, Stage,
    StartAttempt, StopDeregistration, next_step, questions,
};
use mayfly_control_domain::{Actor, Aggregate, Command, ControlAggregates, Rejection};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest,
    Millis, ObservationId, PoolName, ProviderInstanceId, Sample, SecretHandleId, Slot,
};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::journal::MemoryJournal;

use crate::itf::State;
use crate::replay::{DriverError, ModelView, Observation, Step};

/// The model's retry budget (`BUDGET`), given to `StartAttempt`.
pub const RETRY_BUDGET: u32 = 2;

/// The model's "no value" (`NONE`).
const NONE: i128 = 0;

/// The instance id the provider gives the model's instance `n`.
#[must_use]
pub fn instance_id(n: i128) -> ProviderInstanceId {
    ProviderInstanceId::new(&format!("0a:00:00:00:00:{n:02x}"))
        .unwrap_or_else(|_| ProviderInstanceId::sample())
}

/// The model's number of an instance id [`instance_id`] made, or the id itself.
fn instance_number(id: &ProviderInstanceId) -> String {
    id.as_str()
        .strip_prefix("0a:00:00:00:00:")
        .and_then(|hex| i128::from_str_radix(hex, 16).ok())
        .map_or_else(|| format!("?{id}"), |n| n.to_string())
}

/// The aggregates a lifecycle driver can run: `Attempt`, or a wrapper with its types. A wrapper
/// may also answer the saga's table differently ([`AttemptLike::saga_step`]), so a negative
/// control can mutate the saga as well as the aggregate.
pub trait AttemptLike:
    Aggregate<State = AttemptState, Body = AttemptCommand, Event = AttemptEvent>
{
    /// The saga's next step for `state`: `attempt::next_step`, unless a control mutates it.
    #[must_use]
    fn saga_step(state: &AttemptState) -> SagaStep {
        next_step(state)
    }
}

impl AttemptLike for Attempt {}

/// The canonical observation of a model state (the table in the module docs).
///
/// # Errors
/// [`DriverError::BadRead`] when `a` lacks a field.
pub fn expected(state: &State) -> Result<Observation, DriverError> {
    let a = state
        .vars
        .get("a")
        .ok_or_else(|| DriverError::BadRead("no variable a".to_owned()))?;
    let get = |name: &str| {
        a.field(name)
            .ok_or_else(|| DriverError::BadRead(format!("no field a.{name}")))
    };
    let int = |name: &str| {
        get(name)?
            .as_int()
            .ok_or_else(|| DriverError::BadRead(format!("a.{name} is not an integer")))
    };
    let flag = |name: &str| {
        get(name)?
            .as_bool()
            .ok_or_else(|| DriverError::BadRead(format!("a.{name} is not a boolean")))
    };
    let text = |name: &str| {
        get(name)?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| DriverError::BadRead(format!("a.{name} is not a string")))
    };
    let phase = text("phase")?;
    let none_or = |n: i128| {
        if n == NONE {
            "-".to_owned()
        } else {
            n.to_string()
        }
    };
    let mut o = Observation::default();
    o.set(
        "stage",
        if phase == "Backoff" {
            text("stage")?
        } else {
            "-".to_owned()
        },
    );
    o.set("vanished", flag("vanished")?);
    o.set("abandoned", flag("abandoned")?);
    o.set("phase", phase);
    o.set("tries", int("tries")?);
    o.set("pending", text("pending")?);
    o.set("unknown", flag("unknown")?);
    o.set("sent", flag("sent")? && text("pending")? != "none");
    // the count that gives a verification up (CP-17): compared at every step, since a wrong one would show
    // only in the few traces that go on to the giving up
    let questions = int("earlier")? + i128::from(flag("counted")?);
    let verifying = text("pending")? == "VerifyGuest";
    o.set("questions", if verifying { questions } else { 0 });
    o.set("not_begun", verifying && flag("notBegun")?);
    o.set("name", int("name")?);
    o.set("generation", int("generation")?);
    o.set("instance", none_or(int("instance")?));
    o.set("vm_running", flag("vmRunning")?);
    o.set("epoch", int("epoch")?);
    o.set("granted", flag("granted")?);
    o.set("fresh_verification", int("freshEpoch")? == int("epoch")?);
    o.set("jit", text("jit")?);
    o.set("job", none_or(int("job")?));
    o.set("retire_requested", flag("retireRequested")?);
    o.set("diagnostics", text("diagnostics")?);
    o.set("runner_exited", flag("runnerExited")?);
    o.set("dereg", text("dereg")?);
    o.set("hold", flag("hold")?);
    // the model's saga issues nothing while held (`nextDirective`'s first guard)
    o.set("issues_while_held", false);
    o.set("refused", "-");
    Ok(o)
}

/// The canonical observation of a folded attempt (the table in the module docs), with the
/// saga's real table.
#[must_use]
pub fn observe_state(state: &AttemptState, refused: Option<&str>) -> Observation {
    observe_with(state, refused, next_step)
}

/// [`observe_state`] with the saga's table `saga` (a control's, or the real one).
#[must_use]
pub fn observe_with(
    state: &AttemptState,
    refused: Option<&str>,
    saga: fn(&AttemptState) -> SagaStep,
) -> Observation {
    let mut o = Observation::default();
    let (phase, stage) = match state.phase {
        Phase::NotStarted => ("NotStarted", "-"),
        Phase::Reserved => ("Reserved", "-"),
        Phase::Cloning => ("Cloning", "-"),
        Phase::Booting => ("Booting", "-"),
        Phase::Verifying => ("Verifying", "-"),
        Phase::Prepared => ("Prepared", "-"),
        Phase::Activating => ("Activating", "-"),
        Phase::Listening => ("Listening", "-"),
        Phase::Busy => ("Busy", "-"),
        Phase::Finished => ("Finished", "-"),
        Phase::Retiring => ("Retiring", "-"),
        Phase::Deleting => ("Deleting", "-"),
        Phase::Deleted => ("Deleted", "-"),
        Phase::Lost => ("Lost", "-"),
        Phase::Backoff { stage, .. } => (
            "Backoff",
            match stage {
                Stage::Clone => "clone",
                Stage::Boot => "boot",
                Stage::Verify => "verify",
                Stage::Activate => "activate",
            },
        ),
        Phase::Quarantined { .. } => ("Quarantined", "-"),
        Phase::Closed => ("Closed", "-"),
    };
    o.set("phase", phase);
    o.set("stage", stage);
    o.set("tries", state.tries);
    o.set(
        "pending",
        state.pending.map_or("none", |p| match p.tag {
            DirectiveTag::CloneVm => "CloneVm",
            DirectiveTag::StartVm => "StartVm",
            DirectiveTag::VerifyGuest => "VerifyGuest",
            DirectiveTag::LaunchRunner => "LaunchRunner",
            DirectiveTag::ExportDiagnostics => "ExportDiagnostics",
            DirectiveTag::StopVm => "StopVm",
            DirectiveTag::DeleteVm => "DeleteVm",
        }),
    );
    o.set(
        "unknown",
        state
            .pending
            .is_some_and(|p| matches!(p.outcome, PendingOutcome::Unknown { .. })),
    );
    o.set("sent", state.pending.is_some_and(|p| p.sent));
    let verification = state.pending.filter(|p| p.tag == DirectiveTag::VerifyGuest);
    o.set("questions", verification.as_ref().map_or(0, questions));
    o.set("not_begun", verification.is_some_and(|p| p.not_begun));
    let (name, generation) = state.identity.as_ref().map_or_else(
        || ("-".to_owned(), "-".to_owned()),
        |i| (i.slot.get().to_string(), i.generation.get().to_string()),
    );
    o.set("name", name);
    o.set("generation", generation);
    o.set(
        "instance",
        state
            .instance_id
            .as_ref()
            .map_or_else(|| "-".to_owned(), instance_number),
    );
    o.set("vm_running", state.vm_running);
    o.set("epoch", state.epoch.get());
    o.set("granted", state.grant_ref.is_some());
    o.set("fresh_verification", state.fresh_verification);
    o.set(
        "jit",
        match state.jit {
            Jit::None => "none",
            Jit::Issued(..) => "issued",
            Jit::Taken(..) => "taken",
            Jit::Orphaned(..) => "orphaned",
        },
    );
    o.set(
        "job",
        state
            .job_binding
            .map_or_else(|| "-".to_owned(), |RunnerRequestId(n)| n.to_string()),
    );
    o.set("retire_requested", state.retirement_requested.is_some());
    o.set(
        "diagnostics",
        match state.diagnostics {
            Diagnostics::NotTaken => "none",
            Diagnostics::Exported => "exported",
            Diagnostics::Lost => "lost",
        },
    );
    o.set("runner_exited", state.runner_exited);
    o.set(
        "dereg",
        match state.stop_deregistration {
            StopDeregistration::NotNeeded => "none",
            StopDeregistration::Requested => "requested",
            StopDeregistration::Confirmed => "confirmed",
            StopDeregistration::RefusedBusy => "busy",
        },
    );
    o.set("vanished", state.vanished.is_some());
    o.set("abandoned", state.abandoned);
    o.set("hold", state.cleanup_held);
    o.set(
        "issues_while_held",
        state.cleanup_held && matches!(saga(state), SagaStep::Issue(..) | SagaStep::IssueAt { .. }),
    );
    o.set("refused", refused.unwrap_or("-"));
    o
}

type Store = AggregateStore<MemoryJournal, FakeClock, SeededRng, NoNotifier>;

/// The policy the driver's automation commands are recorded under.
const SAGA: Actor = Actor::Automation {
    policy: "attempt_saga",
};
const POLICY: Actor = Actor::Automation {
    policy: "conformance_driver",
};
const OPERATOR: Actor = Actor::Operator { uid: 501 };
const RELAY: Actor = Actor::Automation {
    policy: "directive_relay",
};
/// Every directive's deadline, the one `issueNext` gives and `relaySend` records.
const DEADLINE: Millis = Millis::new(1_700_000_060_000);

/// Drives one attempt stream of aggregate `A` (normally `Attempt`) through `AggregateStore`
/// over a fresh `MemoryJournal`.
pub struct LifecycleDriver<A: AttemptLike> {
    store: Store,
    journal: MemoryJournal,
    stream: StreamId,
    instance: String,
    run_epoch: u64,
    next_id: u128,
    refused: Option<&'static str>,
    aggregate: PhantomData<A>,
}

impl<A: AttemptLike> std::fmt::Debug for LifecycleDriver<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LifecycleDriver")
            .field("stream", &self.stream)
            .field("run_epoch", &self.run_epoch)
            .finish_non_exhaustive()
    }
}

/// The attempt the driver starts (one stream per replay).
const ATTEMPT: u128 = 0xA77E;

impl<A: AttemptLike> LifecycleDriver<A> {
    /// A driver over an empty journal.
    ///
    /// # Errors
    /// [`DriverError::Harness`] when the store cannot be built.
    pub fn new() -> Result<Self, DriverError> {
        let journal = MemoryJournal::new();
        let store = AggregateStore::new::<ControlAggregates>(
            journal.clone(),
            FakeClock::at(Millis::new(1_700_000_000_000)),
            SeededRng::new(1),
            NoNotifier,
        )
        .map_err(|e| DriverError::Harness(e.to_string()))?;
        let instance = format!("{:032x}", ATTEMPT);
        let stream = stream_of::<A>(&instance).map_err(|e| DriverError::Harness(e.to_string()))?;
        Ok(Self {
            store,
            journal,
            stream,
            instance,
            run_epoch: 1,
            next_id: 0,
            refused: None,
            aggregate: PhantomData,
        })
    }

    fn mint(&mut self) -> u128 {
        self.next_id += 1;
        self.next_id
    }

    /// The attempt as the journal records it: its stream folded with `A::evolve`.
    ///
    /// # Errors
    /// [`DriverError::Harness`] when the stream cannot be read or decoded.
    pub fn state(&self) -> Result<AttemptState, DriverError> {
        let recorded = block_on(self.journal.read_stream(&self.stream, None, None))
            .map_err(|e| DriverError::Harness(e.to_string()))?;
        recorded.iter().try_fold(A::initial(), |state, event| {
            decode_event::<AttemptEvent>(event)
                .map(|e| A::evolve(state, &e))
                .map_err(|e| DriverError::Harness(format!("{e:?}")))
        })
    }

    /// Saves `body` as `actor` in the current run epoch; a refusal is recorded for the
    /// observation and stops a composite step.
    fn send(&mut self, actor: Actor, body: AttemptCommand) -> Result<bool, DriverError> {
        self.send_at(actor, body, Millis::new(1_700_000_000_000))
    }

    fn observation(&mut self, fact: Fact) -> Result<bool, DriverError> {
        let generation = self
            .state()?
            .identity
            .map_or(Generation::FIRST, |i| i.generation);
        let id = self.mint();
        let body = AttemptCommand::RecordObservation(Seen {
            observation_id: ObservationId::from_u128(0x0B5_0000 + id),
            epoch: Epoch::new(self.run_epoch),
            generation,
            fact,
        });
        self.send(SAGA, body)
    }

    /// Saves `body` as `actor` issued at `at` (the saga's timer issues past a deadline).
    fn send_at(
        &mut self,
        actor: Actor,
        body: AttemptCommand,
        at: Millis,
    ) -> Result<bool, DriverError> {
        self.send_in(self.run_epoch, actor, body, at)
    }

    /// A command decided under run epoch `run_epoch` (start-up's hold takes the next run's).
    fn send_in(
        &mut self,
        run_epoch: u64,
        actor: Actor,
        body: AttemptCommand,
        at: Millis,
    ) -> Result<bool, DriverError> {
        let id = self.mint();
        let command = Command::new(
            CommandId::from_u128(0xC000_0000 + id),
            at,
            Epoch::new(run_epoch),
            actor,
            body,
        );
        let outcome = block_on(
            self.store
                .save::<A>(SaveRequest::new(&self.instance, command)),
        )
        .map_err(|e: SaveError| DriverError::Harness(e.to_string()))?;
        match outcome {
            Outcome::Accepted { .. } => Ok(true),
            Outcome::Refused { rejection, .. } => {
                self.refused = Some(rejection.code());
                Ok(false)
            }
        }
    }

    /// The saga's `IssueNext`, issued only when its table says so (`next_step` is `Issue`).
    fn issue_next(&mut self) -> Result<bool, DriverError> {
        match A::saga_step(&self.state()?) {
            // when a retry comes is time, which the model does not have (CP-35)
            SagaStep::Issue(..) | SagaStep::IssueAt { .. } => {}
            SagaStep::AwaitAnswer { .. } | SagaStep::Close | SagaStep::Idle => {
                self.refused = Some("saga_idle");
                return Ok(false);
            }
        }
        let id = self.mint();
        self.send(
            SAGA,
            AttemptCommand::IssueNext {
                directive_id: DirectiveId::from_u128(0xD000_0000 + id),
                deadline: Deadline::at(DEADLINE),
            },
        )
    }

    /// The pending directive's id and tag, as the aggregate records them.
    fn pending(&self) -> Result<(DirectiveId, DirectiveTag), DriverError> {
        self.state()?
            .pending
            .map(|p| (p.directive_id, p.tag))
            .ok_or_else(|| {
                DriverError::Harness(
                    "the model answers a directive the attempt does not have pending".to_owned(),
                )
            })
    }

    fn start(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let name = pick_int(step, "name")?;
        let generation = pick_int(step, "generation")?;
        let generation = u32::try_from(generation)
            .ok()
            .and_then(Generation::new)
            .ok_or_else(|| DriverError::BadRead(format!("generation {generation}")))?;
        let slot = u32::try_from(name)
            .map(Slot::new)
            .map_err(|_| DriverError::BadRead(format!("name {name}")))?;
        self.send(
            SAGA,
            AttemptCommand::StartAttempt(StartAttempt {
                attempt_id: AttemptId::from_u128(ATTEMPT),
                host_id: HostId::sample(),
                slot,
                generation,
                pool: PoolName::sample(),
                image_digest: ImageDigest::sample(),
                retry_budget: RETRY_BUDGET,
            }),
        )?;
        Ok(())
    }

    fn reply_succeeded(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let (directive_id, tag) = self.pending()?;
        let fact = match tag {
            DirectiveTag::CloneVm => Fact::VmCloned {
                directive_id,
                instance_id: instance_id(step.after.int("w.instance")?),
            },
            DirectiveTag::StartVm => Fact::VmBooted { directive_id },
            DirectiveTag::VerifyGuest => Fact::GuestVerified {
                directive_id,
                facts: guest_facts(pick_int(step, "claim")?),
            },
            DirectiveTag::LaunchRunner => Fact::RunnerLaunched { directive_id },
            DirectiveTag::ExportDiagnostics => Fact::DiagnosticsExported {
                directive_id,
                bytes: 512,
                sha256: [7; 32],
            },
            DirectiveTag::StopVm => Fact::VmStopped { directive_id },
            DirectiveTag::DeleteVm => Fact::VmDeleted { directive_id },
        };
        self.observation(fact)?;
        Ok(())
    }

    fn retire(&mut self, reason: RetireReason) -> Result<(), DriverError> {
        self.send(POLICY, AttemptCommand::RequestRetirement { reason })?;
        Ok(())
    }

    fn refusal(&mut self, reason: RefusalReason) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        self.observation(Fact::DirectiveRefused {
            directive_id,
            reason,
        })?;
        Ok(())
    }

    /// The clone and the boot of `instance`, and the first verification issued; `false` once the
    /// aggregate refused one of them, which the comparison then shows.
    fn boot_at_once(&mut self, instance: ProviderInstanceId) -> Result<bool, DriverError> {
        if !self.issue_next()? {
            return Ok(false);
        }
        let (directive_id, _) = self.pending()?;
        if !self.observation(Fact::VmCloned {
            directive_id,
            instance_id: instance,
        })? || !self.issue_next()?
        {
            return Ok(false);
        }
        let (directive_id, _) = self.pending()?;
        Ok(self.observation(Fact::VmBooted { directive_id })? && self.issue_next()?)
    }

    /// The guest answers the pending verification.
    fn guest_answers(&mut self) -> Result<bool, DriverError> {
        let (directive_id, _) = self.pending()?;
        self.observation(Fact::GuestVerified {
            directive_id,
            facts: guest_facts(1),
        })
    }

    /// The Host's grant, and the fresh verification issued.
    fn activation_begins(&mut self) -> Result<bool, DriverError> {
        let grant = self.mint();
        Ok(self.send(
            POLICY,
            AttemptCommand::BeginActivation {
                grant_ref: EventId::from_u128(0xE000_0000 + grant),
            },
        )? && self.issue_next()?)
    }

    fn prepare_at_once(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let instance = instance_id(pick_int(step, "instance")?);
        let activated = pick_bool(step, "activated")?;
        if self.boot_at_once(instance)?
            && self.guest_answers()?
            && activated
            && self.activation_begins()?
        {
            self.guest_answers()?;
        }
        Ok(())
    }

    /// Two questions of a verification, both unanswered: the first one's, a fresh one's, or that of
    /// an activation whose handle a restart orphaned.
    fn unanswered_at_once(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let activated = pick_bool(step, "activated")?;
        let orphaned = pick_bool(step, "orphaned")?;
        let mut accepted = self.boot_at_once(instance_id(1))?;
        if accepted && activated {
            accepted = self.guest_answers()? && self.activation_begins()?;
        }
        if accepted && orphaned {
            accepted = self.guest_answers()?;
            self.record_jit_handle()?;
            self.adopt()?;
            accepted = accepted && self.issue_next()?;
        }
        if !accepted {
            return Ok(());
        }
        self.relay_sends()?;
        self.time_runs_out()?;
        self.ask_again()?;
        self.relay_sends()?;
        Ok(())
    }

    /// The relay's record that the pending directive went out (CP-02).
    fn relay_sends(&mut self) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        self.send(
            RELAY,
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline: Deadline::at(DEADLINE),
            },
        )?;
        Ok(())
    }

    /// The saga's timer, past the deadline the relay recorded (CP-02).
    fn time_runs_out(&mut self) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        self.send_at(
            SAGA,
            AttemptCommand::RecordDirectiveTimeout { directive_id },
            DEADLINE,
        )?;
        Ok(())
    }

    /// The watch over unknown outcomes, past the last question's deadline (CP-17).
    fn ask_again(&mut self) -> Result<(), DriverError> {
        let (unanswered, _) = self.pending()?;
        let id = self.mint();
        self.send_at(
            Actor::Automation {
                policy: "unknown_watch",
            },
            AttemptCommand::AskAgain {
                unanswered,
                directive_id: DirectiveId::from_u128(0xD000_0000 + id),
                deadline: Deadline::at(DEADLINE),
            },
            DEADLINE,
        )?;
        Ok(())
    }

    fn record_jit_handle(&mut self) -> Result<(), DriverError> {
        let id = self.mint();
        self.send(
            POLICY,
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5EC0_0000 + id),
                registration_ref: EventId::from_u128(0xE100_0000 + id),
            },
        )?;
        Ok(())
    }

    /// The next run's start adopts the attempt.
    fn adopt(&mut self) -> Result<(), DriverError> {
        self.run_epoch += 1;
        let id = self.mint();
        self.send(
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: EventId::from_u128(0xE200_0000 + id),
            },
        )?;
        Ok(())
    }
}

impl<A: AttemptLike> LifecycleDriver<A> {
    /// An incomplete listing (I25): the data plane's `Unknown{listing_incomplete}` answers a
    /// re-observing directive in flight; the inventory's is never routed to the attempt.
    fn listing_incomplete(&mut self) -> Result<(), DriverError> {
        let Some(pending) = self.state()?.pending else {
            return Ok(());
        };
        let reobserves = match pending.tag {
            DirectiveTag::CloneVm
            | DirectiveTag::StartVm
            | DirectiveTag::StopVm
            | DirectiveTag::DeleteVm => true,
            DirectiveTag::VerifyGuest
            | DirectiveTag::LaunchRunner
            | DirectiveTag::ExportDiagnostics => false,
        };
        let in_flight = matches!(pending.outcome, PendingOutcome::InFlight);
        if reobserves && in_flight {
            self.observation(Fact::OutcomeUnknown {
                directive_id: pending.directive_id,
            })?;
        }
        Ok(())
    }
}

fn pick_int(step: &Step<'_>, name: &str) -> Result<i128, DriverError> {
    step.pick(name)?
        .as_int()
        .ok_or_else(|| DriverError::BadRead(format!("pick {name} is not an integer")))
}

fn pick_bool(step: &Step<'_>, name: &str) -> Result<bool, DriverError> {
    step.pick(name)?
        .as_bool()
        .ok_or_else(|| DriverError::BadRead(format!("pick {name} is not a boolean")))
}

/// The model action an `mbt::actionTaken` names: the scripts of `lifecycle_traces` start with
/// `tinit` and call the parameterised forms (`replySucceededWith`) that the model's relations
/// wrap (`replySucceeded`).
#[must_use]
pub fn canonical_action(taken: &str) -> &str {
    if taken == "tinit" {
        return "init";
    }
    taken.strip_suffix("With").unwrap_or(taken)
}

/// A divergence between the model and the aggregate that a replay found and that is left for
/// a follow-up task to resolve (VER-01 reports them; it changes neither side). A replay that
/// ends in one is reported `KNOWN`, not failed, and the rest of that trace is not compared; a
/// test replays its regression trace and requires exactly this divergence, so fixing either
/// side fails that test until the entry is removed
/// (`tests/lifecycle.rs::should_reproduce_each_known_divergence_when_its_regression_trace_is_replayed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownDivergence {
    /// A short id.
    pub id: &'static str,
    /// The model action (canonical) at the divergent step; `*` for any.
    pub action: &'static str,
    /// The fields it may show; a differing field outside them makes the divergence unknown.
    pub fields: &'static [&'static str],
    /// Fields the divergence must show, with their values `(field, expected, actual)`; `*`
    /// matches any value.
    pub pins: &'static [(&'static str, &'static str, &'static str)],
    /// The regression script of `lifecycle_traces` that reproduces it.
    pub regression: &'static str,
    /// What differs, and which side the follow-up has to decide.
    pub summary: &'static str,
}

/// The divergences left for a follow-up (see [`KnownDivergence`]). VER-01's replays found four;
/// VER-01F resolved them (the model's stop resolution, retirement confirmation, clone
/// re-delivery and vanished flag; the aggregate's confirmation outside activation) and their
/// scripts replay as ordinary regression traces. Empty, the mechanism stays for the next one.
pub const KNOWN_DIVERGENCES: &[KnownDivergence] = &[];

/// The known divergence `divergence` is, if any.
#[must_use]
pub fn known(divergence: &crate::replay::Divergence) -> Option<&'static KnownDivergence> {
    known_in(KNOWN_DIVERGENCES, divergence)
}

/// The entry of `list` that `divergence` is, if any: the classification [`known`] applies to
/// [`KNOWN_DIVERGENCES`], over any list (its tests' own).
#[must_use]
pub fn known_in<'a>(
    list: &'a [KnownDivergence],
    divergence: &crate::replay::Divergence,
) -> Option<&'a KnownDivergence> {
    list.iter().find(|k| {
        let value = |side: &Observation, field: &str| side.0.get(field).cloned();
        (k.action == "*" || k.action == canonical_action(&divergence.action))
            && divergence.fields.iter().all(|f| k.fields.contains(f))
            && k.pins.iter().all(|(field, expected, actual)| {
                let matches =
                    |want: &str, got: Option<String>| want == "*" || got.as_deref() == Some(want);
                divergence.fields.contains(field)
                    && matches(expected, value(&divergence.expected, field))
                    && matches(actual, value(&divergence.actual, field))
            })
    })
}

/// The guest's own claim `claim` as typed facts: read by no ownership field (I30).
fn guest_facts(claim: i128) -> GuestFacts {
    GuestFacts {
        os: GuestOs::Macos,
        uptime: Millis::new(u64::try_from(claim).unwrap_or(0).saturating_mul(1_000)),
    }
}

/// The world's listing of the VM before an inventory: environment, not implementation.
fn listed(view: &ModelView<'_>) -> Result<(ProviderInstanceId, bool), DriverError> {
    Ok((
        instance_id(view.int("w.instance")?),
        view.bool("w.running")?,
    ))
}

impl<A: AttemptLike> crate::replay::Driver for LifecycleDriver<A> {
    const MODEL: &'static str = "lifecycle";
    /// The provider's truth: the instance id a clone got (after a reply), and what a complete
    /// listing shows (before an inventory). Nothing of `a` or `g`.
    const MODEL_READS: &'static [&'static str] = &["w.instance", "w.running"];

    fn expected(state: &State) -> Result<Observation, DriverError> {
        expected(state)
    }

    fn apply(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        self.refused = None;
        let job = |step: &Step<'_>| -> Result<u64, DriverError> {
            u64::try_from(pick_int(step, "job")?)
                .map_err(|_| DriverError::BadRead("job is negative".to_owned()))
        };
        match canonical_action(step.action) {
            "init" => self.start(step)?,
            "issueNext" => {
                self.issue_next()?;
            }
            "replySucceeded" => self.reply_succeeded(step)?,
            "replyRefused" => self.refusal(RefusalReason::EffectFailed)?,
            "replyNotBegun" => self.refusal(RefusalReason::DeadlineExpired)?,
            "replyProofRefused" => self.refusal(RefusalReason::ProofMismatch)?,
            "replyTargetAbsent" => self.refusal(RefusalReason::TargetAbsent)?,
            "replyGuestRejected" => {
                let (directive_id, _) = self.pending()?;
                self.observation(Fact::GuestRejected {
                    directive_id,
                    reason: GuestRejection::ChallengeFailed,
                })?;
            }
            "replyLost" => {
                let (directive_id, _) = self.pending()?;
                self.observation(Fact::OutcomeUnknown { directive_id })?;
            }
            // `OutcomeUnknown{not_begun}`: the data plane could not see the home of the target (CP-35)
            "replyHomeUnseen" => {
                let (directive_id, _) = self.pending()?;
                self.observation(Fact::NotBegun { directive_id })?;
            }
            // the data plane begins the effect: nobody tells the attempt
            "effectBegins" => {}
            "relaySend" => self.relay_sends()?,
            "directiveTimeout" => self.time_runs_out()?,
            // the watch over unknown outcomes, past the last question's deadline (CP-17)
            "askAgain" => self.ask_again()?,
            "giveUp" => {
                let (unanswered, _) = self.pending()?;
                self.send_at(
                    Actor::Automation {
                        policy: "unknown_watch",
                    },
                    AttemptCommand::GiveUpVerification { unanswered },
                    DEADLINE,
                )?;
            }
            "replyLaunchUnknown" => {
                let (directive_id, _) = self.pending()?;
                self.observation(Fact::RunnerLaunchUnknown { directive_id })?;
            }
            "inventoryPresent" => {
                let (instance_id, running) = listed(&step.before()?)?;
                self.observation(Fact::VmPresent {
                    instance_id,
                    running,
                })?;
            }
            "inventoryAbsent" => {
                self.observation(Fact::VmAbsent)?;
            }
            "listingIncomplete" => self.listing_incomplete()?,
            // DP-10: a VM gone between `tart list` and its `tart get` is left out of a listing
            // that stays complete, so the attempt sees the inventory's absence; any other
            // failure of the get makes the listing incomplete
            "vmVanishedBeforeGet" => {
                self.observation(Fact::VmAbsent)?;
            }
            "getFailed" => self.listing_incomplete()?,
            // `stoppedVmListed`: the inbox reads the same fact from a complete listing (CP-17)
            "vmObservedStopped" | "stoppedVmListed" => {
                self.observation(Fact::VmObservedStopped)?;
            }
            "runnerExited" => {
                self.observation(Fact::RunnerExited { code: 0 })?;
            }
            // the provider changes behind the journal's back, the data plane executed the pending
            // directive and its reply has not come, or the job's completion or the runner's removal
            // is recorded on the registration: no stimulus
            "vmReplacedOrRemoved"
            | "effectApplied"
            | "lateCloneLands"
            | "jobCompletes"
            | "runnerDeregistered" => {}
            "beginActivation" => {
                let grant = self.mint();
                self.send(
                    POLICY,
                    AttemptCommand::BeginActivation {
                        grant_ref: EventId::from_u128(0xE000_0000 + grant),
                    },
                )?;
            }
            "recordJitHandle" => self.record_jit_handle()?,
            "bindJob" => {
                let request_id = RunnerRequestId(job(step)?);
                self.send(POLICY, AttemptCommand::BindJob { request_id })?;
            }
            "requestRetirement" => self.retire(RetireReason::Surplus)?,
            // P12's grace (GH-12): what the policy read of the job is the reason
            "retireJobDone" => self.retire(RetireReason::JobDone)?,
            "retireExitedMidJob" => self.retire(RetireReason::GuestDied)?,
            "removalAnswered" => {
                self.observation(Fact::RunnerRemoved)?;
            }
            "confirmRetirement" => {
                self.send(POLICY, AttemptCommand::ConfirmRetirement)?;
            }
            "withdrawRetirement" => {
                self.send(POLICY, AttemptCommand::WithdrawRetirement)?;
            }
            "quarantineCommand" => {
                self.send(
                    POLICY,
                    AttemptCommand::Quarantine {
                        reason: QuarantineReason::ForensicRetention,
                    },
                )?;
            }
            "adopt" => self.adopt()?,
            // start-up recovery's hold of a delete whose runner GitHub shows active, and its
            // release once GitHub reports the runner offline or gone (CP-04C)
            // start-up holds under the next run's epoch, before it adopts (`adopt` moves the
            // driver's run epoch there)
            "holdCleanup" => {
                self.send_in(
                    self.run_epoch + 1,
                    Actor::Startup,
                    AttemptCommand::HoldCleanup,
                    Millis::new(1_700_000_000_000),
                )?;
            }
            "releaseCleanup" => {
                self.send(Actor::Startup, AttemptCommand::ReleaseCleanup)?;
            }
            "resolveQuarantine" => {
                self.send(OPERATOR, AttemptCommand::ResolveQuarantine)?;
            }
            "close" => {
                self.send(POLICY, AttemptCommand::Close)?;
            }
            "abandon" => {
                self.send(Actor::Startup, AttemptCommand::Abandon)?;
            }
            "prepareAtOnce" => self.prepare_at_once(step)?,
            "unansweredAtOnce" => self.unanswered_at_once(step)?,
            other => return Err(DriverError::UnknownAction(other.to_owned())),
        }
        Ok(())
    }

    fn observe(&self) -> Result<Observation, DriverError> {
        Ok(observe_with(&self.state()?, self.refused, A::saga_step))
    }
}

/// Builds a fresh driver for `A` and replays `trace`: the entry point the replay binary and
/// the tests share.
///
/// # Errors
/// See [`crate::replay::replay`].
pub fn replay<A: AttemptLike>(
    entry: &crate::manifest::Entry,
    trace: &crate::itf::Trace,
) -> Result<crate::replay::Replayed, crate::replay::ReplayError> {
    let mut driver =
        LifecycleDriver::<A>::new().map_err(|error| crate::replay::ReplayError::Driver {
            trace: entry.id().to_owned(),
            step: 0,
            action: "init".to_owned(),
            error,
        })?;
    crate::replay::replay(&mut driver, entry, trace)
}
