//! The attempt's `DETERMINISM_CASES` (ver §3.1): accepted cases along the lifecycle and one
//! refused case per [`AttemptRejection`] code. Histories are produced by `decide` itself from
//! command paths, so they are histories the aggregate can really write (every path is checked
//! to be accepted step by step by `should_accept_every_step_when_a_case_path_is_replayed`).

use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest,
    Millis, ObservationId, PoolName, ProviderInstanceId, Sample, SecretHandleId, Slot,
};

use super::command::{
    AttemptCommand, Fact, GuestFacts, GuestOs, GuestRejection, Observation, RefusalReason,
    StartAttempt,
};
use super::events::AttemptEvent;
use super::rejection::AttemptRejection;
use super::state::{AttemptState, QuarantineReason, RetireReason, RunnerRequestId};
use super::{Attempt, decide, evolve};
use crate::aggregate::{DeterminismCase, Expect};
use crate::command::{Actor, Command};

type Step = Command<AttemptCommand>;

const SAGA: Actor = Actor::Automation {
    policy: "attempt_saga",
};
const OPERATOR: Actor = Actor::Operator { uid: 501 };

fn at(run_epoch: u64, actor: Actor, body: AttemptCommand) -> Step {
    Command::new(
        CommandId::from_u128(0xC0),
        Millis::new(1_000),
        Epoch::new(run_epoch),
        actor,
        body,
    )
}

fn saga(body: AttemptCommand) -> Step {
    at(1, SAGA, body)
}

/// Start-up recovery's command under run epoch 1 (`HoldCleanup`, `ReleaseCleanup`: startup only).
fn startup(body: AttemptCommand) -> Step {
    at(1, Actor::Startup, body)
}

/// A deleting attempt whose unsent delete start-up held in its own run.
fn held_unsent_delete() -> Vec<Step> {
    let mut path = then(stopped(), [issue(8)]);
    path.push(startup(AttemptCommand::HoldCleanup));
    path
}

/// The relay's record that directive `n` went out, with the deadline [`issue`] gives.
fn sent(n: u128) -> AttemptCommand {
    AttemptCommand::RecordDirectiveSent {
        directive_id: directive(n),
        deadline: Deadline::at(Millis::new(60_000)),
    }
}

/// The saga's timer, at the deadline [`issue`] gives.
fn timeout(n: u128, at_ms: u64) -> Step {
    Command::new(
        CommandId::from_u128(0xC0),
        Millis::new(at_ms),
        Epoch::new(1),
        SAGA,
        AttemptCommand::RecordDirectiveTimeout {
            directive_id: directive(n),
        },
    )
}

/// Directive `unanswered`, a read, asked once more as `n`.
fn ask_again(unanswered: u128, n: u128) -> AttemptCommand {
    AttemptCommand::AskAgain {
        unanswered: directive(unanswered),
        directive_id: directive(n),
        deadline: Deadline::at(Millis::new(120_000)),
    }
}

fn directive(n: u128) -> DirectiveId {
    DirectiveId::from_u128(0xD000 + n)
}

fn event(n: u128) -> EventId {
    EventId::from_u128(0xE000 + n)
}

fn issue(n: u128) -> AttemptCommand {
    AttemptCommand::IssueNext {
        directive_id: directive(n),
        deadline: Deadline::at(Millis::new(60_000)),
    }
}

fn observe(fact: Fact) -> AttemptCommand {
    AttemptCommand::RecordObservation(Observation {
        observation_id: ObservationId::from_u128(0x0B5),
        epoch: Epoch::FIRST,
        generation: Generation::FIRST,
        fact,
    })
}

fn facts() -> GuestFacts {
    GuestFacts {
        os: GuestOs::Macos,
        uptime: Millis::new(30_000),
    }
}

fn start() -> AttemptCommand {
    AttemptCommand::StartAttempt(StartAttempt {
        attempt_id: AttemptId::from_u128(0xA77E),
        host_id: HostId::sample(),
        slot: Slot::new(0),
        generation: Generation::FIRST,
        pool: PoolName::sample(),
        image_digest: ImageDigest::sample(),
        retry_budget: 2,
    })
}

fn then(mut path: Vec<Step>, more: impl IntoIterator<Item = AttemptCommand>) -> Vec<Step> {
    path.extend(more.into_iter().map(saga));
    path
}

