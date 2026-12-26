//! What P15's breaker counts of one attempt (`pool::first_failure`, the CP-06 card), over
//! histories the attempt itself decided.

use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, Fact, GuestRejection, QUESTIONS, RefusalReason, RetireReason,
    Stage,
};
use mayfly_control_domain::pool::{FailureCause, PoolFailure, first_failure};
use mayfly_domain::{Deadline, Millis};

use crate::support::{
    SAGA, Step, activating, apply, at, backoff_holding_registration, booting, busy, cloning,
    directive, event, facts, finished_without_a_job, give_up, handle, issue, jit_issued, listening,
    observe, observe_in, prepared, quarantined, reach, retiring, saga, spent_verification, started,
    then, unknown_clone, vanished, verifying,
};

fn history(path: &[Step]) -> Vec<AttemptEvent> {
    reach(path).1
}

/// The cause and stage counted for `path` when no job of it is known.
fn counted(path: &[Step]) -> Option<(FailureCause, Stage)> {
    first_failure(&history(path), false).map(|f| (f.cause, f.stage))
}

fn request(reason: RetireReason) -> AttemptCommand {
    AttemptCommand::RequestRetirement { reason }
}

fn exit() -> AttemptCommand {
    observe(Fact::RunnerExited { code: 1 })
}

fn refused(n: u128) -> AttemptCommand {
    refused_for(n, RefusalReason::EffectFailed)
}

fn refused_for(n: u128, reason: RefusalReason) -> AttemptCommand {
    observe(Fact::DirectiveRefused {
        directive_id: directive(n),
        reason,
    })
}

/// The refusals by which the host declines: nothing was tried.
const DECLINED: [RefusalReason; 4] = [
    RefusalReason::InsufficientResources,
    RefusalReason::SafeMode,
    RefusalReason::StaleEpoch,
    RefusalReason::DeadlineExpired,
];

#[test]
fn should_count_a_stage_failure_only_when_its_budget_is_spent() {
    // given: a budget of two clones
    let once = then(started(), [issue(1), refused(1)]);
    let twice = then(once.clone(), [issue(2), refused(2)]);

    // when
    let (backed_off, spent) = (counted(&once), counted(&twice));

    // then
    assert_eq!(backed_off, None);
    assert_eq!(spent, Some((FailureCause::StageFailed, Stage::Clone)));
}

#[test]
fn should_count_the_last_backoff_when_the_budget_is_spent_holding_a_registration() {
    // given: activation failed for good with a JIT issued, so the attempt waits for its
    // deregistration; then it retires
    let mut waiting = backoff_holding_registration();
    waiting.push(at(2, SAGA, issue(7)));
    waiting.push(at(
        2,
        SAGA,
        observe_in(
            2,
            Fact::DirectiveRefused {
                directive_id: directive(7),
                reason: RefusalReason::EffectFailed,
            },
        ),
    ));
    let mut retired = waiting.clone();
    retired.push(at(2, SAGA, AttemptCommand::ConfirmRetirement));

    // when
    let (first, after) = (
        first_failure(&history(&waiting), false),
        first_failure(&history(&retired), false),
    );

    // then: the backoff is the failure, and the retirement that follows is the same one
    assert_eq!(
        first.map(|f| (f.cause, f.stage)),
        Some((FailureCause::StageFailed, Stage::Activate))
    );
    assert_eq!(first, after);
    assert!(history(&retired).len() > history(&waiting).len());
}

#[test]
fn should_count_a_spent_budget_only_when_its_last_try_was_not_declined() {
    for declined in DECLINED {
        // given: a budget of two clones, the host declining both, the first or the last
        let clones = |first, last| {
            then(
                started(),
                [
                    issue(1),
                    refused_for(1, first),
                    issue(2),
                    refused_for(2, last),
                ],
            )
        };
        let failed = RefusalReason::EffectFailed;

        // when
        let (both, first, last) = (
            counted(&clones(declined, declined)),
            counted(&clones(declined, failed)),
            counted(&clones(failed, declined)),
        );

        // then
        assert_eq!(both, None, "{declined:?}");
        assert_eq!(first, Some((FailureCause::StageFailed, Stage::Clone)));
        assert_eq!(last, None, "{declined:?}");
    }
}

