//! Attempts whose VM is quarantined, or whose effect has an unknown outcome, in a real store:
//! the world of `formal/quarantine.qnt` for the component tests of P16 and P19 and their
//! conformance driver (CP-06). The provider is a set of VM names; the listings go through the
//! real inbox. The policies themselves are never played here.

use std::collections::BTreeSet;

use mayfly_control::delivery::ConsumerError;
use mayfly_control::inbox::Inbox;
use mayfly_control::inventories::Inventories;
use mayfly_control::journal::{Journal as _, RecordedEvent};
use mayfly_control::quarantine::QuarantinePolicy;
use mayfly_control::store::{Clock as _, NoNotifier, decode_event, stream_of};
use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptState, DirectiveKind, DirectiveTag, Fact, GuestFacts, GuestOs,
    Pending, Phase, QuarantineReason,
};
use mayfly_control_domain::capacity::ReportedCapacity;
use mayfly_control_domain::host::{ApplyPoolTerms, Host, HostCommand, HostState, ReserveSlot};
use mayfly_control_domain::operations::quarantine::{
    QuarantineCase, QuarantineCaseEvent, QuarantineCaseState,
};
use mayfly_control_domain::pool::TrustTier;
use mayfly_domain::{
    AttemptId, Deadline, DirectiveId, HostId, Millis, ObservationId, PoolName, ProviderInstanceId,
    Resources, Sample,
};
use mayfly_protocol::{
    Directive, DirectiveRef, InventoryGap, Observation, ObservationKind, VmObservation,
};

use crate::attempts::instance;
use crate::block_on;
use crate::clock::{FakeClock, SeededRng};
use crate::failing::{FailingAttempts, attempt_stream, image};
use crate::fleet::{EPOCH, FleetStore, GIB};
use crate::journal::MemoryJournal;

/// The quarantine policy over the kit's store.
pub type Policy<'s> = QuarantinePolicy<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier>;

/// The operator of the kit's commands.
pub const OPERATOR: Actor = Actor::Operator { uid: 501 };

/// What each VM of the kit's pool needs.
pub const VM: Resources = Resources::new(8 * GIB, 50 * GIB);

/// Attempts on one host of three slots and two macOS guests, each with its lease.
#[derive(Debug)]
pub struct HeldAttempts {
    /// The attempts, their pool and their store.
    pub world: FailingAttempts,
    /// The listings the run knows.
    pub inventories: Inventories,
    /// The VMs the provider has.
    present: BTreeSet<u128>,
    halted: BTreeSet<u128>,
    /// The last ask, while no listing answered it.
    waiting: Option<Directive>,
    observations: u128,
}

impl Default for HeldAttempts {
    fn default() -> Self {
        Self::new()
    }
}

impl HeldAttempts {
    /// A registered host that admits the pool of [`FailingAttempts`], and no attempt.
    #[must_use]
    pub fn new() -> Self {
        let mut world = FailingAttempts::new(3);
        let host = HostId::sample();
        for body in [
            HostCommand::RegisterHost {
                reserves: Resources::new(0, 0),
            },
            HostCommand::RecordCapacityReport {
                report_id: 1,
                capacity: ReportedCapacity {
                    total: Resources::new(64 * GIB, 1_000 * GIB),
                    foreign: Resources::new(0, 0),
                    base: Resources::new(0, 0),
                    vm_slots: 3,
                    foreign_vms: 0,
                    macos_guests: 2,
                    foreign_macos_guests: 0,
                },
            },
            HostCommand::ApplyPoolTerms(ApplyPoolTerms {
                pool: PoolName::sample(),
                revision: 1,
                open: true,
                max_running: 2,
                tier: TrustTier::Trusted,
            }),
        ] {
            world.save::<Host>(host.as_str(), Actor::Startup, body);
        }
        Self {
            world,
            inventories: Inventories::new(host),
            present: BTreeSet::new(),
            halted: BTreeSet::new(),
            waiting: None,
            observations: 0,
        }
    }

    /// The store.
    #[must_use]
    pub const fn store(&self) -> &FleetStore {
        &self.world.store
    }

    /// Moves the clock.
    pub fn pass_time(&self, by: Millis) {
        self.world.clock.advance(by);
    }

    /// The kit's now.
    #[must_use]
    pub fn now(&self) -> Millis {
        self.store().clock().now()
    }

    /// The reservation of a slot for attempt `n`, as the reconciler asks for it.
    #[must_use]
    pub fn reservation(n: u128) -> HostCommand {
        HostCommand::ReserveSlot(ReserveSlot {
            attempt_id: AttemptId::from_u128(n),
            pool: PoolName::sample(),
            os: GuestOs::Macos,
            resources: VM,
            terms_revision: 1,
        })
    }

