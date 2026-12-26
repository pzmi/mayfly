//! An effect that did not begin costs no try (CP-35), through the aggregate's public API.

use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, AttemptRejection, AttemptState, DirectiveTag, Fact, Outcome,
    Phase, QuarantineReason, RefusalReason, RetireReason, SagaStep, Stage, held_until, next_step,
    takes_retirement,
};
use mayfly_domain::Millis;

use crate::support::{
    LONG_OVER, SAGA, Step, apply, at, backoff_holding_registration, booting, directive, instance,
    issue, jit_issued, observe, observe_in, reach, retiring, saga, started, stopped, then, timed,
    verifying,
};

const MINUTE: u64 = 60_000;

fn go(state: &AttemptState, step: Step) -> (AttemptState, Vec<AttemptEvent>) {
    apply(state, step).unwrap_or_else(|r| panic!("{r:?}"))
}

fn at_ms(ms: u64, body: AttemptCommand) -> Step {
    timed(1, ms, body)
}

fn unseen(n: u128) -> AttemptCommand {
    observe(Fact::NotBegun {
        directive_id: directive(n),
    })
}

fn listed(running: bool) -> AttemptCommand {
    observe(Fact::VmPresent {
        instance_id: instance(),
        running,
    })
}

fn failed(n: u128) -> AttemptCommand {
    observe(Fact::DirectiveRefused {
        directive_id: directive(n),
        reason: RefusalReason::EffectFailed,
    })
}

/// `state` after directive `n` was issued, not begun at `ms`, and settled by `listing`.
fn hang(state: &AttemptState, n: u128, ms: u64, listing: AttemptCommand) -> AttemptState {
    [issue(n), unseen(n), listing]
        .into_iter()
        .fold(state.clone(), |s, body| go(&s, at_ms(ms, body)).0)
}

#[test]
fn should_cost_a_cleanup_no_try_when_its_home_was_never_seen() {
    // given: a VM to delete, whose Tart folder cannot be seen twenty times
    let (cleanup, _) = reach(&stopped());

    // when
    let hung = (0..20).fold(cleanup, |s, n| hang(&s, 40 + n, 1_000, listed(false)));
    let (once, _) = [issue(70), failed(70)]
        .into_iter()
        .fold((hung.clone(), Vec::new()), |(s, _), body| {
            go(&s, saga(body))
        });
    let again = hang(&once, 71, 1_000, listed(false));
    let (twice, _) = [issue(72), failed(72)]
        .into_iter()
        .fold((again.clone(), Vec::new()), |(s, _), body| {
            go(&s, saga(body))
        });

    // then: still in cleanup; only the two deletes that failed count, hangs between them or not
    assert_eq!((hung.phase, hung.tries), (Phase::Deleting, 0));
    assert_eq!((again.phase, again.tries), (Phase::Deleting, 1));
    assert!(matches!(
        twice.phase,
        Phase::Quarantined {
            reason: QuarantineReason::DeleteRefusedRepeatedly,
            ..
        }
    ));
}

#[test]
fn should_stay_unknown_until_a_listing_when_a_directive_never_began() {
    // given
    let (sent, _) = reach(&then(stopped(), [issue(8)]));

    // when: it never began, and says so twice; or first its answer was lost
    let (told, events) = go(&sent, saga(unseen(8)));
    let (twice, repeated) = go(&told, saga(unseen(8)));
    let lost = observe(Fact::OutcomeUnknown {
        directive_id: directive(8),
    });
    let (late, _) = go(&go(&sent, saga(lost.clone())).0, saga(unseen(8)));
    let (settled, _) = go(&late, saga(listed(false)));
    let (weaker, silence) = go(&told, saga(lost));

    // then: its outcome waits for the listing (I10), nothing is issued before, and what is proven stays
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(e)] if e.not_begun
    ));
    assert!(matches!(
        told.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
    assert_eq!((next_step(&told), told.tries), (SagaStep::Idle, 1));
    assert_eq!((repeated, &twice), (Vec::new(), &told));
    assert_eq!((silence, &weaker), (Vec::new(), &told));
    assert_eq!((settled.pending, settled.tries), (None, 0));
}

#[test]
fn should_spend_the_try_when_nobody_says_that_the_effect_never_began() {
    // given: a delete whose outcome is unknown, by a data plane that proves nothing
    let path = then(
        stopped(),
        [
            issue(8),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(8),
            }),
        ],
    );

    // when
    let (settled, _) = reach(&then(path.clone(), [listed(false)]));
    let (spent, _) = reach(&then(
        path,
        [
            listed(false),
            issue(9),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(9),
            }),
            listed(false),
        ],
    ));

    // then
    assert_eq!((settled.phase, settled.tries), (Phase::Deleting, 1));
    assert!(matches!(spent.phase, Phase::Quarantined { .. }));
    assert_eq!(settled.stalled, None);
}