fn started() -> Vec<Step> {
    vec![saga(start())]
}

fn cloning() -> Vec<Step> {
    then(started(), [issue(1)])
}

fn booting() -> Vec<Step> {
    then(
        cloning(),
        [observe(Fact::VmCloned {
            directive_id: directive(1),
            instance_id: ProviderInstanceId::sample(),
        })],
    )
}

fn verifying() -> Vec<Step> {
    then(
        booting(),
        [
            issue(2),
            observe(Fact::VmBooted {
                directive_id: directive(2),
            }),
        ],
    )
}

fn prepared() -> Vec<Step> {
    then(
        verifying(),
        [
            issue(3),
            observe(Fact::GuestVerified {
                directive_id: directive(3),
                facts: facts(),
            }),
        ],
    )
}

fn activating() -> Vec<Step> {
    then(
        prepared(),
        [AttemptCommand::BeginActivation {
            grant_ref: event(1),
        }],
    )
}

fn verified_activation() -> Vec<Step> {
    then(
        activating(),
        [
            issue(4),
            observe(Fact::GuestVerified {
                directive_id: directive(4),
                facts: facts(),
            }),
        ],
    )
}

fn jit_issued() -> Vec<Step> {
    then(
        verified_activation(),
        [AttemptCommand::RecordJitHandle {
            handle_id: SecretHandleId::from_u128(0x5EC),
            registration_ref: event(2),
        }],
    )
}

fn listening() -> Vec<Step> {
    then(
        jit_issued(),
        [
            issue(5),
            observe(Fact::RunnerLaunched {
                directive_id: directive(5),
            }),
        ],
    )
}

fn busy() -> Vec<Step> {
    then(
        listening(),
        [AttemptCommand::BindJob {
            request_id: RunnerRequestId(1),
        }],
    )
}

fn retirement_requested() -> Vec<Step> {
    then(
        listening(),
        [AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        }],
    )
}

fn finished() -> Vec<Step> {
    then(busy(), [observe(Fact::RunnerExited { code: 0 })])
}

/// A busy attempt whose job is known over and whose runner's exit was never seen, its
/// retirement waiting for the deregistration (GH-12).
fn busy_retirement_waiting() -> Vec<Step> {
    then(
        busy(),
        [AttemptCommand::RequestRetirement {
            reason: RetireReason::JobDone,
        }],
    )
}

fn retiring() -> Vec<Step> {
    then(
        finished(),
        [AttemptCommand::RequestRetirement {
            reason: RetireReason::JobDone,
        }],
    )
}

fn stopped() -> Vec<Step> {
    then(
        retiring(),
        [
            issue(6),
            observe(Fact::DiagnosticsExported {
                directive_id: directive(6),
                bytes: 4_096,
                sha256: [7; 32],
            }),
            issue(7),
            observe(Fact::VmStopped {
                directive_id: directive(7),
            }),
        ],
    )
}

fn deleted() -> Vec<Step> {
    then(
        stopped(),
        [
            issue(8),
            observe(Fact::VmDeleted {
                directive_id: directive(8),
            }),
        ],
    )
}

fn closed() -> Vec<Step> {
    then(deleted(), [AttemptCommand::Close])
}

/// A listening runner quarantined: its stop waits for the deregistration (ADR 0076).
fn quarantined_registered() -> Vec<Step> {
    then(
        listening(),
        [AttemptCommand::Quarantine {
            reason: QuarantineReason::ForensicRetention,
        }],
    )
}

fn quarantined() -> Vec<Step> {
    then(
        verifying(),
        [
            issue(3),
            observe(Fact::GuestRejected {
                directive_id: directive(3),
                reason: GuestRejection::ChallengeFailed,
            }),
        ],
    )
}

fn unknown_clone() -> Vec<Step> {
    then(
        cloning(),
        [observe(Fact::OutcomeUnknown {
            directive_id: directive(1),
        })],
    )
}

/// A VM of our exact name that this attempt never recorded cloning: quarantined without an
/// instance id, so no proof can ever be built for it.
fn doubted() -> Vec<Step> {
    then(
        started(),
        [observe(Fact::VmPresent {
            instance_id: ProviderInstanceId::sample(),
            running: false,
        })],
    )
}