#[test]
fn should_count_a_spent_budget_when_a_listing_shows_the_last_try_not_applied() {
    // given: the host declined the first clone; the second was sent, its outcome unknown, and a
    // complete listing does not show the VM
    let path = then(
        started(),
        [
            issue(1),
            refused_for(1, RefusalReason::InsufficientResources),
            issue(2),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(2),
            }),
            observe(Fact::VmAbsent),
        ],
    );

    // when
    let found = counted(&path);

    // then: no one declined the last one
    assert!(
        history(&path)
            .iter()
            .any(|e| matches!(e, AttemptEvent::DirectiveObservedNotApplied(_)))
    );
    assert_eq!(found, Some((FailureCause::StageFailed, Stage::Clone)));
}

#[test]
fn should_count_nothing_when_the_attempt_was_given_up_with_its_folder() {
    // given: an attempt given up while its clone was unanswered
    let mut path = unknown_clone();
    path.push(at(2, Actor::Startup, AttemptCommand::Abandon));

    // when
    let found = counted(&path);

    // then: the breaker sees no failure of the pool in it
    assert_eq!(found, None);
}

#[test]
fn should_count_nothing_when_an_effect_that_never_began_was_given_up_with_its_folder() {
    // given: a clone whose folder was never seen, then the folder given up
    let mut path = cloning();
    path.push(at(
        1,
        SAGA,
        observe(Fact::NotBegun {
            directive_id: directive(1),
        }),
    ));
    path.push(at(2, Actor::Startup, AttemptCommand::Abandon));

    // when
    let found = counted(&path);

    // then
    assert_eq!(found, None);
}

#[test]
fn should_count_neither_the_backoff_nor_its_retirement_when_the_host_declined_the_last_try() {
    // given: activation's last try declined with a JIT issued, then the retirement confirmed
    let mut path = backoff_holding_registration();
    for body in [
        issue(7),
        observe_in(
            2,
            Fact::DirectiveRefused {
                directive_id: directive(7),
                reason: RefusalReason::SafeMode,
            },
        ),
        AttemptCommand::ConfirmRetirement,
    ] {
        path.push(at(2, SAGA, body));
    }
    let events = history(&path);

    // when
    let found = first_failure(&events, false);

    // then
    assert!(matches!(
        events.last(),
        Some(AttemptEvent::AttemptRetired(e)) if e.reason == RetireReason::StageFailed
    ));
    assert_eq!(found, None);
}

#[test]
fn should_count_a_refused_launch_only_when_it_was_tried() {
    // given: a launch answered with each reason that retires the attempt
    let launch = |reason| then(jit_issued(), [issue(5), refused_for(5, reason)]);

    // when
    let failed = counted(&launch(RefusalReason::EffectFailed));
    let declined = DECLINED.map(|reason| counted(&launch(reason)));

    // then
    assert_eq!(failed, Some((FailureCause::LaunchFailed, Stage::Activate)));
    assert_eq!(declined, [None; 4]);
}

#[test]
fn should_count_nothing_when_the_last_try_expired_before_it_started() {
    // given: a clone that failed, then one whose deadline passed before it started; and a launch
    // that expired so
    let expired = RefusalReason::DeadlineExpired;
    let clone = then(
        started(),
        [issue(1), refused(1), issue(2), refused_for(2, expired)],
    );
    let launch = then(jit_issued(), [issue(5), refused_for(5, expired)]);

    // when
    let found = [counted(&clone), counted(&launch)];

    // then
    assert_eq!(found, [None; 2]);
}

/// A launch issued with its config in run 1, not sent, and refused in run 2 for want of it.
fn launch_whose_config_a_restart_lost() -> Vec<Step> {
    let mut path = then(jit_issued(), [issue(5)]);
    let adopt = AttemptCommand::Adopt {
        inventory_ref: event(3),
    };
    path.push(at(2, Actor::Startup, adopt));
    path.push(at(
        2,
        SAGA,
        observe_in(
            2,
            Fact::DirectiveRefused {
                directive_id: directive(5),
                reason: RefusalReason::LaunchConfigAbsent,
            },
        ),
    ));
    path
}

#[test]
fn should_count_nothing_when_the_config_was_taken_in_an_earlier_session() {
    // given: the restart ended the session that issued the config, and emptied the data plane's
    // store
    let path = launch_whose_config_a_restart_lost();

    // when
    let events = history(&path);
    let found = counted(&path);

    // then: the attempt still ends as a refused launch
    assert!(
        events.iter().any(|e| matches!(
            e,
            AttemptEvent::AttemptRetired(e) if e.reason == RetireReason::LaunchRefused
        )),
        "{events:?}"
    );
    assert_eq!(found, None);
}

