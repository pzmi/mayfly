//! Projections over the in-memory store (component level): the control plane's specs subscribe
//! to every kind they react to, the offline rebuild records the revision it folded, the
//! queries count across streams over stream-local rows, and "rebuild equals live" holds over
//! random pool, host and attempt histories, the last two the views whose rows are deleted
//! (`slots`, `pending_effects`; ES-I11, `doc/event-store.md` §3.6).

use mayfly_control::journal::{
    AggregateName, AppendError, Appended, CommandReceipt, EventLocation, ExpectedRevision,
    InboxKey, Journal, NewEvent, Payload, ProjectionName, RecordedEvent, StorageError, StoredKind,
    StreamHead, StreamId, StreamRevision, SupportedEpochs, UnitOfWork,
};
use mayfly_control::projection::views::{
    AttemptRow, Attempts, Hosts, Images, OpenRegistrations, PendingEffectRow, PendingEffects,
    Placements, Pools, QuarantineCases, RecentFailures, ScaleSets, Slots, settled,
};
use mayfly_control::projection::{
    BuildId, EventMeta, Projection, ProjectionSpec, ProjectionStore, Projections, RowChange, Rows,
    SpecEvent, control, prepare,
};
use mayfly_control::queries;
use mayfly_control::store::Outcome;
use mayfly_control::store::{AggregateStore, NoNotifier, SaveRequest, stream_of};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, AttemptState, Fact, GuestFacts, GuestOs, RefusalReason,
    VanishDiscovery,
};
use mayfly_control_domain::capacity::ReportedCapacity;
use mayfly_control_domain::host::{
    ApplyPoolTerms, Host, HostCommand, ReleaseEvidence, ReserveSlot,
};
use mayfly_control_domain::pool::TrustTier;
use mayfly_control_domain::pool::{Pool, PoolEvent};
use mayfly_control_domain::{
    Actor, Command, ControlAggregates, DeterminismCases, EventKind, Expect, replay,
};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Millis, PoolName,
    ProviderInstanceId, Resources, Sample, SecretHandleId,
};
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::contracts::projections::{
    SuiteOptions, attempt_rebuild_equals_live, check_subscriptions, host_rebuild_equals_live,
    pool_history, rebuild_equals_live,
};
use mayfly_testkit::journal::{MemoryJournal, MemoryProjectionFactory};
use mayfly_testkit::{attempts, block_on};
use proptest::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Every case history of `A`, and each accepted case's history with its decided events.
fn histories<A: DeterminismCases>() -> Vec<Vec<A::Event>> {
    A::determinism_cases()
        .into_iter()
        .flat_map(|case| {
            let mut decided = case.history.clone();
            if case.expect == Expect::Accepted
                && let Ok(events) = A::decide(&replay::<A>(case.history.iter()), case.command)
            {
                decided.extend(events);
            }
            [case.history, decided]
        })
        .collect()
}

fn subscriptions<S: ProjectionSpec>() -> Result<(), (usize, usize)>
where
    S::Source: DeterminismCases,
{
    let all: Vec<Vec<SpecEvent<S>>> = histories::<S::Source>();
    check_subscriptions::<S>(&all)
}

#[test]
fn should_subscribe_to_every_kind_a_projection_reacts_to_when_case_histories_are_folded() {
    // given
    let checks = [
        ("attempts", subscriptions::<Attempts>()),
        ("pending_effects", subscriptions::<PendingEffects>()),
        ("slots", subscriptions::<Slots>()),
        ("pools", subscriptions::<Pools>()),
        ("recent_failures", subscriptions::<RecentFailures>()),
        ("hosts", subscriptions::<Hosts>()),
        ("scale_sets", subscriptions::<ScaleSets>()),
        ("images", subscriptions::<Images>()),
        ("placements", subscriptions::<Placements>()),
        ("open_registrations", subscriptions::<OpenRegistrations>()),
        ("quarantine_cases", subscriptions::<QuarantineCases>()),
    ];

    // when
    let missed: Vec<_> = checks.iter().filter(|(_, r)| r.is_err()).collect();

    // then
    assert!(missed.is_empty(), "{missed:?}");
}