    /// Attempt `n`: its slot reserved, its VM cloned and running.
    pub fn appear(&mut self, n: u128) {
        let policy = Actor::Automation {
            policy: "reconciler",
        };
        self.world
            .save::<Host>(HostId::sample().as_str(), policy, Self::reservation(n));
        self.world.boot(n, image(1));
        self.present.insert(n);
    }

    /// The next directive of attempt `n` issued and sent, its deadline passed unanswered.
    ///
    /// # Panics
    /// When none was issued.
    pub fn lose_the_answer(&mut self, n: u128) -> DirectiveId {
        let at_once = Deadline::at(self.now());
        self.observations += 1;
        let directive_id = DirectiveId::from_u128(0xD1D0_0000 + self.observations);
        for body in [
            AttemptCommand::IssueNext {
                directive_id,
                deadline: at_once,
            },
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline: at_once,
            },
            AttemptCommand::RecordDirectiveTimeout { directive_id },
        ] {
            self.world.attempt(n, body);
        }
        directive_id
    }

    /// The unanswered read of attempt `n` is asked again, and that one's time runs out too.
    ///
    /// # Panics
    /// When nothing is pending.
    pub fn ask_again_in_vain(&mut self, n: u128) {
        let deadline = Deadline::at(self.now());
        let unanswered = self.pending(n).directive_id;
        self.observations += 1;
        let directive_id = DirectiveId::from_u128(0xD1D0_0000 + self.observations);
        for body in [
            AttemptCommand::AskAgain {
                unanswered,
                directive_id,
                deadline,
            },
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline,
            },
        ] {
            self.world.attempt(n, body);
        }
    }

    /// The guest of attempt `n` answers its pending verification after all.
    ///
    /// # Panics
    /// When nothing is pending.
    pub fn answer_late(&mut self, n: u128) {
        let directive_id = self.pending(n).directive_id;
        self.world.observe(
            n,
            Fact::GuestVerified {
                directive_id,
                facts: GuestFacts {
                    os: GuestOs::Macos,
                    uptime: Millis::new(30_000),
                },
            },
        );
    }

    fn pending(&self, n: u128) -> Pending {
        self.attempt(n)
            .pending
            .unwrap_or_else(|| panic!("attempt {n} has nothing pending"))
    }

    /// Attempt `n` is quarantined.
    pub fn quarantine(&mut self, n: u128, reason: QuarantineReason) {
        self.world.attempt(n, AttemptCommand::Quarantine { reason });
    }

    /// Start-up recovery gives attempt `n` up with the folder of its VM (OPS-01C).
    pub fn abandon(&mut self, n: u128) {
        self.world
            .save::<Attempt>(&instance(n), Actor::Startup, AttemptCommand::Abandon);
    }

    /// Something other than mayfly removes the VM of attempt `n`.
    pub fn vanish(&mut self, n: u128) {
        self.present.remove(&n);
    }

    /// Someone stops the VM of attempt `n`, and no report of it comes: every later listing shows it
    /// stopped.
    pub fn halt(&mut self, n: u128) {
        self.halted.insert(n);
    }

    /// Whether the provider has the VM of attempt `n`.
    #[must_use]
    pub fn has_vm(&self, n: u128) -> bool {
        self.present.contains(&n)
    }

    /// The data plane works off what the saga issues for attempt `n` until nothing is left to
    /// issue, and the provider loses the VM at its delete. Returns the directives.
    pub fn work_off(&mut self, n: u128) -> Vec<DirectiveKind> {
        let mut done = Vec::new();
        while let Ok(Some(kind)) = mayfly_control_domain::attempt::issuable(&self.attempt(n)) {
            self.observations += 1;
            let directive_id = DirectiveId::from_u128(0xD1D0_0000 + self.observations);
            let deadline = Deadline::after(self.now(), Millis::new(600_000));
            self.world.attempt(
                n,
                AttemptCommand::IssueNext {
                    directive_id,
                    deadline,
                },
            );
            let fact = match self.pending(n).tag {
                DirectiveTag::ExportDiagnostics => Fact::DiagnosticsExported {
                    directive_id,
                    bytes: 512,
                    sha256: [7; 32],
                },
                DirectiveTag::StopVm => Fact::VmStopped { directive_id },
                DirectiveTag::DeleteVm => {
                    self.present.remove(&n);
                    Fact::VmDeleted { directive_id }
                }
                other => panic!("no cleanup directive: {other:?}"),
            };
            self.world.observe(n, fact);
            done.push(kind);
        }
        done
    }

    /// The data plane lists the provider: `answers` the directive given, or nobody's. The inbox
    /// records it, then the run takes note of it. An incomplete listing names nothing.
    ///
    /// # Panics
    /// When the inbox does not record it.
    pub fn list(&mut self, answers: Option<&Directive>, complete: bool) -> ObservationId {
        let observation = self.listing(answers, complete);
        block_on(Inbox::new(self.store(), HostId::sample(), EPOCH).record(&observation))
            .unwrap_or_else(|e| panic!("{e}"));
        self.inventories.observed(&observation);
        observation.observation_id
    }

    /// The observation [`HeldAttempts::list`] records.
    #[must_use]
    pub fn listing(&mut self, answers: Option<&Directive>, complete: bool) -> Observation {
        self.observations += 1;
        let vms = self.present.iter().map(|n| {
            let state = self.attempt(*n);
            let name = state.identity.as_ref().map(|i| i.vm_name.to_string());
            VmObservation {
                name: name.unwrap_or_default(),
                instance_id: Some(ProviderInstanceId::sample()),
                running: state.vm_running && !self.halted.contains(n),
                guest: None,
                memory_bytes: None,
                disk_bytes: None,
            }
        });
        Observation {
            observation_id: ObservationId::from_u128(0x0B5E_0000 + self.observations),
            epoch: EPOCH,
            answers: answers.map(|directive| DirectiveRef {
                directive_id: directive.directive_id,
                attempt: None,
            }),
            observed_at_dp: Millis::new(5),
            kind: if complete {
                ObservationKind::Inventory {
                    vms: vms.collect(),
                    image_store: None,
                    left: Vec::new(),
                    open: Vec::new(),
                }
            } else {
                ObservationKind::InventoryIncomplete {
                    reason: InventoryGap::ListFailed,
                }
            },
        }
    }

    /// Asks for a listing now.
    pub fn ask(&mut self) {
        self.waiting = Some(self.inventories.ask(self.now(), EPOCH));
    }

    /// The data plane lists the provider: the answer to the last ask, or nobody's when it was
    /// answered.
    pub fn answer_the_ask(&mut self, complete: bool) -> ObservationId {
        let ask = self.waiting.take();
        self.list(ask.as_ref(), complete)
    }

    /// A listing asked for now, and its answer.
    pub fn ask_and_list(&mut self, complete: bool) -> ObservationId {
        self.ask();
        self.answer_the_ask(complete)
    }

    /// Another run: the listings and the ask of the last one are gone.
    pub fn restart(&mut self) {
        self.inventories.restart();
        self.waiting = None;
    }

    /// Every event of attempt `n` handed to the real quarantine policy, from the first.
    ///
    /// # Errors
    /// The first the policy answers.
    pub fn deliver(&self, n: u128) -> Result<(), ConsumerError> {
        let policy: Policy<'_> = QuarantinePolicy::new(self.store(), EPOCH);
        self.world
            .stream(&attempt_stream(n))
            .iter()
            .try_for_each(|event| self.world.deliver(&policy, event))
    }

    /// Attempt `n`.
    ///
    /// # Panics
    /// When it cannot be read.
    #[must_use]
    pub fn attempt(&self, n: u128) -> AttemptState {
        block_on(self.store().load::<Attempt>(&instance(n))).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Whether attempt `n` is quarantined.
    #[must_use]
    pub fn is_held(&self, n: u128) -> bool {
        matches!(self.attempt(n).phase, Phase::Quarantined { .. })
    }

    /// The host.
    ///
    /// # Panics
    /// When it cannot be read.
    #[must_use]
    pub fn host(&self) -> HostState {
        block_on(self.store().load::<Host>(HostId::sample().as_str()))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// The case of attempt `n`.
    ///
    /// # Panics
    /// When it cannot be read.
    #[must_use]
    pub fn case(&self, n: u128) -> QuarantineCaseState {
        block_on(self.store().load::<QuarantineCase>(&instance(n)))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// The events of the case of attempt `n`.
    ///
    /// # Panics
    /// When they cannot be read.
    #[must_use]
    pub fn case_events(&self, n: u128) -> Vec<QuarantineCaseEvent> {
        let stream = stream_of::<QuarantineCase>(&instance(n)).unwrap_or_else(|e| panic!("{e}"));
        let events: Vec<RecordedEvent> =
            block_on(self.world.journal.read_stream(&stream, None, None))
                .unwrap_or_else(|e| panic!("{e}"));
        events
            .iter()
            .map(|e| decode_event(e).unwrap_or_else(|e| panic!("{e:?}")))
            .collect()
    }
}