#[test]
fn should_fail_no_stage_when_its_home_was_never_seen() {
    // given
    let (reserved, _) = reach(&started());
    let (cloned, _) = reach(&booting());

    // when
    let absent = observe(Fact::VmAbsent);
    let clone = (0..5).fold(reserved, |s, n| hang(&s, 40 + n, 1_000, absent.clone()));
    let boot = (0..5).fold(cloned, |s, n| hang(&s, 40 + n, 1_000, listed(false)));
    let (gone, _) = go(
        &boot,
        saga(AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        }),
    );

    // then: the stage waits with its budget whole, and the end of the attempt goes first
    assert_eq!(
        (clone.phase, clone.tries),
        (
            Phase::Backoff {
                stage: Stage::Clone,
                n: 0
            },
            0
        )
    );
    assert_eq!(
        (boot.phase, boot.tries),
        (
            Phase::Backoff {
                stage: Stage::Boot,
                n: 0
            },
            0
        )
    );
    assert_eq!(gone.phase, Phase::Retiring);
    assert!(matches!(next_step(&boot), SagaStep::IssueAt { .. }));
    assert!(matches!(next_step(&gone), SagaStep::Issue(..)));
}

#[test]
fn should_ask_a_verification_again_without_a_try_when_its_home_was_never_seen() {
    // given: a verification sent
    let sent = AttemptCommand::RecordDirectiveSent {
        directive_id: directive(3),
        deadline: mayfly_domain::Deadline::at(Millis::new(MINUTE)),
    };
    let (asked, _) = reach(&then(verifying(), [issue(3), sent]));

    // when
    let (told, _) = go(&asked, saga(unseen(3)));
    let (again, _) = go(
        &told,
        at_ms(
            LONG_OVER,
            AttemptCommand::AskAgain {
                unanswered: directive(3),
                directive_id: directive(4),
                deadline: mayfly_domain::Deadline::at(Millis::new(LONG_OVER + MINUTE)),
            },
        ),
    );

    // then: no question was asked of the guest, and the row says what it waits for, not when to ask
    let questions = |s: &AttemptState| {
        s.pending
            .as_ref()
            .map(mayfly_control_domain::attempt::questions)
    };
    assert_eq!((questions(&told), questions(&again)), (Some(0), Some(0)));
    assert_eq!((told.tries, again.tries), (1, 1));
    assert_eq!(
        told.stalled.map(|row| row.tag),
        Some(DirectiveTag::VerifyGuest)
    );
    assert_eq!(again.stalled, told.stalled);
    assert_eq!(held_until(&again, DirectiveTag::VerifyGuest), None);
}

#[test]
fn should_prove_nothing_when_a_launch_is_said_not_to_have_begun() {
    // given
    let (launching, _) = reach(&then(jit_issued(), [issue(5)]));

    // when
    let (_, events) = go(&launching, saga(unseen(5)));

    // then
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(e)] if !e.not_begun
    ));
}

#[test]
fn should_thin_out_the_retries_when_nothing_ever_begins() {
    // given: a delete that hangs at every look, listed again 30 seconds later each time
    let (mut state, _) = reach(&stopped());
    let (mut now, mut issued) = (0, Vec::new());

    // when: for two hours it is issued as soon as the saga may
    for n in 0.. {
        now = match next_step(&state) {
            SagaStep::IssueAt { until, .. } => now.max(until.get()),
            SagaStep::Issue(..) => now,
            other => panic!("{other:?}"),
        };
        if now > 120 * MINUTE {
            break;
        }
        issued.push(now / 1_000);
        state = hang(&state, 100 + n, now, listed(false));
        now += 30_000;
    }

    // then: again with the first listing, then at P19's pace counted from the first of them
    assert_eq!(
        issued,
        [
            0, 30, 120, 240, 480, 960, 1_860, 2_760, 3_660, 4_560, 5_460, 6_360
        ]
    );
}

