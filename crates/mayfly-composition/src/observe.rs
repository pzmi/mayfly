//! Recording each observation until it is recorded (CP-20). Nothing on the link sends an observation
//! again: the data plane sends each once and keeps no copy, so one the store could not take is
//! gone unless it is recorded here. What a lost one would cost is a host left unused (a capacity
//! report), a VM held for its grace (an exit) or an outcome that stays unknown (an answer).

use std::time::Duration;

use mayfly_control::inbox::{Inbox, NotRecorded};
use mayfly_control::journal::{Journal, StreamId};
use mayfly_control::projection::ProjectionStore;
use mayfly_control::queries;
use mayfly_control::store::{Clock, Rng, SaveError, StoreNotifier};
use mayfly_protocol::{DirectiveOutcome, Observation, ObservationKind, RefusalReason};
use tokio::time::Instant;

use crate::supervise::{ShutdownSignal, UnsavedObservations};

/// The first wait before a failed record is tried again; it doubles up to [`RECORD_AGAIN_MAX`].
pub const RECORD_AGAIN_FIRST: Duration = Duration::from_millis(250);

/// The longest wait between two tries: short beside a directive's deadline (2 min for most), so
/// that after an outage the answers that waited are read before their directives are given up.
pub const RECORD_AGAIN_MAX: Duration = Duration::from_secs(5);

/// How often it is said again that the store takes no observation, while that lasts.
pub const SAY_AGAIN: Duration = Duration::from_secs(5 * 60);

/// Whether directives expire on the host before they start (CP-23): nothing counts against an image
/// for it, and the host is held, so without a word a host on which they always do would only stay
/// idle. One lives as long as its session, so the first expiry of each session is said.
#[derive(Debug, Default)]
pub struct Expiries {
    said: bool,
}

impl Expiries {
    /// Whether `observation` is the first directive to expire since one of an attempt was last
    /// carried out. The answers of the reports and listings mayfly asks for do not end it: they
    /// need no VM. Pinned by
    /// `tests::should_say_it_once_until_an_attempts_directive_is_done_when_directives_expire`.
    pub fn first(&mut self, observation: &Observation) -> bool {
        let expired = matches!(
            observation.kind,
            ObservationKind::DirectiveRefused {
                reason: RefusalReason::DeadlineExpired
            }
        );
        let done = observation.kind.outcome() == Some(DirectiveOutcome::Applied)
            && observation.answers.is_some_and(|a| a.attempt.is_some());
        let first = expired && !self.said;
        self.said = (self.said && !done) || expired;
        first
    }
}

/// What the WARNING of an expired directive names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expired {
    /// What the directive asked, `snake_case`; `unknown` when it does not read, and
    /// `none_of_an_attempt` for one of an image or for a report.
    pub directive: String,
    /// Its attempt.
    pub attempt: Option<String>,
    /// The attempt's pool.
    pub pool: Option<String>,
}

/// What `observation` answers, read before the inbox records it: the directive then no longer
/// waits for an answer. Pinned by
/// `tests::should_name_the_directive_the_attempt_and_the_pool_when_a_directive_expired`.
pub async fn expired<P: ProjectionStore>(reads: &P, observation: &Observation) -> Expired {
    let Some((answer, attempt)) = observation.answers.and_then(|a| Some((a, a.attempt?))) else {
        return Expired {
            directive: "none_of_an_attempt".to_owned(),
            attempt: None,
            pool: None,
        };
    };
    let row = queries::pending_effects(reads).await.ok();
    let row = row.and_then(|(rows, _)| {
        rows.into_iter()
            .find(|r| r.directive_id == answer.directive_id)
    });
    Expired {
        directive: row
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |r| r.directive.clone()),
        attempt: Some(attempt.attempt_id.to_string()),
        pool: row.map(|r| r.pool.to_string()),
    }
}

/// What became of an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// It is recorded, whole.
    Recorded,
    /// No later try can record it, or a part of it (one attempt of a listing): it is let go of.
    Dropped,
    /// The run ended first.
    Ended,
}