#[test]
fn should_keep_a_registration_row_only_when_it_is_not_settled() {
    // given: every case history of the registration aggregate, decided events included
    use mayfly_control::journal::StreamRevision;
    use mayfly_control::projection::EventMeta;
    use mayfly_control_domain::Aggregate as _;
    use mayfly_control_domain::registration::RunnerRegistration;
    let histories = histories::<RunnerRegistration>();

    // when: each is folded through the projection as the store folds it
    let mut ends = Vec::new();
    for history in &histories {
        let mut state = RunnerRegistration::initial();
        let mut rows = std::collections::BTreeMap::new();
        for (n, event) in history.iter().enumerate() {
            state = RunnerRegistration::evolve(state, event);
            let at = EventMeta {
                revision: StreamRevision::new(u64::try_from(n).unwrap_or(0)),
                recorded_at: Millis::new(0),
            };
            for change in OpenRegistrations::apply(&rows, event, &state, at) {
                match change.row {
                    Some(row) => rows.insert(change.suffix, row),
                    None => rows.remove(&change.suffix),
                };
            }
        }
        ends.push((settled(state.phase), state.attempt_id, rows));
    }

    // then: a row, naming its attempt, exactly while the registration is not settled
    for (is_settled, attempt, rows) in &ends {
        match (is_settled, attempt) {
            (false, Some(attempt)) => {
                assert_eq!(rows.len(), 1, "{rows:?}");
                assert!(rows.values().all(|row| row.attempt_id == *attempt));
            }
            _ => assert!(rows.is_empty(), "{rows:?}"),
        }
    }
    assert!(
        ends.iter().any(|(s, _, _)| *s),
        "a settled history is covered"
    );
    assert!(
        ends.iter().any(|(s, a, _)| !*s && a.is_some()),
        "an open history is covered"
    );
}

#[test]
fn should_say_how_a_removal_stands_when_github_was_asked_and_answered_busy() {
    // given: every case history of the registration aggregate, folded as the store folds it
    use mayfly_control::journal::StreamRevision;
    use mayfly_control::projection::EventMeta;
    use mayfly_control::projection::views::Removal;
    use mayfly_control_domain::Aggregate as _;
    use mayfly_control_domain::registration::{RegistrationEvent, RunnerRegistration};
    let mut seen = std::collections::BTreeSet::new();
    for history in histories::<RunnerRegistration>() {
        let mut state = RunnerRegistration::initial();
        let mut rows = std::collections::BTreeMap::new();
        let mut expected = None;
        for (n, event) in history.iter().enumerate() {
            state = RunnerRegistration::evolve(state, event);
            let at = EventMeta {
                revision: StreamRevision::new(u64::try_from(n).unwrap_or(0)),
                recorded_at: Millis::new(0),
            };

            // when
            for change in OpenRegistrations::apply(&rows, event, &state, at) {
                match change.row {
                    Some(row) => rows.insert(change.suffix, row),
                    None => rows.remove(&change.suffix),
                };
            }

            // then: not asked, asked, busy, or asked again after busy
            if matches!(event, RegistrationEvent::DeregistrationRequested(_)) {
                let was_busy = history[..n]
                    .iter()
                    .any(|e| matches!(e, RegistrationEvent::DeregistrationRefusedBusy(_)));
                expected = Some(if was_busy {
                    Removal::AskedAfterBusy
                } else {
                    Removal::Asked
                });
            } else if matches!(event, RegistrationEvent::DeregistrationRefusedBusy(_)) {
                expected = Some(Removal::Busy);
            }
            for row in rows.values() {
                assert_eq!(row.removal, expected, "{history:?}");
                seen.insert(format!("{:?}", row.removal));
            }
        }
    }
    assert_eq!(seen.len(), 4, "{seen:?}");
}

/// A journal that commits a copy of the last event to the stream it is asked to read, right before
/// the read: a head paged by the rebuild is stale by the time the stream is read.
#[derive(Debug, Clone)]
struct MovingJournal(MemoryJournal, Arc<AtomicU64>);

impl Journal for MovingJournal {
    async fn append(&self, unit: UnitOfWork) -> Result<Appended, AppendError> {
        self.0.append(unit).await
    }

    async fn head(&self, stream: &StreamId) -> Result<Option<StreamHead>, StorageError> {
        self.0.head(stream).await
    }

    async fn read_stream(
        &self,
        stream: &StreamId,
        after: Option<StreamRevision>,
        through: Option<StreamRevision>,
    ) -> Result<Vec<RecordedEvent>, StorageError> {
        let history = self.0.read_stream(stream, None, None).await?;
        let head = history.last().map(|e| e.revision);
        let Some(last) = history.last() else {
            return Ok(history);
        };
        let event = NewEvent {
            event_id: EventId::from_u128(u128::from(9_000 + self.1.fetch_add(1, Ordering::SeqCst))),
            kind: last.kind.clone(),
            required_epoch: 1,
            payload: last.payload.clone(),
        };
        let pool = AggregateName::new("pool").unwrap_or_else(|e| panic!("{e}"));
        let unit = UnitOfWork::new(Millis::new(5), SupportedEpochs::new().with(pool.clone(), 1))
            .with_append(
                stream.clone(),
                pool,
                ExpectedRevision::of(head),
                vec![event],
            );
        self.0.append(unit).await.unwrap_or_else(|e| panic!("{e}"));
        self.0.read_stream(stream, after, through).await
    }

    async fn lookup_event(&self, event_id: EventId) -> Result<Option<EventLocation>, StorageError> {
        self.0.lookup_event(event_id).await
    }