#[test]
fn should_start_the_pace_afresh_when_an_effect_began_between() {
    // given: two deletes that never began, so the third is held
    let (cleanup, _) = reach(&stopped());
    let held = hang(
        &hang(&cleanup, 40, 0, listed(false)),
        41,
        1_000,
        listed(false),
    );

    // when: the next one began and failed; or a restart adopts the attempt
    let (failed_once, _) = [issue(42), failed(42)]
        .into_iter()
        .fold((held.clone(), Vec::new()), |(s, _), body| {
            go(&s, saga(body))
        });
    let (adopted, _) = go(
        &held,
        at(
            2,
            mayfly_control_domain::Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: crate::support::event(3),
            },
        ),
    );

    // then
    let until = held_until(&held, DirectiveTag::DeleteVm);
    assert_eq!(until, Some((directive(41), Millis::new(2 * MINUTE))));
    assert_eq!(held_until(&failed_once, DirectiveTag::DeleteVm), None);
    assert_eq!(held_until(&adopted, DirectiveTag::DeleteVm), until);
    assert_eq!(held_until(&held, DirectiveTag::StopVm), None);
}

#[test]
fn should_mark_the_pending_directive_older_when_the_attempt_is_adopted() {
    // given
    let (sent, _) = reach(&then(stopped(), [issue(8)]));
    let adopt = |epoch| {
        at(
            epoch,
            mayfly_control_domain::Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: crate::support::event(3),
            },
        )
    };

    // when
    let (adopted, _) = go(&sent, adopt(2));

    // then: an earlier session may have begun it, so the relay will not say where it was issued
    assert_eq!(sent.pending.map(|p| p.older), Some(false));
    assert_eq!(adopted.pending.map(|p| p.older), Some(true));
}

/// A verification asked and recorded sent, whose folder could not be seen.
fn verification_unseen(path: &[Step]) -> AttemptState {
    let sent = AttemptCommand::RecordDirectiveSent {
        directive_id: directive(3),
        deadline: mayfly_domain::Deadline::at(Millis::new(MINUTE)),
    };
    reach(&then(path.to_vec(), [issue(3), sent, unseen(3)])).0
}

fn drain() -> AttemptCommand {
    AttemptCommand::RequestRetirement {
        reason: RetireReason::Drain,
    }
}

fn adopt(epoch: u64) -> Step {
    at(
        epoch,
        mayfly_control_domain::Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: crate::support::event(3),
        },
    )
}

#[test]
fn should_retire_at_once_when_no_question_ever_began() {
    // given: a verification whose folder is away, before and after a restart; and one that began before
    let waiting = verification_unseen(&verifying());
    let (restarted, _) = go(&waiting, adopt(2));
    let (began, _) = reach(&then(
        verifying(),
        [
            issue(3),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(3),
            }),
        ],
    ));

    // when
    let (retired, events) = go(&waiting, saga(drain()));
    let (after, _) = go(&restarted, at(2, SAGA, drain()));

    // then: nothing says how the guest is; one that was asked is waited for as before (ADR 0025)
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::AttemptRetired(e)] if e.reason == RetireReason::Drain
    ));
    assert_eq!(
        (retired.phase, after.phase),
        (Phase::Retiring, Phase::Retiring)
    );
    assert_eq!(
        [&waiting, &restarted, &began].map(takes_retirement),
        [true, true, false]
    );
    assert_eq!(
        apply(&began, saga(drain())).err(),
        Some(AttemptRejection::OutcomeUnknown)
    );
}