/// Records `observation`, trying again while the store is unavailable. The observations behind it
/// wait on the link meanwhile, so what is recorded keeps their order; the inbox makes a try that
/// did commit harmless. An error no later try can change ([`SaveError::may_pass`]) is an ERROR and
/// drops it, or it would hold up every other for good; it names the streams it was for. `unsaved` is a test's. Pinned by
/// `tests::should_record_the_report_when_the_first_save_fails`,
/// `should_record_the_report_when_the_store_fails_for_long`,
/// `should_stop_trying_when_the_run_ends`, `should_drop_it_when_no_try_can_record_it` and
/// `should_record_the_next_one_when_the_first_meets_an_unreadable_row`, and that the daemon records
/// through it by `tests/daemon.rs::should_record_the_first_report_when_its_first_two_saves_fail`.
pub async fn record<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    inbox: &Inbox<'_, J, C, R, N>,
    observation: &Observation,
    unsaved: &UnsavedObservations,
    cancel: &mut ShutdownSignal,
) -> Kept {
    let save = || async {
        if unsaved.fails() {
            return Err(SaveError::Busy.into());
        }
        inbox.record(observation).await
    };
    until_recorded(observation.kind.name(), save, cancel).await
}

/// The loop of [`record`] over one try.
async fn until_recorded<T, F: Future<Output = Result<T, NotRecorded>>>(
    kind: &'static str,
    mut record: impl FnMut() -> F,
    cancel: &mut ShutdownSignal,
) -> Kept {
    let began = Instant::now();
    let (mut wait, mut said) = (RECORD_AGAIN_FIRST, None);
    loop {
        match record().await {
            Ok(_) => return Kept::Recorded,
            Err(NotRecorded { error, .. }) if error.may_pass() => {
                let waited = began.elapsed();
                if wait == RECORD_AGAIN_FIRST {
                    tracing::warn!(kind, error = %error, "observation_not_recorded");
                } else if held_back(&mut said, wait, waited) {
                    tracing::error!(
                        kind,
                        error = %error,
                        seconds = waited.as_secs(),
                        "observations_held_back"
                    );
                }
            }
            Err(NotRecorded { error, streams }) => {
                let streams: Vec<&str> = streams.iter().map(StreamId::as_str).collect();
                let streams = streams.join(" ");
                tracing::error!(kind, error = %error, streams, "observation_dropped");
                return Kept::Dropped;
            }
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Kept::Ended,
            () = tokio::time::sleep(wait) => {}
        }
        wait = (wait * 2).min(RECORD_AGAIN_MAX);
    }
}