    async fn receipt(&self, command_id: CommandId) -> Result<Option<CommandReceipt>, StorageError> {
        self.0.receipt(command_id).await
    }

    async fn inbox_contains(&self, key: &InboxKey) -> Result<bool, StorageError> {
        self.0.inbox_contains(key).await
    }

    async fn streams(
        &self,
        after: Option<&StreamId>,
        limit: u32,
    ) -> Result<Vec<StreamHead>, StorageError> {
        self.0.streams(after, limit).await
    }

    async fn stored_kinds(&self) -> Result<Vec<StoredKind>, StorageError> {
        self.0.stored_kinds().await
    }

    async fn projection(
        &self,
        projection: &ProjectionName,
        key: &str,
    ) -> Result<Option<Payload>, StorageError> {
        self.0.projection(projection, key).await
    }
}

fn store(
    memory: &MemoryJournal,
) -> AggregateStore<MemoryJournal, FakeClock, SeededRng, NoNotifier> {
    AggregateStore::new::<ControlAggregates>(
        memory.clone(),
        FakeClock::at(Millis::new(1_700_000_000_000)),
        SeededRng::new(3),
        NoNotifier,
    )
    .unwrap_or_else(|e| panic!("{e}"))
    .with_projections(control().unwrap_or_else(|e| panic!("{e}")))
}

fn build() -> BuildId {
    BuildId::new("test").unwrap_or_else(|e| panic!("{e}"))
}