#[test]
fn should_count_a_failed_launch_when_the_config_is_absent_in_its_own_session() {
    // given
    let path = then(
        jit_issued(),
        [issue(5), refused_for(5, RefusalReason::LaunchConfigAbsent)],
    );

    // when
    let found = counted(&path);

    // then
    assert_eq!(found, Some((FailureCause::LaunchFailed, Stage::Activate)));
}

/// A launch whose outcome is unknown: it failed after the config was written, or timed out.
fn unknown_launch() -> Vec<Step> {
    then(
        jit_issued(),
        [
            issue(5),
            observe(Fact::RunnerLaunchUnknown {
                directive_id: directive(5),
            }),
        ],
    )
}

#[test]
fn should_count_an_unknown_launch_once_retired_only_when_no_job_is_known() {
    // given: the config presumed leaked, its runner removed; and the runner's exit read as well
    let leaked = request(RetireReason::JitPresumedLeaked);
    let confirm = AttemptCommand::ConfirmRetirement;
    let waiting = then(unknown_launch(), [leaked.clone()]);
    let retired = then(waiting.clone(), [confirm.clone()]);
    let exited = then(unknown_launch(), [exit(), leaked, confirm]);

    for path in [retired, exited] {
        let events = history(&path);

        // when
        let (unknown, known) = (first_failure(&events, false), first_failure(&events, true));

        // then: at the retirement, once the runner can take no job any more
        assert_eq!(
            unknown,
            Some(PoolFailure {
                at: events.len() - 1,
                cause: FailureCause::LaunchUnknown,
                stage: Stage::Activate,
            })
        );
        assert_eq!(known, None);
    }
    assert_eq!(counted(&unknown_launch()), None);
    assert_eq!(counted(&waiting), None);
}

#[test]
fn should_not_count_an_unknown_launch_when_the_attempt_ended_for_another_reason() {
    // given: a drain asked first, or the VM was seen stopped, as for a runner that exited
    let drained = then(
        unknown_launch(),
        [
            request(RetireReason::Drain),
            AttemptCommand::ConfirmRetirement,
        ],
    );
    let stopped = then(unknown_launch(), [observe(Fact::VmObservedStopped)]);

    // when
    let found = [counted(&drained), counted(&stopped)];

    // then
    assert_eq!(found, [None; 2]);
}

#[test]
fn should_count_a_launch_a_restart_cut_off_when_nothing_answered_it() {
    // given: a launch sent under run 1 and unanswered; the next run adopts the attempt, whose
    // handle is orphaned
    let adopted = |answer: Option<Fact>| {
        let mut path = then(
            jit_issued(),
            [
                issue(5),
                AttemptCommand::RecordDirectiveSent {
                    directive_id: directive(5),
                    deadline: Deadline::at(Millis::new(600_000)),
                },
            ],
        );
        let adopt = AttemptCommand::Adopt {
            inventory_ref: event(3),
        };
        path.push(at(2, Actor::Startup, adopt));
        if let Some(fact) = answer {
            path.push(at(2, SAGA, observe_in(2, fact)));
        }
        path
    };
    let leaked = || at(2, SAGA, request(RetireReason::JitPresumedLeaked));
    let retired = |answer| {
        let mut path = adopted(Some(answer));
        path.push(leaked());
        path.push(at(2, SAGA, AttemptCommand::ConfirmRetirement));
        path
    };

    // when: nothing answers it, or the new session answers unknown, or launched
    let (waiting, _) = reach(&adopted(None));
    let held = apply(&waiting, leaked()).map(|(state, _)| state.pending);
    let mut cut_off = adopted(None);
    cut_off.push(leaked());
    cut_off.push(at(2, SAGA, observe_in(2, Fact::RunnerRemoved)));
    let retired_unanswered = history(&cut_off);
    let unknown = counted(&retired(Fact::RunnerLaunchUnknown {
        directive_id: directive(5),
    }));
    let answered = counted(&retired(Fact::RunnerLaunched {
        directive_id: directive(5),
    }));

    // then: unanswered, its retirement waits beside it (`Unknown` leaves only on an observation)
    // and, once GitHub removed the runner, it counts once, unless a job is known (the owner's rule
    // 5). An answered launch did not fail
    assert_eq!(held, Ok(waiting.pending));
    assert_eq!(counted(&adopted(None)), None);
    assert!(matches!(
        retired_unanswered.last(),
        Some(AttemptEvent::AttemptRetired(e)) if e.reason == RetireReason::JitPresumedLeaked
    ));
    assert_eq!(first_failure(&retired_unanswered, true), None);
    assert_eq!(
        counted(&cut_off),
        Some((FailureCause::LaunchUnknown, Stage::Activate))
    );
    assert_eq!(unknown, counted(&cut_off));
    assert_eq!(answered, None);
}