/// Whether to say now, `waited` after the first try, that the observations are held back: once the
/// next `wait` is the longest, and every [`SAY_AGAIN`] after that. Pinned by
/// `tests::should_say_it_at_the_longest_wait_and_every_five_minutes_when_it_lasts`.
fn held_back(said: &mut Option<Duration>, wait: Duration, waited: Duration) -> bool {
    let due = wait == RECORD_AGAIN_MAX && said.is_none_or(|last| waited - last >= SAY_AGAIN);
    if due {
        *said = Some(waited);
    }
    due
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use mayfly_control::store::stream_of;
    use mayfly_control_domain::attempt::{Attempt, AttemptCommand};
    use mayfly_control_domain::host::Host;
    use mayfly_domain::{
        AttemptId, Deadline, DirectiveId, Generation, HostId, ObservationId, PoolName, Sample as _,
    };
    use mayfly_protocol::{AttemptRef, Capacity, CapacityReport, DirectiveRef, ObservationKind};
    use mayfly_testkit::attempts;
    use mayfly_testkit::clock::FakeClock;
    use mayfly_testkit::contracts::journal::InjectedFault;
    use mayfly_testkit::fleet::{self, EPOCH, FleetStore, T0, World};
    use mayfly_testkit::journal::MemoryJournal;

    use super::*;
    use crate::supervise::Shutdown;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap_or_else(|e| panic!("{e}"))
            .block_on(future)
    }

    /// A host the control plane last heard of with room, and a report that it has two VM slots.
    fn two_slots(store: &FleetStore) -> Observation {
        World::new(store).register_host(HostId::sample().as_str(), fleet::report(64, 0, 4));
        let capacity = Capacity {
            vm_slots: 2,
            macos_guests: 0,
            resources: mayfly_domain::Resources::new(1 << 30, 1 << 30),
        };
        Observation {
            observation_id: ObservationId::from_u128(0x77),
            epoch: EPOCH,
            answers: None,
            observed_at_dp: T0,
            kind: ObservationKind::CapacityReported(CapacityReport {
                report_id: 1_000,
                totals: capacity,
                used: Capacity::default(),
                free: capacity,
                foreign: Capacity::default(),
                reasons: std::collections::BTreeSet::new(),
                unknown: Vec::new(),
            }),
        }
    }

    /// Whether the report is recorded when the store fails the first `failures` saves, the slots
    /// the host's stream then has, and how long it took.
    fn recorded_after(failures: u32) -> (Kept, Option<u32>, Duration) {
        block_on(async {
            let journal = MemoryJournal::new();
            let store = fleet::store(&journal, &FakeClock::at(T0));
            let report = two_slots(&store);
            let inbox = Inbox::new(&store, HostId::sample(), EPOCH);
            let left = Cell::new(failures);
            let stop = Shutdown::new();
            let began = Instant::now();
            let recorded = until_recorded(
                "capacity_reported",
                || {
                    if left.get() > 0 {
                        left.set(left.get() - 1);
                        assert!(journal.inject(InjectedFault::Busy));
                    }
                    inbox.record(&report)
                },
                &mut stop.signal(),
            )
            .await;
            let took = began.elapsed();
            let host = store
                .load::<Host>(HostId::sample().as_str())
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            (recorded, host.capacity.map(|c| c.capacity.vm_slots), took)
        })
    }

    #[test]
    fn should_record_the_report_when_the_first_save_fails() {
        // given
        let failures = 1;

        // when
        let after = recorded_after(failures);

        // then
        assert_eq!(after, (Kept::Recorded, Some(2), RECORD_AGAIN_FIRST));
    }

    #[test]
    fn should_record_the_report_when_the_store_fails_for_long() {
        // given
        let failures = 10;

        // when
        let (recorded, slots, took) = recorded_after(failures);

        // then: 0.25 s doubling to 4 s, then 5 s each
        assert_eq!((recorded, slots), (Kept::Recorded, Some(2)));
        assert_eq!(took, Duration::from_millis(7_750 + 5 * 5_000));
    }

    #[test]
    fn should_stop_trying_when_the_run_ends() {
        block_on(async {
            // given: a store that never takes it, and a stop at the third try
            let (tries, stop) = (Cell::new(0), Shutdown::new());

            // when
            let recorded = until_recorded(
                "inventory",
                async || {
                    tries.set(tries.get() + 1);
                    if tries.get() == 3 {
                        stop.cancel();
                    }
                    Err::<(), NotRecorded>(SaveError::Busy.into())
                },
                &mut stop.signal(),
            )
            .await;

            // then
            assert_eq!((recorded, tries.get()), (Kept::Ended, 3));
        });
    }

    #[test]
    fn should_drop_it_when_no_try_can_record_it() {
        block_on(async {
            // given: a stop at the second try, which must not come
            let (tries, stop) = (Cell::new(0), Shutdown::new());

            // when
            let recorded = until_recorded(
                "inventory",
                async || {
                    tries.set(tries.get() + 1);
                    if tries.get() == 2 {
                        stop.cancel();
                    }
                    Err::<(), NotRecorded>(SaveError::ReadsOutsideRetry.into())
                },
                &mut stop.signal(),
            )
            .await;

            // then
            assert_eq!((recorded, tries.get()), (Kept::Dropped, 1));
        });
    }

    #[test]
    fn should_record_the_next_one_when_the_first_meets_an_unreadable_row() {
        block_on(async {
            // given: an answer whose attempt has an unreadable row, and a report behind it
            let journal = MemoryJournal::new();
            let store = fleet::store(&journal, &FakeClock::at(T0));
            let report = two_slots(&store);
            let attempt_id = AttemptId::from_u128(1);
            journal.damage(
                stream_of::<Attempt>(&attempt_id.to_string()).unwrap_or_else(|e| panic!("{e}")),
            );
            let answer = Observation {
                observation_id: ObservationId::from_u128(0x76),
                answers: Some(DirectiveRef {
                    directive_id: DirectiveId::from_u128(1),
                    attempt: Some(AttemptRef {
                        attempt_id,
                        generation: Generation::FIRST,
                    }),
                }),
                kind: ObservationKind::VmStopped,
                ..report.clone()
            };
            let inbox = Inbox::new(&store, HostId::sample(), EPOCH);
            let (stop, none) = (Shutdown::new(), UnsavedObservations::default());
            let mut cancel = stop.signal();

            // when: within a bound, since the wrong answer is to try for ever
            let both = async {
                [
                    record(&inbox, &answer, &none, &mut cancel).await,
                    record(&inbox, &report, &none, &mut cancel).await,
                ]
            };
            let minute = Duration::from_secs(60);
            let kept = mayfly_testkit_shared::poll::within(minute, "both", both).await;

            // then
            assert_eq!(kept, Ok([Kept::Dropped, Kept::Recorded]));
        });
    }

    #[test]
    fn should_name_the_directive_the_attempt_and_the_pool_when_a_directive_expired() {
        // given: an attempt whose clone was asked for
        let journal = MemoryJournal::new();
        let store = fleet::store(&journal, &FakeClock::at(T0));
        let directive_id = DirectiveId::from_u128(11);
        let issue = AttemptCommand::IssueNext {
            directive_id,
            deadline: Deadline::at(T0),
        };
        for (n, command) in [(1, attempts::start(1)), (2, issue)] {
            let _ = mayfly_testkit::block_on(attempts::save(&store, 1, n, EPOCH, command));
        }
        let expired_for = |directive_id, attempt| Observation {
            observation_id: ObservationId::from_u128(1),
            epoch: EPOCH,
            answers: Some(DirectiveRef {
                directive_id,
                attempt,
            }),
            observed_at_dp: T0,
            kind: ObservationKind::DirectiveRefused {
                reason: RefusalReason::DeadlineExpired,
            },
        };
        let of_one = AttemptRef {
            attempt_id: AttemptId::from_u128(1),
            generation: Generation::FIRST,
        };

        // when: that one expired, one nobody waits for any more, and an image's
        let named = [
            expired_for(directive_id, Some(of_one)),
            expired_for(DirectiveId::from_u128(12), Some(of_one)),
            expired_for(DirectiveId::from_u128(13), None),
        ]
        .map(|o| block_on(expired(&journal, &o)));

        // then
        let (one, pool) = (of_one.attempt_id.to_string(), PoolName::sample());
        let of = |directive: &str, attempt: Option<&str>, pool: Option<&PoolName>| Expired {
            directive: directive.to_owned(),
            attempt: attempt.map(str::to_owned),
            pool: pool.map(ToString::to_string),
        };
        assert_eq!(
            named,
            [
                of("clone_vm", Some(&one), Some(&pool)),
                of("unknown", Some(&one), None),
                of("none_of_an_attempt", None, None),
            ]
        );
    }

    #[test]
    fn should_say_it_once_until_an_attempts_directive_is_done_when_directives_expire() {
        // given: two expired directives, a capacity report asked for, one more, a VM stopped, one
        // more
        let observed = |of_attempt: bool, kind| Observation {
            observation_id: ObservationId::from_u128(1),
            epoch: EPOCH,
            answers: Some(DirectiveRef {
                directive_id: DirectiveId::from_u128(1),
                attempt: of_attempt.then_some(AttemptRef {
                    attempt_id: AttemptId::from_u128(1),
                    generation: Generation::FIRST,
                }),
            }),
            observed_at_dp: T0,
            kind,
        };
        let expired = || {
            let reason = RefusalReason::DeadlineExpired;
            observed(true, ObservationKind::DirectiveRefused { reason })
        };
        let report = ObservationKind::CapacityReported(CapacityReport {
            report_id: 2,
            totals: Capacity::default(),
            used: Capacity::default(),
            free: Capacity::default(),
            foreign: Capacity::default(),
            reasons: std::collections::BTreeSet::new(),
            unknown: Vec::new(),
        });
        let seen = [
            expired(),
            expired(),
            observed(false, report),
            expired(),
            observed(true, ObservationKind::VmStopped),
            expired(),
        ];
        let mut expiries = Expiries::default();

        // when
        let said = seen.map(|o| expiries.first(&o));

        // then
        assert_eq!(said, [true, false, false, false, false, true]);
    }

    #[test]
    fn should_say_it_at_the_longest_wait_and_every_five_minutes_when_it_lasts() {
        // given
        let (mut said, mut wait, mut waited) = (None, RECORD_AGAIN_FIRST, Duration::ZERO);

        // when: a store that fails for eleven minutes
        let mut at = Vec::new();
        while waited < Duration::from_secs(11 * 60) {
            if held_back(&mut said, wait, waited) {
                at.push(waited.as_millis());
            }
            waited += wait;
            wait = (wait * 2).min(RECORD_AGAIN_MAX);
        }

        // then
        assert_eq!(at, [7_750, 307_750, 607_750]);
    }
}