fn run_pool_history(memory: &MemoryJournal, seed: u64, len: usize) {
    let store = store(memory);
    for (n, step) in pool_history(seed, len).into_iter().enumerate() {
        let command = Command::new(
            CommandId::from_u128(100 + u128::try_from(n).unwrap_or(0)),
            Millis::new(1),
            Epoch::new(1),
            step.actor,
            step.body,
        );
        block_on(store.execute::<Pool>(SaveRequest::new(step.pool, command)))
            .unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn should_record_the_revision_folded_when_a_stream_moves_after_its_head_was_paged() {
    // given
    let memory = MemoryJournal::new();
    block_on(prepare(
        &memory,
        &memory,
        &control().unwrap_or_else(|e| panic!("{e}")),
        &build(),
    ))
    .unwrap_or_else(|e| panic!("{e}"));
    run_pool_history(&memory, 1, 0);
    let a = stream_of::<Pool>("a").unwrap_or_else(|e| panic!("{e}"));
    let paged = block_on(memory.head(&a)).unwrap_or_else(|e| panic!("{e}"));
    let spec = ProjectionName::new(Pools::NAME).unwrap_or_else(|e| panic!("{e}"));

    // when
    let rebuilt = block_on(prepare(
        &MovingJournal(memory.clone(), Arc::default()),
        &memory,
        &control().unwrap_or_else(|e| panic!("{e}")),
        &BuildId::new("next").unwrap_or_else(|e| panic!("{e}")),
    ));

    // then
    assert!(rebuilt.is_ok(), "{rebuilt:?}");
    let head = block_on(memory.head(&a)).unwrap_or_else(|e| panic!("{e}"));
    let rows = block_on(memory.stream_rows(&spec, &a)).unwrap_or_else(|e| panic!("{e}"));
    assert_ne!(head, paged);
    assert!(rows.applied.is_some());
    assert!(rows.applied >= paged.map(|h| h.revision));
    let events = block_on(memory.read_stream(&a, None, None)).unwrap_or_else(|e| panic!("{e}"));
    assert!(events.iter().any(|e| Some(e.revision) == rows.applied));
}

#[test]
fn should_count_failures_per_pool_when_queried_across_streams() {
    // given
    let memory = MemoryJournal::new();
    run_pool_history(&memory, 5, 60);

    // when
    let counted = block_on(queries::failures_by_pool(&memory));

    // then
    let counted = counted.unwrap_or_else(|e| panic!("{e}"));
    let state = |pool: &str| {
        let events = block_on(memory.read_stream(
            &stream_of::<Pool>(pool).unwrap_or_else(|e| panic!("{e}")),
            None,
            None,
        ))
        .unwrap_or_else(|e| panic!("{e}"));
        let decoded: Vec<PoolEvent> = events
            .iter()
            .map(|e| {
                mayfly_control::store::decode_event::<PoolEvent>(e)
                    .unwrap_or_else(|e| panic!("{e:?}"))
            })
            .collect();
        replay::<Pool>(decoded.iter())
    };
    for pool in ["a", "b", "c"] {
        let want: usize = state(pool)
            .breakers
            .values()
            .map(|b| b.failures.len())
            .sum();
        let got = counted.get(&format!("pool-{pool}")).map_or(0, Vec::len);
        assert_eq!(got, want, "pool {pool}");
    }
}

const GIB: u64 = 1 << 30;

fn reserve(attempt: u128) -> HostCommand {
    HostCommand::ReserveSlot(ReserveSlot {
        attempt_id: AttemptId::from_u128(attempt),
        pool: PoolName::new("pool0").unwrap_or_else(|e| panic!("{e}")),
        os: GuestOs::Linux,
        resources: Resources::new(2 * GIB, 20 * GIB),
        terms_revision: 1,
    })
}

/// A registered host with a capacity report and open terms for `pool0`.
fn host_setup() -> Vec<HostCommand> {
    vec![
        HostCommand::RegisterHost {
            reserves: Resources::new(4 * GIB, 20 * GIB),
        },
        HostCommand::RecordCapacityReport {
            report_id: 1,
            capacity: ReportedCapacity {
                total: Resources::new(32 * GIB, 200 * GIB),
                foreign: Resources::new(0, 0),
                base: Resources::new(0, 40 * GIB),
                vm_slots: 4,
                foreign_vms: 0,
                macos_guests: 2,
                foreign_macos_guests: 0,
            },
        },
        HostCommand::ApplyPoolTerms(ApplyPoolTerms {
            pool: PoolName::new("pool0").unwrap_or_else(|e| panic!("{e}")),
            revision: 1,
            open: true,
            max_running: 4,
            tier: TrustTier::Trusted,
        }),
    ]
}

#[test]
fn should_list_leases_per_host_when_queried_across_streams() {
    // given
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let setup = host_setup();
    for (host, n) in [("h1", 0_u128), ("h2", 10)] {
        for (k, body) in setup.iter().cloned().enumerate() {
            let command = Command::new(
                CommandId::from_u128(n * 100 + u128::try_from(k).unwrap_or(0)),
                Millis::new(1),
                Epoch::new(1),
                Actor::Startup,
                body,
            );
            block_on(store.execute::<Host>(SaveRequest::new(host, command)))
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }
    for (host, attempt, id) in [("h1", 1, 50), ("h1", 2, 51), ("h2", 3, 1_050)] {
        let command = Command::new(
            CommandId::from_u128(id),
            Millis::new(1),
            Epoch::new(1),
            Actor::Automation { policy: "test" },
            reserve(attempt),
        );
        block_on(store.execute::<Host>(SaveRequest::new(host, command)))
            .unwrap_or_else(|e| panic!("{e}"));
    }

    // when
    let leases = block_on(queries::leases_by_host(&memory)).unwrap_or_else(|e| panic!("{e}"));

    // then
    let counts: Vec<(String, usize)> = leases.iter().map(|(h, l)| (h.clone(), l.len())).collect();
    assert_eq!(
        counts,
        [("host-h1".to_owned(), 2), ("host-h2".to_owned(), 1)]
    );
}

#[test]
fn should_list_pending_effects_and_count_the_unknown_when_queried() {
    // given
    let memory = MemoryJournal::new();
    let store = store(&memory);
    for n in 1..=3_u128 {
        block_on(attempts::save(
            &store,
            n,
            n * 10,
            Epoch::new(1),
            attempts::start(n),
        ));
        block_on(attempts::save(
            &store,
            n,
            n * 10 + 1,
            Epoch::new(1),
            AttemptCommand::IssueNext {
                directive_id: DirectiveId::from_u128(n),
                deadline: Deadline::at(Millis::new(1)),
            },
        ));
    }
    block_on(attempts::save(
        &store,
        2,
        98,
        Epoch::new(1),
        AttemptCommand::RecordDirectiveSent {
            directive_id: DirectiveId::from_u128(2),
            deadline: Deadline::at(Millis::new(1)),
        },
    ));
    let timed_out = block_on(attempts::save(
        &store,
        2,
        99,
        Epoch::new(1),
        AttemptCommand::RecordDirectiveTimeout {
            directive_id: DirectiveId::from_u128(2),
        },
    ));
    assert!(
        matches!(timed_out, Outcome::Accepted { .. }),
        "{timed_out:?}"
    );

    // when
    let pending = block_on(queries::pending_effects(&memory)).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!((pending.0.len(), pending.1), (3, 1));
}

/// DEC-07: a VM the attempt recorded, found absent by the inventory, shows as a desync on the
/// `attempts` row (`lost`, `desync: inventory`), and the start that was pending is gone from
/// `pending_effects`; the other attempt's row carries none.
#[test]
fn should_show_the_desync_and_clear_the_pending_effect_when_a_recorded_vm_vanishes() {
    // given: two cloned attempts, each with its start pending
    let memory = MemoryJournal::new();
    let store = store(&memory);
    for n in 1..=2_u128 {
        let save = |id, body| block_on(attempts::save(&store, n, n * 10 + id, Epoch::new(1), body));
        save(0, attempts::start(n));
        save(
            1,
            AttemptCommand::IssueNext {
                directive_id: DirectiveId::from_u128(n * 10 + 1),
                deadline: Deadline::at(Millis::new(1)),
            },
        );
        save(
            2,
            attempts::observe(
                n * 10 + 2,
                Epoch::new(1),
                Fact::VmCloned {
                    directive_id: DirectiveId::from_u128(n * 10 + 1),
                    instance_id: ProviderInstanceId::sample(),
                },
            ),
        );
        save(
            3,
            AttemptCommand::IssueNext {
                directive_id: DirectiveId::from_u128(n * 10 + 3),
                deadline: Deadline::at(Millis::new(1)),
            },
        );
    }

    // when: the inventory does not list attempt 1's VM
    let vanished = block_on(attempts::save(
        &store,
        1,
        99,
        Epoch::new(1),
        attempts::observe(99, Epoch::new(1), Fact::VmAbsent),
    ));

    // then
    assert!(matches!(vanished, Outcome::Accepted { .. }), "{vanished:?}");
    let rows =
        block_on(queries::all_rows::<Attempts, _>(&memory)).unwrap_or_else(|e| panic!("{e}"));
    let shown: Vec<_> = rows
        .iter()
        .map(|(_, row)| (row.attempt_id, row.phase.as_str(), row.desync))
        .collect();
    assert_eq!(
        shown,
        [
            (
                AttemptId::from_u128(1),
                "lost",
                Some(VanishDiscovery::Inventory)
            ),
            (AttemptId::from_u128(2), "booting", None),
        ]
    );
    let pending = block_on(queries::pending_effects(&memory)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(pending.0.len(), 1);
}

/// CP-03: a refused directive shows its reason on the `attempts` row until the next directive
/// is issued (the reconciler reads `insufficient_resources` as the data plane's definite no),
/// and a VM found gone keeps its evidence on the row after the stream closes.
#[test]
fn should_show_the_refusal_until_the_next_directive_when_a_clone_is_refused() {
    // given: an attempt whose clone is pending
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let save = |id: u128, body| block_on(attempts::save(&store, 1, 10 + id, Epoch::new(1), body));
    save(0, attempts::start(1));
    save(
        1,
        AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(11),
            deadline: Deadline::at(Millis::new(1)),
        },
    );
    let row = || {
        block_on(queries::all_rows::<Attempts, _>(&memory))
            .unwrap_or_else(|e| panic!("{e}"))
            .into_iter()
            .map(|(_, row)| row)
            .next()
            .unwrap_or_else(|| panic!("no attempts row"))
    };

    // when: the data plane refuses it, then the saga issues the retry
    save(
        2,
        attempts::observe(
            12,
            Epoch::new(1),
            Fact::DirectiveRefused {
                directive_id: DirectiveId::from_u128(11),
                reason: RefusalReason::InsufficientResources,
            },
        ),
    );
    let refused = row();
    save(
        3,
        AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(13),
            deadline: Deadline::at(Millis::new(1)),
        },
    );
    let retried = row();

    // then
    assert_eq!(refused.phase, "backoff");
    assert_eq!(refused.refused, Some(RefusalReason::InsufficientResources));
    assert_eq!(retried.phase, "cloning");
    assert_eq!(retried.refused, None);
    assert_eq!(retried.vm_gone, None);
}

#[test]
fn should_keep_the_capacity_refusal_when_the_attempt_retries() {
    // given: the two reasons that hold a host
    let reasons = [
        RefusalReason::InsufficientResources,
        RefusalReason::DeadlineExpired,
    ];

    // when: a clone is refused for each, and the saga issues the retry
    let rows = reasons.map(rows_of_a_refused_clone);

    // then: the refusal's revision stays on the row after the retry clears `refused`
    for [before, refused, retried] in rows {
        assert_eq!(before.capacity_refused_at, None);
        assert!(refused.capacity_refused_at.is_some());
        assert!(refused.capacity_refused_at <= Some(refused.revision));
        assert_eq!(retried.refused, None);
        assert_eq!(retried.capacity_refused_at, refused.capacity_refused_at);
    }
}

#[test]
fn should_tell_a_launch_from_a_start_or_cleanup_when_each_is_refused() {
    // given: a clone refused once, the VM Prepared, its activation begun and the config issued
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let epoch = Epoch::new(1);
    let mut id = 0;
    let mut save = |body| {
        id += 1;
        let saved = block_on(attempts::save(&store, 1, id, epoch, body));
        assert!(matches!(saved, Outcome::Accepted { .. }), "{saved:?}");
        let rows = block_on(queries::all_rows::<Attempts, _>(&memory));
        let rows = rows.unwrap_or_else(|e| panic!("{e}"));
        rows.into_iter()
            .map(|(_, row)| (row.capacity_refused_at, row.launch_refused_at, row.revision))
            .next()
            .unwrap_or_else(|| panic!("no attempts row"))
    };
    let directive = DirectiveId::from_u128;
    let issue = |n| AttemptCommand::IssueNext {
        directive_id: directive(n),
        deadline: Deadline::at(Millis::new(1)),
    };
    let expired = |n| {
        let fact = Fact::DirectiveRefused {
            directive_id: directive(n),
            reason: RefusalReason::DeadlineExpired,
        };
        attempts::observe(n, epoch, fact)
    };
    let verified = |n| {
        let fact = Fact::GuestVerified {
            directive_id: directive(n),
            facts: GuestFacts {
                os: GuestOs::Macos,
                uptime: Millis::new(1_000),
            },
        };
        attempts::observe(n, epoch, fact)
    };
    let _ = save(attempts::start(1));
    let _ = save(issue(11));
    let start = save(expired(11));
    let cloned = Fact::VmCloned {
        directive_id: directive(12),
        instance_id: ProviderInstanceId::sample(),
    };
    let booted = Fact::VmBooted {
        directive_id: directive(13),
    };
    for body in [
        issue(12),
        attempts::observe(12, epoch, cloned),
        issue(13),
        attempts::observe(13, epoch, booted),
        issue(14),
        verified(14),
        AttemptCommand::BeginActivation {
            grant_ref: EventId::from_u128(1),
        },
        issue(15),
        verified(15),
        AttemptCommand::RecordJitHandle {
            handle_id: SecretHandleId::from_u128(1),
            registration_ref: EventId::from_u128(2),
        },
        issue(16),
    ] {
        let _ = save(body);
    }

    // when: the launch expires, then the first directive of the cleanup
    let launch = save(expired(16));
    let _ = save(issue(17));
    let cleanup = save(expired(17));

    // then
    assert!(start.0.is_some());
    assert_eq!(start.1, None);
    assert!(launch.0 > start.0);
    assert_eq!(launch.1, launch.0);
    assert!(cleanup.0 > launch.0);
    assert_eq!(cleanup.1, launch.1);
}

#[test]
fn should_show_the_questions_and_the_giving_up_when_a_guest_never_answers() {
    // given: a VM booted, and its verification sent
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let epoch = Epoch::new(1);
    let mut id = 0;
    let mut save = |body| {
        id += 1;
        let saved = block_on(attempts::save(&store, 1, id, epoch, body));
        assert!(matches!(saved, Outcome::Accepted { .. }), "{saved:?}");
        let rows = block_on(queries::all_rows::<Attempts, _>(&memory));
        let row = rows
            .unwrap_or_else(|e| panic!("{e}"))
            .into_iter()
            .map(|(_, row)| (row.unanswered, row.given_up))
            .next();
        let effects = block_on(queries::all_rows::<PendingEffects, _>(&memory));
        let asked: Vec<_> = effects
            .unwrap_or_else(|e| panic!("{e}"))
            .into_iter()
            .map(|(_, effect)| effect.questions)
            .collect();
        (row.unwrap_or_else(|| panic!("no attempts row")), asked)
    };
    let directive_id = DirectiveId::from_u128;
    let deadline = Deadline::at(Millis::new(1));
    let issue = |n| AttemptCommand::IssueNext {
        directive_id: directive_id(n),
        deadline,
    };
    let sent = |n| AttemptCommand::RecordDirectiveSent {
        directive_id: directive_id(n),
        deadline,
    };
    let cloned = Fact::VmCloned {
        directive_id: directive_id(11),
        instance_id: ProviderInstanceId::sample(),
    };
    let booted = Fact::VmBooted {
        directive_id: directive_id(12),
    };
    for body in [
        attempts::start(1),
        issue(11),
        attempts::observe(11, epoch, cloned),
        issue(12),
        attempts::observe(12, epoch, booted),
        issue(13),
    ] {
        let _ = save(body);
    }
    let in_flight = save(sent(13));

    // when: it runs out, the next two are asked in vain, and the VM is given up
    let mut asked = vec![save(AttemptCommand::RecordDirectiveTimeout {
        directive_id: directive_id(13),
    })];
    for n in 14..=15 {
        let _ = save(AttemptCommand::AskAgain {
            unanswered: directive_id(n - 1),
            directive_id: directive_id(n),
            deadline,
        });
        asked.push(save(sent(n)));
    }
    let given_up = save(AttemptCommand::GiveUpVerification {
        unanswered: directive_id(15),
    });

    // then: the count grows, and the giving up stays on the row while the cleanup waits its turn
    assert_eq!(in_flight.0, (None, None));
    assert_eq!(asked, [1, 2, 3].map(|n| ((Some(n), None), vec![n])));
    assert_eq!(given_up, ((None, Some(3)), vec![]));
    assert_eq!(save(issue(16)).0, (None, Some(3)));
}

/// `pending_effects` as version 3 wrote it: a question a restart sent again was not counted.
#[derive(Debug, Clone, Copy, Default)]
struct BeforeVersion4;

impl ProjectionSpec for BeforeVersion4 {
    const NAME: &'static str = PendingEffects::NAME;
    const VERSION: u32 = 3;
    const SUBSCRIBES: &'static [EventKind] = PendingEffects::SUBSCRIBES;
    type Source = Attempt;
    type Row = PendingEffectRow;

    fn apply(
        rows: &Rows<PendingEffectRow>,
        event: &AttemptEvent,
        after: &AttemptState,
        at: EventMeta,
    ) -> Vec<RowChange<PendingEffectRow>> {
        PendingEffects::apply(rows, event, after, at)
            .into_iter()
            .map(|mut change| {
                if let Some(row) = &mut change.row {
                    row.questions = row.questions.saturating_sub(1);
                    row.folder_unseen = false;
                }
                change
            })
            .collect()
    }
}

#[test]
fn should_count_the_question_sent_again_when_the_rows_are_an_older_versions() {
    // given: a journal whose rows version 3 wrote, with a check that began nothing before it was recorded
    // sent, and that the next run sent again
    let memory = MemoryJournal::new();
    let old = Projection::of::<BeforeVersion4>()
        .and_then(|p| Projections::new(vec![p]))
        .unwrap_or_else(|e| panic!("{e}"));
    block_on(prepare(&memory, &memory, &old, &build())).unwrap_or_else(|e| panic!("{e}"));
    let store = store(&memory).with_projections(old);
    let id = DirectiveId::from_u128;
    let deadline = Deadline::at(Millis::new(1));
    let issue = |n| AttemptCommand::IssueNext {
        directive_id: id(n),
        deadline,
    };
    let run = Epoch::new(1);
    let fact = |n, fact| (1, attempts::observe(n, run, fact));
    let cloned = Fact::VmCloned {
        directive_id: id(11),
        instance_id: ProviderInstanceId::sample(),
    };
    let history = [
        (1, attempts::start(1)),
        (1, issue(11)),
        fact(11, cloned),
        (1, issue(12)),
        fact(
            12,
            Fact::VmBooted {
                directive_id: id(12),
            },
        ),
        (1, issue(13)),
        fact(
            13,
            Fact::NotBegun {
                directive_id: id(13),
            },
        ),
        (
            2,
            AttemptCommand::Adopt {
                inventory_ref: EventId::from_u128(3),
            },
        ),
        (
            2,
            AttemptCommand::RecordDirectiveSent {
                directive_id: id(13),
                deadline,
            },
        ),
    ];
    for (n, (epoch, body)) in (1..).zip(history) {
        let actor = if matches!(body, AttemptCommand::Adopt { .. }) {
            Actor::Startup
        } else {
            Actor::Automation {
                policy: "attempt_saga",
            }
        };
        let command = Command::new(
            CommandId::from_u128(n),
            Millis::new(1),
            Epoch::new(epoch),
            actor,
            body,
        );
        let attempt = attempts::instance(1);
        let saved = block_on(store.execute::<Attempt>(SaveRequest::new(&attempt, command)));
        assert!(matches!(saved, Ok(Outcome::Accepted { .. })), "{saved:?}");
    }
    let asked = || {
        let (rows, _) =
            block_on(queries::pending_effects(&memory)).unwrap_or_else(|e| panic!("{e}"));
        rows.iter().map(|row| row.questions).collect::<Vec<_>>()
    };
    let before = asked();

    // when: the same build starts with today's rows
    let new = control().unwrap_or_else(|e| panic!("{e}"));
    block_on(prepare(&memory, &memory, &new, &build())).unwrap_or_else(|e| panic!("{e}"));

    // then: the watch, which asks by this number, is not one behind the attempt
    assert_eq!((before, asked()), (vec![0], vec![1]));
}

/// An attempt's row with its clone pending, once the data plane refused that for `reason`, and once
/// the retry is issued.
fn rows_of_a_refused_clone(reason: RefusalReason) -> [AttemptRow; 3] {
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let save = |id: u128, body| block_on(attempts::save(&store, 1, 10 + id, Epoch::new(1), body));
    save(0, attempts::start(1));
    save(
        1,
        AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(11),
            deadline: Deadline::at(Millis::new(1)),
        },
    );
    let row = || {
        block_on(queries::all_rows::<Attempts, _>(&memory))
            .unwrap_or_else(|e| panic!("{e}"))
            .into_iter()
            .map(|(_, row)| row)
            .next()
            .unwrap_or_else(|| panic!("no attempts row"))
    };
    let before = row();

    save(
        2,
        attempts::observe(
            12,
            Epoch::new(1),
            Fact::DirectiveRefused {
                directive_id: DirectiveId::from_u128(11),
                reason,
            },
        ),
    );
    let refused = row();
    save(
        3,
        AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(13),
            deadline: Deadline::at(Millis::new(1)),
        },
    );
    let retried = row();
    [before, refused, retried]
}