#[test]
fn should_count_an_unanswered_launch_once_retired_when_no_job_is_known() {
    // given: a launch whose deadline passed with no answer (CP-17), presumed leaked
    let unanswered = then(jit_issued(), [issue(5)]);
    let mut unanswered = then(
        unanswered,
        [observe(Fact::OutcomeUnknown {
            directive_id: directive(5),
        })],
    );
    unanswered.push(at(1, SAGA, request(RetireReason::JitPresumedLeaked)));
    let removed = then(unanswered.clone(), [observe(Fact::RunnerRemoved)]);
    let exited = then(
        unanswered.clone(),
        [exit(), AttemptCommand::ConfirmRetirement],
    );
    let late = then(
        unanswered.clone(),
        [
            observe(Fact::RunnerLaunched {
                directive_id: directive(5),
            }),
            AttemptCommand::ConfirmRetirement,
        ],
    );

    // when
    let waiting = counted(&unanswered);
    let retired = counted(&removed);
    let with_a_job = first_failure(&history(&removed), true);
    let seen_exiting = counted(&exited);
    let answered_late = counted(&late);

    // then: only once it is retired, with no job known, and never answered, its exit seen or not
    assert_eq!(waiting, None);
    assert_eq!(
        retired,
        Some((FailureCause::LaunchUnknown, Stage::Activate))
    );
    assert_eq!(seen_exiting, retired);
    assert_eq!(with_a_job, None);
    assert_eq!(answered_late, None);
}

#[test]
fn should_not_count_a_config_lost_in_a_restart_when_only_an_earlier_directive_overran() {
    // given: a verification answered only after its deadline, then a restart before any launch, which
    // orphans the config
    let mut path = then(
        activating(),
        [
            issue(4),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(4),
            }),
            observe(Fact::GuestVerified {
                directive_id: directive(4),
                facts: facts(),
            }),
            AttemptCommand::RecordJitHandle {
                handle_id: handle(),
                registration_ref: event(2),
            },
        ],
    );
    let adopt = AttemptCommand::Adopt {
        inventory_ref: event(3),
    };
    path.push(at(2, Actor::Startup, adopt));
    path.push(at(2, SAGA, request(RetireReason::JitPresumedLeaked)));
    path.push(at(2, SAGA, AttemptCommand::ConfirmRetirement));

    // when
    let events = history(&path);

    // then: retired as leaked, and the verification's unknown outcome is not taken for a launch's
    assert!(matches!(
        events.last(),
        Some(AttemptEvent::AttemptRetired(e)) if e.reason == RetireReason::JitPresumedLeaked
    ));
    assert_eq!(first_failure(&events, false), None);
}

#[test]
fn should_not_count_a_vanish_when_the_attempt_is_quarantined() {
    // given: a launch whose VM was not the recorded one quarantined the attempt, and its VM is
    // then gone; and a guest rejected, whose VM is gone too
    let doubted = then(
        jit_issued(),
        [
            issue(5),
            refused_for(5, RefusalReason::ProofMismatch),
            observe(Fact::VmAbsent),
        ],
    );
    let rejected = then(quarantined(), [observe(Fact::VmAbsent)]);

    // when
    let (held, first) = (counted(&doubted), counted(&rejected));

    // then: only the rejection, which came before the quarantine, counts
    assert!(matches!(
        history(&doubted).last(),
        Some(AttemptEvent::VmVanished(_))
    ));
    assert_eq!(held, None);
    assert_eq!(first, Some((FailureCause::GuestRejected, Stage::Verify)));
}

#[test]
fn should_count_under_the_phases_stage_when_a_vm_vanishes() {
    // given
    let gone = |path: Vec<Step>| then(path, [observe(Fact::VmAbsent)]);
    let paths = [
        (gone(booting()), Stage::Boot),
        (gone(verifying()), Stage::Verify),
        (gone(prepared()), Stage::Verify),
        (gone(listening()), Stage::Activate),
        (gone(busy()), Stage::Activate),
        (gone(retiring()), Stage::Activate),
        (vanished(), Stage::Boot),
    ];

    for (path, stage) in paths {
        // when
        let found = counted(&path);

        // then
        assert_eq!(found, Some((FailureCause::VmVanished, stage)));
    }
}