/// A restart while the launch is in flight: the handle is orphaned, and the launch the data
/// plane re-observes in the new epoch is recorded.
fn launched_after_restart() -> Vec<Step> {
    let mut path = then(jit_issued(), [issue(5)]);
    path.push(at(
        2,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    ));
    path.push(at(
        2,
        SAGA,
        AttemptCommand::RecordObservation(Observation {
            observation_id: ObservationId::from_u128(0x0B9),
            epoch: Epoch::new(2),
            generation: Generation::FIRST,
            fact: Fact::RunnerLaunched {
                directive_id: directive(5),
            },
        }),
    ));
    path
}

/// An observation in run epoch 2, after an adoption.
fn observe_after_restart(fact: Fact) -> Step {
    at(
        2,
        SAGA,
        AttemptCommand::RecordObservation(Observation {
            observation_id: ObservationId::from_u128(0x0BA),
            epoch: Epoch::new(2),
            generation: Generation::FIRST,
            fact,
        }),
    )
}

/// A launch of unknown outcome (a runner may be registered in the VM), a restart, and the
/// fresh verification of the new epoch refused: Backoff in the activate stage with the
/// registration held (KER-04G).
fn backoff_holding_registration() -> Vec<Step> {
    let mut path = then(
        jit_issued(),
        [
            issue(5),
            observe(Fact::RunnerLaunchUnknown {
                directive_id: directive(5),
            }),
        ],
    );
    path.push(at(
        2,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    ));
    path.push(at(2, SAGA, issue(6)));
    path.push(observe_after_restart(Fact::DirectiveRefused {
        directive_id: directive(6),
        reason: RefusalReason::EffectFailed,
    }));
    path
}

fn retirement_waiting_in_backoff() -> Vec<Step> {
    let mut path = backoff_holding_registration();
    path.push(at(
        2,
        SAGA,
        AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        },
    ));
    path
}

fn adopt_at(run_epoch: u64) -> Step {
    at(
        run_epoch,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    )
}

/// A clone the relay sent before the restart, unanswered: the adoption makes it `Unknown`
/// (CP-04D).
fn clone_in_flight_adopted() -> Vec<Step> {
    let mut path = then(cloning(), [sent(1)]);
    path.push(adopt_at(2));
    path
}

/// A launch whose deadline passed with no answer (CP-17).
fn unanswered_launch() -> Vec<Step> {
    let mut path = then(jit_issued(), [issue(5), sent(5)]);
    path.push(timeout(5, 60_000));
    path
}

/// A verification whose deadline passed with no answer (CP-17).
fn unanswered_verification() -> Vec<Step> {
    let mut path = then(verifying(), [issue(3), sent(3)]);
    path.push(timeout(3, 60_000));
    path
}

/// The question that replaces it, issued at its deadline.
fn asked_again() -> Vec<Step> {
    let mut path = unanswered_verification();
    path.push(asked_at_the_deadline());
    path
}

/// Three questions asked and unanswered (CP-17).
fn spent_verification() -> Vec<Step> {
    let mut path = unanswered_verification();
    for n in 4..6_u128 {
        path.push(late(1, ask_again(n - 1, n)));
        path.push(late(1, sent(n)));
    }
    path
}

/// `body` under run epoch `epoch`, long after every deadline.
fn late(epoch: u64, body: AttemptCommand) -> Step {
    Command::new(
        CommandId::from_u128(0xC6),
        Millis::new(900_000),
        Epoch::new(epoch),
        SAGA,
        body,
    )
}

fn give_up(n: u128) -> AttemptCommand {
    AttemptCommand::GiveUpVerification {
        unanswered: directive(n),
    }
}

fn asked_at_the_deadline() -> Step {
    Command::new(
        CommandId::from_u128(0xC1),
        Millis::new(60_000),
        Epoch::new(1),
        SAGA,
        ask_again(3, 4),
    )
}

fn unanswered_launch_retiring() -> Vec<Step> {
    then(
        unanswered_launch(),
        [AttemptCommand::RequestRetirement {
            reason: RetireReason::JitPresumedLeaked,
        }],
    )
}

/// A deleting attempt whose delete the relay sent before the restart, its cleanup held by
/// start-up under the new run's epoch and then adopted: the delete is `Unknown` (CP-04C).
fn held_delete_adopted() -> Vec<Step> {
    let mut path = then(stopped(), [issue(8), sent(8)]);
    path.push(at(2, Actor::Startup, AttemptCommand::HoldCleanup));
    path.push(adopt_at(2));
    path
}