#[test]
fn should_wait_for_the_removal_when_the_attempt_never_asked_holds_a_registration() {
    // given: a restart orphaned the config, and the fresh verification's folder is away
    let mut path = backoff_holding_registration();
    path.push(at(2, SAGA, issue(8)));
    path.push(at(
        2,
        SAGA,
        observe_in(
            2,
            Fact::NotBegun {
                directive_id: directive(8),
            },
        ),
    ));
    let (waiting, _) = reach(&path);
    let before = reach(&backoff_holding_registration()).0.tries;

    // when
    let (asked, events) = go(&waiting, at(2, SAGA, drain()));
    let (gone, _) = go(&asked, at(2, SAGA, AttemptCommand::ConfirmRetirement));

    // then: the stage's count leaves out what never began
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::AttemptBackedOff(b),
            AttemptEvent::RetirementRequested(r)
        ] if (b.stage, b.n) == (Stage::Activate, before) && r.reason == RetireReason::Drain
    ));
    assert_eq!((next_step(&asked), asked.pending), (SagaStep::Idle, None));
    assert_eq!(gone.phase, Phase::Retiring);
}

#[test]
fn should_go_on_waiting_when_only_a_listing_came_between() {
    // given: a clone whose folder was away
    let (reserved, _) = reach(&started());
    let absent = observe(Fact::VmAbsent);

    // when: a listing gives its try back; the next one is away too; then one that began and failed
    let listed_once = hang(&reserved, 40, 1_000, absent.clone());
    let (issued, _) = go(&listed_once, at_ms(2_000, issue(41)));
    let again = hang(&listed_once, 42, 3_000, absent);
    let (began, _) = go(&issued, saga(failed(41)));

    // then
    let since = |s: &AttemptState| s.stalled.map(|row| row.since);
    let first = Some(Millis::new(1_000));
    assert_eq!([&listed_once, &issued, &again].map(since), [first; 3]);
    assert_eq!(since(&began), None);
}

#[test]
fn should_count_the_question_when_a_restart_sends_it_again() {
    // given: a verification answered before it was recorded sent, and a restart after that
    let (told, _) = reach(&then(verifying(), [issue(3), unseen(3)]));
    let (restarted, _) = go(&told, adopt(2));

    // when: the next run sends it again
    let (sent, _) = go(
        &restarted,
        at(
            2,
            SAGA,
            AttemptCommand::RecordDirectiveSent {
                directive_id: directive(3),
                deadline: mayfly_domain::Deadline::at(Millis::new(MINUTE)),
            },
        ),
    );

    // then: it is really asked now, so it counts, and the attempt waits for its answer
    let questions = |s: &AttemptState| {
        s.pending
            .as_ref()
            .map(mayfly_control_domain::attempt::questions)
    };
    assert_eq!((questions(&told), questions(&sent)), (Some(0), Some(1)));
    assert_eq!(
        (takes_retirement(&told), takes_retirement(&sent)),
        (true, false)
    );
}

#[test]
fn should_name_the_folder_only_when_the_directive_never_began() {
    // given: each kind of directive in flight, or its outcome unknown already
    let paths = [
        then(started(), [issue(8)]),
        then(booting(), [issue(8)]),
        then(verifying(), [issue(8)]),
        then(jit_issued(), [issue(8)]),
        then(stopped(), [issue(8)]),
    ];
    let lost = observe(Fact::OutcomeUnknown {
        directive_id: directive(8),
    });

    // when: every answer that says something of its beginning
    let told: Vec<_> = paths
        .into_iter()
        .flat_map(|path| {
            let (sent, _) = reach(&path);
            let (unknown, _) = go(&sent, saga(lost.clone()));
            [&sent, &unknown]
                .map(|state| [unseen(8), lost.clone()].map(|body| go(state, saga(body)).1))
                .concat()
                .concat()
        })
        .filter_map(|event| match event {
            AttemptEvent::DirectiveOutcomeUnknown(e) => Some((e.not_begun, e.folder_unseen)),
            _ => None,
        })
        .collect();

    // then
    assert!(told.contains(&(true, true)), "{told:?}");
    assert!(told.contains(&(false, false)), "{told:?}");
    assert!(
        told.iter().all(|(not_begun, unseen)| not_begun == unseen),
        "{told:?}"
    );
}

#[test]
fn should_name_no_folder_when_a_question_was_refused_for_another_reason() {
    // given: a verification whose time ran out, then refused as too late
    let (silent, _) = reach(&then(
        verifying(),
        [
            issue(3),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(3),
            }),
        ],
    ));

    // when
    let (refused, events) = go(
        &silent,
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(3),
            reason: RefusalReason::DeadlineExpired,
        })),
    );

    // then
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(e)] if e.not_begun && !e.folder_unseen
    ));
    assert_eq!(refused.stalled, None);
}