#[test]
fn should_count_a_rejected_guest_when_its_challenge_fails() {
    // given
    let path = then(
        verifying(),
        [
            issue(3),
            observe(Fact::GuestRejected {
                directive_id: directive(3),
                reason: GuestRejection::ChallengeFailed,
            }),
        ],
    );

    // when
    let found = counted(&path);

    // then
    assert_eq!(found, Some((FailureCause::GuestRejected, Stage::Verify)));
}

#[test]
fn should_count_an_unbound_exit_only_when_no_job_is_known() {
    // given: the runner exited, the grace asked for the retirement, the removal confirmed it
    let path = then(
        finished_without_a_job(),
        [
            request(RetireReason::VmStopped),
            AttemptCommand::ConfirmRetirement,
        ],
    );
    let events = history(&path);

    // when
    let (unknown, known) = (first_failure(&events, false), first_failure(&events, true));

    // then
    assert_eq!(
        unknown,
        Some(PoolFailure {
            at: events.len() - 1,
            cause: FailureCause::UnboundExit,
            stage: Stage::Activate,
        })
    );
    assert_eq!(known, None);
}

#[test]
fn should_count_nothing_when_the_attempt_ended_without_failing() {
    // given
    let confirm = AttemptCommand::ConfirmRetirement;
    let paths = [
        // a VM seen stopped
        then(listening(), [observe(Fact::VmObservedStopped)]),
        // recovery's request for one, an exit read while it waits
        then(
            listening(),
            [request(RetireReason::VmStopped), exit(), confirm.clone()],
        ),
        // a drain of an exited runner
        then(
            listening(),
            [exit(), request(RetireReason::Drain), confirm.clone()],
        ),
        // a short job read within the grace
        then(
            finished_without_a_job(),
            [request(RetireReason::GuestDied), confirm.clone()],
        ),
        then(
            finished_without_a_job(),
            [request(RetireReason::JobDone), confirm],
        ),
        busy(),
    ];

    for path in paths {
        // when
        let found = counted(&path);

        // then
        assert_eq!(found, None);
    }
}

#[test]
fn should_name_only_the_first_failure_when_an_attempt_fails_twice() {
    // given: a VM vanished after its unbound exit retired it, and the job known or not
    let path = then(
        finished_without_a_job(),
        [
            request(RetireReason::VmStopped),
            AttemptCommand::ConfirmRetirement,
            observe(Fact::VmAbsent),
        ],
    );
    let events = history(&path);

    // when
    let (unknown, known) = (first_failure(&events, false), first_failure(&events, true));

    // then: with a job known the exit is no failure, and the vanish is the first
    assert_eq!(unknown.map(|f| f.cause), Some(FailureCause::UnboundExit));
    assert_eq!(known.map(|f| f.cause), Some(FailureCause::VmVanished));
    assert!(unknown.map(|f| f.at) < known.map(|f| f.at));
}

/// `path` with its VM seen stopped under run epoch `epoch`.
fn seen_stopped(mut path: Vec<Step>, epoch: u64) -> Vec<Step> {
    path.push(at(epoch, SAGA, observe_in(epoch, Fact::VmObservedStopped)));
    path
}

/// `path` adopted by run 2.
fn adopted(mut path: Vec<Step>) -> Vec<Step> {
    path.push(at(
        2,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    ));
    path
}

#[test]
fn should_count_a_guest_given_up_once_when_its_attempt_retires() {
    // given: given up at the last question, once with a decline before the silence
    let mut given_up = spent_verification(QUESTIONS);
    given_up.push(give_up(1, 32));
    let gone = then(given_up.clone(), [observe(Fact::VmAbsent)]);
    let mut declined = then(
        verifying(),
        [issue(20), refused_for(20, RefusalReason::SafeMode)],
    );
    declined.extend(spent_verification(QUESTIONS).split_off(verifying().len()));
    declined.push(give_up(1, 32));

    // when
    let (at_once, later) = (
        first_failure(&history(&given_up), false),
        first_failure(&history(&gone), false),
    );

    // then: whatever becomes of its VM is the same failure
    assert_eq!(
        at_once.map(|f| (f.cause, f.stage)),
        Some((FailureCause::StageFailed, Stage::Verify))
    );
    assert_eq!(at_once, later);
    assert!(history(&gone).len() > history(&given_up).len());
    assert_eq!(
        counted(&declined),
        Some((FailureCause::StageFailed, Stage::Verify))
    );
}