/// ...and the inventory listed the VM: the delete was not applied, nothing is pending, and the
/// held cleanup issues nothing.
fn held_delete_not_applied() -> Vec<Step> {
    let mut path = held_delete_adopted();
    path.push(observe_after_restart(Fact::VmPresent {
        instance_id: ProviderInstanceId::sample(),
        running: false,
    }));
    path
}

fn adopted() -> Vec<Step> {
    let mut path = prepared();
    path.push(at(
        2,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    ));
    path
}

/// Folds a path through `decide` and `evolve`; stops at the first refusal and reports it.
pub(super) fn replay_path(
    path: Vec<Step>,
) -> (
    AttemptState,
    Vec<AttemptEvent>,
    Option<(usize, AttemptRejection)>,
) {
    let mut state = AttemptState::initial();
    let mut history = Vec::new();
    for (index, step) in path.into_iter().enumerate() {
        match decide(&state, step) {
            Ok(events) => {
                for event in &events {
                    state = evolve(state, event);
                }
                history.extend(events);
            }
            Err(rejection) => return (state, history, Some((index, rejection))),
        }
    }
    (state, history, None)
}

fn history(path: Vec<Step>) -> Vec<AttemptEvent> {
    replay_path(path).1
}

fn case(
    name: &'static str,
    path: Vec<Step>,
    command: Step,
    expect: Expect,
) -> DeterminismCase<Attempt> {
    DeterminismCase {
        name,
        history: history(path),
        command,
        expect,
    }
}

fn accepted(name: &'static str, path: Vec<Step>, body: AttemptCommand) -> DeterminismCase<Attempt> {
    case(name, path, saga(body), Expect::Accepted)
}

fn refused(name: &'static str, path: Vec<Step>, body: AttemptCommand) -> DeterminismCase<Attempt> {
    case(name, path, saga(body), Expect::Refused)
}

/// Every path a case starts from, for the replay check.
#[cfg(test)]
pub(super) fn paths() -> Vec<Vec<Step>> {
    vec![
        started(),
        cloning(),
        booting(),
        verifying(),
        prepared(),
        activating(),
        verified_activation(),
        jit_issued(),
        listening(),
        busy(),
        retirement_requested(),
        finished(),
        retiring(),
        stopped(),
        deleted(),
        closed(),
        quarantined(),
        quarantined_registered(),
        unknown_clone(),
        doubted(),
        adopted(),
        clone_in_flight_adopted(),
        then(stopped(), [issue(8), sent(8)]),
        then(jit_issued(), [issue(5), sent(5)]),
        launched_after_restart(),
        backoff_holding_registration(),
        retirement_waiting_in_backoff(),
        busy_retirement_waiting(),
        held_delete_adopted(),
        held_delete_not_applied(),
        held_unsent_delete(),
    ]
}