/// `state`, whose verification nobody answered, asks again as directive `n`, which is recorded sent.
fn asked_again(state: &AttemptState, unanswered: u128, n: u128) -> AttemptState {
    let deadline = mayfly_domain::Deadline::at(Millis::new(LONG_OVER + MINUTE));
    let ask = AttemptCommand::AskAgain {
        unanswered: directive(unanswered),
        directive_id: directive(n),
        deadline,
    };
    let sent = AttemptCommand::RecordDirectiveSent {
        directive_id: directive(n),
        deadline,
    };
    [ask, sent]
        .into_iter()
        .fold(state.clone(), |s, body| go(&s, at_ms(LONG_OVER, body)).0)
}

#[test]
fn should_wait_for_the_folder_no_longer_when_a_later_question_began() {
    // given: a verification whose folder was away, asked again
    let waiting = verification_unseen(&verifying());
    let again = asked_again(&waiting, 3, 4);
    let past = LONG_OVER + 2 * MINUTE;
    let lost = observe(Fact::OutcomeUnknown {
        directive_id: directive(4),
    });
    let timeout = AttemptCommand::RecordDirectiveTimeout {
        directive_id: directive(4),
    };

    // when: it began and the guest is silent, as the data plane says or as its time says; its time is
    // not over; or its folder was away too, and the same data plane says no more of it
    let [answered, ran_out, early, unseen_too, repeated] = [
        vec![(past, lost.clone())],
        vec![(past, timeout.clone())],
        vec![(LONG_OVER, timeout)],
        vec![(past, unseen(4))],
        vec![(past, unseen(4)), (past, lost)],
    ]
    .map(|steps| {
        steps
            .into_iter()
            .fold(again.clone(), |s, (ms, body)| go(&s, at_ms(ms, body)).0)
    });

    // then: unknown since the first question, as before
    let waits = |s: &AttemptState| s.stalled.is_some();
    assert_eq!([&answered, &ran_out].map(waits), [false; 2]);
    assert_eq!(
        [&again, &early, &unseen_too, &repeated].map(waits),
        [true; 4]
    );
    let since = |s: &AttemptState| s.pending.map(|p| (p.outcome, p.not_begun));
    let unknown = waiting.pending.map(|p| p.outcome);
    assert_eq!(since(&answered), unknown.map(|outcome| (outcome, false)));
    assert_eq!(since(&ran_out), since(&answered));
}

#[test]
fn should_show_no_folder_when_a_listing_shows_the_effect_done_after_all() {
    // given: a clone and a stop said to have begun nothing
    let (clone, _) = reach(&then(started(), [issue(8), unseen(8)]));
    let exported = observe(Fact::DiagnosticsExported {
        directive_id: directive(6),
        bytes: 1,
        sha256: [7; 32],
    });
    let (stop, _) = reach(&then(retiring(), [issue(6), exported, issue(8), unseen(8)]));

    // when: the listing shows the VM, and the VM stopped
    let (cloned, _) = go(&clone, saga(listed(false)));
    let (halted, _) = go(&stop, saga(listed(false)));

    // then
    let done = |s: &AttemptState| (s.pending, s.stalled);
    assert!(clone.stalled.is_some() && stop.stalled.is_some());
    assert_eq!([&cloned, &halted].map(done), [(None, None); 2]);
}

#[test]
fn should_believe_no_answer_of_an_earlier_sessions_effect_when_it_is_said_not_to_have_begun() {
    // given: a delete an earlier session may have begun
    let (issued, _) = reach(&then(stopped(), [issue(8)]));
    let (adopted, _) = go(&issued, adopt(2));

    // when
    let (told, _) = go(
        &adopted,
        at(
            2,
            SAGA,
            observe_in(
                2,
                Fact::NotBegun {
                    directive_id: directive(8),
                },
            ),
        ),
    );
    let (listed_after, _) = go(
        &told,
        at(
            2,
            SAGA,
            observe_in(
                2,
                Fact::VmPresent {
                    instance_id: instance(),
                    running: false,
                },
            ),
        ),
    );

    // then: its try stays spent
    assert_eq!(told.pending.map(|p| p.not_begun), Some(false));
    assert_eq!((told.stalled, listed_after.tries), (None, 1));
}