#[test]
fn should_count_a_hung_guest_seen_stopped_when_its_time_ran_out_in_the_session() {
    // given: seen stopped after one timeout and after two; asked again, and refused before it began;
    // and stopped with the answer still due
    let once = seen_stopped(spent_verification(1), 1);
    let twice = seen_stopped(spent_verification(2), 1);
    let mut refused = spent_verification(2);
    refused.pop();
    refused.push(saga(refused_for(31, RefusalReason::DeadlineExpired)));
    let refused = seen_stopped(refused, 1);
    let mut due = spent_verification(1);
    due.pop();
    let due = seen_stopped(due, 1);

    // when
    let found = [once, twice, refused].map(|path| counted(&path));

    // then
    assert_eq!(found, [Some((FailureCause::StageFailed, Stage::Verify)); 3]);
    assert_eq!(counted(&due), None);
}

#[test]
fn should_count_nothing_when_no_question_to_the_stopped_guest_began() {
    // given: timed out first, as the refusal comes late: the first question never began, nor did the
    // second; the same with one that ran out before; and with one after, before and after another is asked
    let never_began = |mut path: Vec<Step>, n| {
        path.push(saga(refused_for(n, RefusalReason::DeadlineExpired)));
        path
    };
    let once = never_began(spent_verification(1), 30);
    let after = |path: &[Step]| {
        let further = spent_verification(2).split_off(spent_verification(1).len());
        [path, &further].concat()
    };
    let twice = never_began(after(&once), 31);
    let one_ran_out_before = never_began(spent_verification(2), 31);
    let one_after = after(&once);
    let mut another = one_after.clone();
    another.extend(spent_verification(3).split_off(spent_verification(2).len()));

    // when
    let found = [once, twice, one_ran_out_before, one_after, another]
        .map(|path| counted(&seen_stopped(path, 1)));

    // then: what ran out while the outcome was unknown already is proven by the question after it
    let hung = Some((FailureCause::StageFailed, Stage::Verify));
    assert_eq!(found, [None, None, hung, None, hung]);
}

#[test]
fn should_count_a_hung_guest_seen_stopped_when_its_folder_was_away_before() {
    // given: a question whose folder was away, asked again; the next began, and its answer is still due or
    // its time ran out
    let mut asked = spent_verification(1);
    asked.pop();
    asked.push(saga(observe(Fact::NotBegun {
        directive_id: directive(30),
    })));
    let further = spent_verification(2).split_off(spent_verification(1).len());
    let ran_out = seen_stopped([asked.as_slice(), &further].concat(), 1);
    let due = seen_stopped(
        [asked.as_slice(), &further[..further.len() - 1]].concat(),
        1,
    );

    // when
    let found = [due, ran_out].map(|path| counted(&path));

    // then: its own end is recorded, so it needs no question after it
    assert_eq!(
        found,
        [None, Some((FailureCause::StageFailed, Stage::Verify))]
    );
}

#[test]
fn should_count_nothing_when_a_restart_explains_the_silence_and_the_stop() {
    // given: a question cut off by a restart, and one that had run out before it; then the first asked
    // again in the new session, and the one after that
    let mut waiting = spent_verification(1);
    waiting.pop();
    let cut_off = seen_stopped(adopted(waiting.clone()), 2);
    let ran_out_before = seen_stopped(adopted(spent_verification(1)), 2);
    let question = |n: u128, at_ms: u64| {
        let step = |body| {
            let mut step = give_up(2, n);
            step.issued_at = Millis::new(at_ms);
            step.body = body;
            step
        };
        let deadline = Deadline::at(Millis::new(at_ms + 60_000));
        [
            step(AttemptCommand::AskAgain {
                unanswered: directive(n - 1),
                directive_id: directive(n),
                deadline,
            }),
            step(AttemptCommand::RecordDirectiveSent {
                directive_id: directive(n),
                deadline,
            }),
        ]
    };
    let mut asked = adopted(waiting);
    asked.extend(question(31, 60_000));
    let first = seen_stopped(asked.clone(), 2);
    asked.extend(question(32, 120_000));
    let second = seen_stopped(asked, 2);

    // when
    let found = [&cut_off, &ran_out_before, &first, &second].map(|path| counted(path));

    // then: only the second question of the new session proves that its first ran out
    let hung = Some((FailureCause::StageFailed, Stage::Verify));
    assert_eq!(found, [None, None, None, hung]);
    for path in [&cut_off, &first] {
        assert!(matches!(
            history(path).last(),
            Some(AttemptEvent::AttemptRetired(e)) if e.reason == RetireReason::VmStopped
        ));
    }
}