pub(super) fn cases() -> Vec<DeterminismCase<Attempt>> {
    vec![
        // accepted, along the lifecycle
        accepted("start_attempt", Vec::new(), start()),
        accepted("issue_clone", started(), issue(1)),
        accepted(
            "record_clone",
            cloning(),
            observe(Fact::VmCloned {
                directive_id: directive(1),
                instance_id: ProviderInstanceId::sample(),
            }),
        ),
        accepted(
            "verification_prepares",
            then(verifying(), [issue(3)]),
            observe(Fact::GuestVerified {
                directive_id: directive(3),
                facts: facts(),
            }),
        ),
        accepted(
            "begin_activation",
            prepared(),
            AttemptCommand::BeginActivation {
                grant_ref: event(1),
            },
        ),
        accepted(
            "record_jit_handle",
            verified_activation(),
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5EC),
                registration_ref: event(2),
            },
        ),
        accepted("launch_runner", jit_issued(), issue(5)),
        accepted(
            "bind_job",
            listening(),
            AttemptCommand::BindJob {
                request_id: RunnerRequestId(1),
            },
        ),
        accepted(
            "retirement_waits_for_deregistration",
            listening(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Surplus,
            },
        ),
        case(
            "retirement_in_backoff_waits_for_deregistration",
            backoff_holding_registration(),
            at(
                2,
                SAGA,
                AttemptCommand::RequestRetirement {
                    reason: RetireReason::Surplus,
                },
            ),
            Expect::Accepted,
        ),
        case(
            "spent_activation_holding_registration_requests_retirement",
            {
                let mut path = backoff_holding_registration();
                path.push(at(2, SAGA, issue(7)));
                path
            },
            observe_after_restart(Fact::DirectiveRefused {
                directive_id: directive(7),
                reason: RefusalReason::EffectFailed,
            }),
            Expect::Accepted,
        ),
        case(
            "second_retirement_refused_while_one_waits_in_backoff",
            retirement_waiting_in_backoff(),
            at(
                2,
                SAGA,
                AttemptCommand::RequestRetirement {
                    reason: RetireReason::Drain,
                },
            ),
            Expect::Refused,
        ),
        accepted(
            "quarantine_requests_the_deregistration_before_its_stop",
            listening(),
            AttemptCommand::Quarantine {
                reason: QuarantineReason::ForensicRetention,
            },
        ),
        accepted(
            "quarantine_stop_deregistration_confirmed",
            quarantined_registered(),
            AttemptCommand::ConfirmRetirement,
        ),
        accepted(
            "quarantine_stop_deregistration_refused_busy",
            quarantined_registered(),
            AttemptCommand::WithdrawRetirement,
        ),
        refused(
            "quarantine_stop_waits_for_the_deregistration",
            quarantined_registered(),
            issue(10),
        ),
        refused(
            "quarantine_stop_needs_no_confirmation_without_a_registration",
            quarantined(),
            AttemptCommand::ConfirmRetirement,
        ),
        accepted(
            "withdraw_retirement_when_github_says_busy",
            retirement_requested(),
            AttemptCommand::WithdrawRetirement,
        ),
        accepted(
            "retire_finished",
            finished(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JobDone,
            },
        ),
        accepted(
            "retire_busy_once_its_job_is_over_waits_for_deregistration",
            busy(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JobDone,
            },
        ),
        refused(
            "retire_busy_before_its_job_is_over_refused",
            busy(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::GuestDied,
            },
        ),
        refused(
            "second_retirement_refused_while_one_waits_in_busy",
            busy_retirement_waiting(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JobDone,
            },
        ),
        accepted(
            "confirm_retirement_of_a_busy_attempt",
            busy_retirement_waiting(),
            AttemptCommand::ConfirmRetirement,
        ),
        accepted(
            "withdraw_retirement_of_a_busy_attempt",
            busy_retirement_waiting(),
            AttemptCommand::WithdrawRetirement,
        ),
        accepted(
            "retire_exited_without_a_job_waits_for_deregistration",
            then(listening(), [observe(Fact::RunnerExited { code: 1 })]),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::VmStopped,
            },
        ),
        accepted(
            "retire_done_unbound_waits_for_deregistration",
            then(listening(), [observe(Fact::RunnerExited { code: 0 })]),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JobDone,
            },
        ),
        accepted(
            "retire_exited_without_its_completion_waits_for_deregistration",
            finished(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::GuestDied,
            },
        ),
        accepted(
            "retirement_beside_an_unanswered_launch",
            unanswered_launch(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JitPresumedLeaked,
            },
        ),
        accepted(
            "unanswered_launch_retires_on_the_removals_answer",
            unanswered_launch_retiring(),
            observe(Fact::RunnerRemoved),
        ),
        refused(
            "unanswered_launch_is_not_confirmed_by_a_command",
            unanswered_launch_retiring(),
            AttemptCommand::ConfirmRetirement,
        ),
        refused(
            "removals_answer_without_a_retirement",
            unanswered_launch(),
            observe(Fact::RunnerRemoved),
        ),
        accepted(
            "exit_settles_an_unanswered_launch",
            unanswered_launch(),
            observe(Fact::RunnerExited { code: 0 }),
        ),
        case(
            "unanswered_verification_is_asked_again",
            unanswered_verification(),
            asked_at_the_deadline(),
            Expect::Accepted,
        ),
        accepted(
            "read_asked_again_is_sent",
            asked_again(),
            AttemptCommand::RecordDirectiveSent {
                directive_id: directive(4),
                deadline: Deadline::at(Millis::new(120_000)),
            },
        ),
        accepted(
            "verification_that_never_began_settles_nothing",
            asked_again(),
            observe(Fact::DirectiveRefused {
                directive_id: directive(4),
                reason: RefusalReason::DeadlineExpired,
            }),
        ),
        case(
            "unanswered_guest_is_given_up",
            spent_verification(),
            late(1, give_up(5)),
            Expect::Accepted,
        ),
        case(
            "guest_is_not_given_up_with_questions_left",
            unanswered_verification(),
            late(1, give_up(3)),
            Expect::Refused,
        ),
        case(
            "verification_has_no_fourth_question",
            spent_verification(),
            late(1, ask_again(5, 6)),
            Expect::Refused,
        ),
        refused(
            "unanswered_launch_is_not_asked_again",
            unanswered_launch(),
            ask_again(5, 6),
        ),
        accepted("delete_with_proof", stopped(), issue(8)),
        accepted(
            "unknown_left_by_inventory",
            unknown_clone(),
            observe(Fact::VmPresent {
                instance_id: ProviderInstanceId::sample(),
                running: false,
            }),
        ),
        accepted(
            "guest_never_asked_is_retired",
            then(
                verifying(),
                [
                    issue(3),
                    sent(3),
                    observe(Fact::NotBegun {
                        directive_id: directive(3),
                    }),
                ],
            ),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
        ),
        refused(
            "guest_asked_is_not_retired",
            unanswered_verification(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
        ),
        accepted(
            "clone_never_began",
            cloning(),
            observe(Fact::NotBegun {
                directive_id: directive(1),
            }),
        ),
        accepted(
            "clone_that_never_began_is_not_there",
            then(
                cloning(),
                [observe(Fact::NotBegun {
                    directive_id: directive(1),
                })],
            ),
            observe(Fact::VmAbsent),
        ),
        accepted(
            "stage_failure_backs_off",
            cloning(),
            observe(Fact::DirectiveRefused {
                directive_id: directive(1),
                reason: RefusalReason::EffectFailed,
            }),
        ),
        accepted(
            "expired_clone_backs_off",
            cloning(),
            observe(Fact::DirectiveRefused {
                directive_id: directive(1),
                reason: RefusalReason::DeadlineExpired,
            }),
        ),
        accepted(
            "launch_without_its_config_retires",
            then(jit_issued(), [issue(5)]),
            observe(Fact::DirectiveRefused {
                directive_id: directive(5),
                reason: RefusalReason::LaunchConfigAbsent,
            }),
        ),
        case(
            "launch_after_a_restart_without_its_config_retires",
            {
                let mut path = then(jit_issued(), [issue(5)]);
                path.push(adopt_at(2));
                path
            },
            observe_after_restart(Fact::DirectiveRefused {
                directive_id: directive(5),
                reason: RefusalReason::LaunchConfigAbsent,
            }),
            Expect::Accepted,
        ),
        accepted(
            "vanished_vm_closes",
            then(booting(), [issue(2)]),
            observe(Fact::DirectiveRefused {
                directive_id: directive(2),
                reason: RefusalReason::TargetAbsent,
            }),
        ),
        accepted(
            "inventory_vanished_vm_closes",
            booting(),
            observe(Fact::VmAbsent),
        ),
        accepted(
            "guest_rejected_quarantines",
            then(verifying(), [issue(3)]),
            observe(Fact::GuestRejected {
                directive_id: directive(3),
                reason: GuestRejection::ChallengeFailed,
            }),
        ),
        case(
            "adopt_orphans_handle",
            jit_issued(),
            at(
                2,
                Actor::Startup,
                AttemptCommand::Adopt {
                    inventory_ref: event(3),
                },
            ),
            Expect::Accepted,
        ),
        case(
            "adopt_makes_sent_clone_unknown",
            then(cloning(), [sent(1)]),
            adopt_at(2),
            Expect::Accepted,
        ),
        case(
            "adopt_makes_sent_delete_unknown",
            then(stopped(), [issue(8), sent(8)]),
            adopt_at(2),
            Expect::Accepted,
        ),
        case(
            "adopt_makes_sent_launch_unknown_and_orphans_handle",
            then(jit_issued(), [issue(5), sent(5)]),
            adopt_at(2),
            Expect::Accepted,
        ),
        case(
            "hold_unsent_delete_before_adoption",
            then(stopped(), [issue(8)]),
            at(2, Actor::Startup, AttemptCommand::HoldCleanup),
            Expect::Accepted,
        ),
        case(
            "hold_sent_delete_before_adoption",
            then(stopped(), [issue(8), sent(8)]),
            at(2, Actor::Startup, AttemptCommand::HoldCleanup),
            Expect::Accepted,
        ),
        case(
            "adopt_held_cleanup_makes_sent_delete_unknown",
            {
                let mut path = then(stopped(), [issue(8), sent(8)]);
                path.push(at(2, Actor::Startup, AttemptCommand::HoldCleanup));
                path
            },
            adopt_at(2),
            Expect::Accepted,
        ),
        case(
            "inventory_reads_held_delete_not_applied",
            held_delete_adopted(),
            observe_after_restart(Fact::VmPresent {
                instance_id: ProviderInstanceId::sample(),
                running: false,
            }),
            Expect::Accepted,
        ),
        case(
            "release_held_cleanup",
            held_delete_not_applied(),
            at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
            Expect::Accepted,
        ),
        case(
            "adopt_keeps_held_clone_in_flight",
            cloning(),
            adopt_at(2),
            Expect::Accepted,
        ),
        case(
            "inventory_resolves_adopted_clone",
            clone_in_flight_adopted(),
            observe_after_restart(Fact::VmPresent {
                instance_id: ProviderInstanceId::sample(),
                running: false,
            }),
            Expect::Accepted,
        ),
        case(
            "inventory_absence_backs_off_adopted_clone",
            clone_in_flight_adopted(),
            observe_after_restart(Fact::VmAbsent),
            Expect::Accepted,
        ),
        accepted(
            "stale_generation_ignored",
            cloning(),
            AttemptCommand::RecordObservation(Observation {
                observation_id: ObservationId::from_u128(0x0B6),
                epoch: Epoch::FIRST,
                generation: Generation::FIRST.next().unwrap_or(Generation::FIRST),
                fact: Fact::VmAbsent,
            }),
        ),
        case(
            "operator_resolves_quarantine",
            quarantined(),
            at(1, OPERATOR, AttemptCommand::ResolveQuarantine),
            Expect::Accepted,
        ),
        accepted("close_deleted", deleted(), AttemptCommand::Close),
        accepted("record_sent", cloning(), sent(1)),
        case(
            "timeout_makes_unknown",
            then(cloning(), [sent(1)]),
            timeout(1, 60_000),
            Expect::Accepted,
        ),
        // refused, one per code
        refused("not_started", Vec::new(), issue(1)),
        refused("already_started", started(), start()),
        refused("closed", closed(), AttemptCommand::Close),
        case(
            "stale_run",
            adopted(),
            saga(AttemptCommand::BeginActivation {
                grant_ref: event(1),
            }),
            Expect::Refused,
        ),
        case(
            "not_adopted",
            prepared(),
            at(
                2,
                SAGA,
                AttemptCommand::BeginActivation {
                    grant_ref: event(1),
                },
            ),
            Expect::Refused,
        ),
        case(
            "outcome_unknown_after_adopting_a_sent_clone",
            clone_in_flight_adopted(),
            at(
                2,
                SAGA,
                AttemptCommand::RequestRetirement {
                    reason: RetireReason::Surplus,
                },
            ),
            Expect::Refused,
        ),
        case(
            "adopt_sent_clone_already_current",
            then(cloning(), [sent(1)]),
            adopt_at(1),
            Expect::Refused,
        ),
        refused(
            "outcome_unknown",
            unknown_clone(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Surplus,
            },
        ),
        refused("directive_pending", cloning(), issue(2)),
        case(
            "deadline_not_reached",
            then(cloning(), [sent(1)]),
            timeout(1, 59_999),
            Expect::Refused,
        ),
        case(
            "directive_not_sent",
            cloning(),
            timeout(1, 60_000),
            Expect::Refused,
        ),
        case(
            "directive_not_pending",
            booting(),
            timeout(1, 60_000),
            Expect::Refused,
        ),
        refused("nothing_to_issue", prepared(), issue(4)),
        refused(
            "observation_mismatch",
            cloning(),
            observe(Fact::VmBooted {
                directive_id: directive(1),
            }),
        ),
        refused(
            "not_prepared",
            listening(),
            AttemptCommand::BeginActivation {
                grant_ref: event(1),
            },
        ),
        refused(
            "not_activating",
            listening(),
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5ED),
                registration_ref: event(2),
            },
        ),
        refused(
            "no_grant",
            prepared(),
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5EC),
                registration_ref: event(2),
            },
        ),
        refused(
            "no_fresh_verification",
            activating(),
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5EC),
                registration_ref: event(2),
            },
        ),
        refused(
            "jit_already_issued",
            jit_issued(),
            AttemptCommand::RecordJitHandle {
                handle_id: SecretHandleId::from_u128(0x5ED),
                registration_ref: event(2),
            },
        ),
        refused(
            "not_listening",
            prepared(),
            AttemptCommand::BindJob {
                request_id: RunnerRequestId(1),
            },
        ),
        refused(
            "job_already_bound",
            busy(),
            AttemptCommand::BindJob {
                request_id: RunnerRequestId(2),
            },
        ),
        case(
            "jit_presumed_leaked",
            launched_after_restart(),
            at(
                2,
                SAGA,
                AttemptCommand::BindJob {
                    request_id: RunnerRequestId(1),
                },
            ),
            Expect::Refused,
        ),
        refused(
            "busy",
            busy(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Surplus,
            },
        ),
        refused(
            "already_retiring",
            retiring(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
        ),
        refused(
            "terminal",
            deleted(),
            AttemptCommand::Quarantine {
                reason: QuarantineReason::ForensicRetention,
            },
        ),
        refused(
            "quarantined",
            quarantined(),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
        ),
        refused(
            "no_retirement_requested",
            listening(),
            AttemptCommand::ConfirmRetirement,
        ),
        refused(
            "already_quarantined",
            quarantined(),
            AttemptCommand::Quarantine {
                reason: QuarantineReason::ForensicRetention,
            },
        ),
        case(
            "already_current",
            prepared(),
            at(
                1,
                Actor::Startup,
                AttemptCommand::Adopt {
                    inventory_ref: event(3),
                },
            ),
            Expect::Refused,
        ),
        case(
            "not_quarantined",
            prepared(),
            at(1, OPERATOR, AttemptCommand::ResolveQuarantine),
            Expect::Refused,
        ),
        refused(
            "operator_only",
            quarantined(),
            AttemptCommand::ResolveQuarantine,
        ),
        case(
            "no_proof",
            doubted(),
            at(1, OPERATOR, AttemptCommand::ResolveQuarantine),
            Expect::Refused,
        ),
        refused("not_terminal", prepared(), AttemptCommand::Close),
        case(
            "cleanup_held",
            held_delete_not_applied(),
            at(2, SAGA, issue(9)),
            Expect::Refused,
        ),
        case(
            "no_cleanup_to_hold",
            prepared(),
            startup(AttemptCommand::HoldCleanup),
            Expect::Refused,
        ),
        case(
            "hold_cleanup_already_held",
            held_unsent_delete(),
            startup(AttemptCommand::HoldCleanup),
            Expect::Refused,
        ),
        case(
            "cleanup_not_held",
            then(stopped(), [issue(8)]),
            startup(AttemptCommand::ReleaseCleanup),
            Expect::Refused,
        ),
        case(
            "release_cleanup_not_adopted",
            held_unsent_delete(),
            at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
            Expect::Refused,
        ),
        case(
            "abandon_drops_an_unknown_clone",
            unknown_clone(),
            startup(AttemptCommand::Abandon),
            Expect::Accepted,
        ),
        case(
            "nothing_to_abandon",
            vec![saga(start())],
            startup(AttemptCommand::Abandon),
            Expect::Refused,
        ),
        refused(
            "abandon_startup_only",
            unknown_clone(),
            AttemptCommand::Abandon,
        ),
        refused(
            "startup_only",
            then(stopped(), [issue(8)]),
            AttemptCommand::HoldCleanup,
        ),
        case(
            "release_cleanup_startup_only",
            held_unsent_delete(),
            at(1, OPERATOR, AttemptCommand::ReleaseCleanup),
            Expect::Refused,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_accept_every_step_when_a_case_path_is_replayed() {
        // given
        let paths = paths();
        // when
        let refusals: Vec<(usize, Option<(usize, AttemptRejection)>)> = paths
            .into_iter()
            .map(|path| replay_path(path).2)
            .enumerate()
            .filter(|(_, refusal)| refusal.is_some())
            .collect();
        // then
        assert!(refusals.is_empty(), "{refusals:?}");
    }
}