#[test]
fn should_keep_the_evidence_on_the_row_when_a_lost_attempt_closes() {
    // given: an attempt whose clone is pending
    let memory = MemoryJournal::new();
    let store = store(&memory);
    let save = |id: u128, body| block_on(attempts::save(&store, 1, 10 + id, Epoch::new(1), body));
    save(0, attempts::start(1));
    save(
        1,
        AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(11),
            deadline: Deadline::at(Millis::new(1)),
        },
    );
    save(
        2,
        attempts::observe(
            12,
            Epoch::new(1),
            Fact::VmCloned {
                directive_id: DirectiveId::from_u128(11),
                instance_id: ProviderInstanceId::sample(),
            },
        ),
    );

    // when: the inventory does not list it, and the stream closes
    save(3, attempts::observe(13, Epoch::new(1), Fact::VmAbsent));
    let closed = save(4, AttemptCommand::Close);

    // then
    assert!(matches!(closed, Outcome::Accepted { .. }), "{closed:?}");
    let rows =
        block_on(queries::all_rows::<Attempts, _>(&memory)).unwrap_or_else(|e| panic!("{e}"));
    let shown: Vec<_> = rows
        .iter()
        .map(|(_, row)| (row.phase.as_str(), row.vm_gone))
        .collect();
    assert_eq!(shown, [("closed", Some(ReleaseEvidence::AttemptLost))]);
}

/// The attempts view never prunes a closed attempt's row: `mayfly_vms_vanished_total` counts
/// the rows' `desync` (fnd §5.5, ADR 0092), so a closed attempt whose VM vanished still counts
/// after its stream closes and other streams move on.
#[test]
fn should_keep_a_closed_attempt_row_and_its_desync_when_the_stream_closes() {
    // given: two cloned attempts
    let memory = MemoryJournal::new();
    let store = store(&memory);
    for n in 1..=2_u128 {
        let save = |id, body| block_on(attempts::save(&store, n, n * 10 + id, Epoch::new(1), body));
        save(0, attempts::start(n));
        save(
            1,
            AttemptCommand::IssueNext {
                directive_id: DirectiveId::from_u128(n * 10 + 1),
                deadline: Deadline::at(Millis::new(1)),
            },
        );
        save(
            2,
            attempts::observe(
                n * 10 + 2,
                Epoch::new(1),
                Fact::VmCloned {
                    directive_id: DirectiveId::from_u128(n * 10 + 1),
                    instance_id: ProviderInstanceId::sample(),
                },
            ),
        );
    }

    // when: attempt 1's VM vanishes and both streams close, then more events go elsewhere
    let save =
        |n: u128, id, body| block_on(attempts::save(&store, n, n * 10 + id, Epoch::new(1), body));
    save(1, 3, attempts::observe(13, Epoch::new(1), Fact::VmAbsent));
    let first = save(1, 4, AttemptCommand::Close);
    save(2, 3, attempts::observe(23, Epoch::new(1), Fact::VmAbsent));
    let second = save(2, 4, AttemptCommand::Close);
    save(3, 0, attempts::start(3));

    // then: every closed row is still there, with its desync
    assert!(matches!(first, Outcome::Accepted { .. }), "{first:?}");
    assert!(matches!(second, Outcome::Accepted { .. }), "{second:?}");
    let rows =
        block_on(queries::all_rows::<Attempts, _>(&memory)).unwrap_or_else(|e| panic!("{e}"));
    let shown: Vec<_> = rows
        .iter()
        .map(|(_, row)| (row.attempt_id, row.phase.as_str(), row.desync))
        .collect();
    assert_eq!(
        shown,
        [
            (
                AttemptId::from_u128(1),
                "closed",
                Some(VanishDiscovery::Inventory)
            ),
            (
                AttemptId::from_u128(2),
                "closed",
                Some(VanishDiscovery::Inventory)
            ),
            (AttemptId::from_u128(3), "reserved", None),
        ]
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    #[test]
    fn should_equal_the_live_rows_when_rebuilt_over_random_pool_histories(seed in any::<u64>(), len in 0_usize..60) {
        // given
        let options = SuiteOptions::default();

        // when
        let checked = block_on(rebuild_equals_live(&MemoryProjectionFactory, &options, seed, len));

        // then
        prop_assert!(checked.is_ok(), "{checked:?}");
    }

    #[test]
    fn should_equal_the_live_rows_when_rebuilt_over_random_host_histories(seed in any::<u64>(), len in 0_usize..60) {
        // given
        let factory = MemoryProjectionFactory;

        // when
        let checked = block_on(host_rebuild_equals_live(&factory, seed, len));

        // then
        prop_assert!(checked.is_ok(), "{checked:?}");
    }

    #[test]
    fn should_equal_the_live_rows_when_rebuilt_over_random_attempt_histories(seed in any::<u64>(), len in 0_usize..60) {
        // given
        let factory = MemoryProjectionFactory;

        // when
        let checked = block_on(attempt_rebuild_equals_live(&factory, seed, len));

        // then
        prop_assert!(checked.is_ok(), "{checked:?}");
    }
}
