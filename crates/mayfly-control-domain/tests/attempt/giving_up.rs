//! Giving up a guest that answers no verification (CP-17; owner, 2026-12-25), through the
//! aggregate's public API.

use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, AttemptRejection, AttemptState, DirectiveKind, Fact, Outcome,
    Phase, QUESTIONS, RefusalReason, RetireReason, SagaStep, Stage, never_began, next_step,
    questions,
};
use mayfly_domain::{Deadline, Millis};

use crate::support::{
    LONG_OVER, SAGA, Step, apply, at, backoff_holding_registration, cloning, directive, facts,
    give_up, issue, observe, prepared, reach, saga, silent, spent_verification, then,
};

fn go(state: &AttemptState, step: Step) -> (AttemptState, Vec<AttemptEvent>) {
    apply(state, step).unwrap_or_else(|r| panic!("{r:?}"))
}

fn asked(state: &AttemptState) -> Option<u32> {
    state.pending.as_ref().map(questions)
}

#[test]
fn should_count_only_the_questions_that_began_when_a_guest_never_answers() {
    // given: two questions unanswered, and a third the data plane has just been sent
    let mut path = spent_verification(3);
    path.pop();
    let (sent, _) = reach(&path);
    let (first, _) = reach(&spent_verification(1));
    let refuse = || {
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(32),
            reason: RefusalReason::DeadlineExpired,
        }))
    };

    // when: it says that the third never began, and says so twice
    let (refused, events) = go(&sent, refuse());
    let (twice, repeated) = go(&refused, refuse());
    let mut again = give_up(1, 32);
    again.body = AttemptCommand::AskAgain {
        unanswered: directive(32),
        directive_id: directive(33),
        deadline: Deadline::at(Millis::new(LONG_OVER + 60_000)),
    };
    let (asked_on, _) = go(&refused, again);

    // then: asked and sent counts, one that never began does not, and how it ended is unknown as before
    assert_eq!(asked(&first), Some(1));
    assert_eq!(asked(&sent), Some(3));
    assert_eq!(asked(&refused), Some(2));
    let unbegun = [&sent, &refused, &asked_on].map(|s| s.pending.as_ref().map(never_began));
    assert_eq!(unbegun, [Some(0), Some(1), Some(1)]);
    assert_eq!(asked(&asked_on), Some(2));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(e)] if e.not_begun
    ));
    assert_eq!((repeated, &twice), (Vec::new(), &refused));
    assert_eq!(
        refused.pending.map(|p| p.outcome),
        sent.pending.map(|p| p.outcome)
    );
    assert_eq!(
        apply(&refused, give_up(1, 32)).err(),
        Some(AttemptRejection::QuestionsLeft)
    );
}

#[test]
fn should_not_count_a_question_that_never_began_when_it_is_recorded_sent_afterwards() {
    // given: a second question, whose refusal overtakes the record that it was sent
    let (once, _) = reach(&spent_verification(1));
    let mut again = give_up(1, 30);
    again.body = AttemptCommand::AskAgain {
        unanswered: directive(30),
        directive_id: directive(31),
        deadline: Deadline::at(Millis::new(LONG_OVER + 60_000)),
    };
    let (unsent, _) = go(&once, again);
    let (refused, _) = go(
        &unsent,
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(31),
            reason: RefusalReason::DeadlineExpired,
        })),
    );

    // when
    let (sent, _) = go(
        &refused,
        saga(AttemptCommand::RecordDirectiveSent {
            directive_id: directive(31),
            deadline: Deadline::at(Millis::new(LONG_OVER + 60_000)),
        }),
    );

    // then
    assert_eq!(sent.pending.map(|p| p.sent), Some(true));
    assert_eq!([&unsent, &refused, &sent].map(asked), [Some(1); 3]);
    assert_eq!(sent.pending.as_ref().map(never_began), Some(1));
}

#[test]
fn should_retire_without_an_outcome_when_the_last_question_went_unanswered() {
    // given
    let (silent, _) = reach(&spent_verification(QUESTIONS));

    // when
    let (given_up, events) = go(&silent, give_up(1, 32));
    let late = [
        Fact::GuestVerified {
            directive_id: directive(32),
            facts: facts(),
        },
        Fact::DirectiveRefused {
            directive_id: directive(32),
            reason: RefusalReason::EffectFailed,
        },
    ]
    .map(|fact| go(&given_up, saga(observe(fact))));

    // then: it retires, and no event says how the verification ended; the VM is stopped and deleted
    // like any other, and a late answer changes nothing
    assert!(matches!(
        silent.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::VerificationGivenUp(e),
            AttemptEvent::AttemptRetired(retired),
        ] if e.questions == QUESTIONS
            && e.directive_id == directive(32)
            && retired.reason == RetireReason::StageFailed
    ));
    assert_eq!((given_up.phase, given_up.pending), (Phase::Retiring, None));
    assert!(matches!(
        next_step(&given_up),
        SagaStep::Issue(DirectiveKind::ExportDiagnostics | DirectiveKind::StopVm { .. })
    ));
    for (state, events) in late {
        assert_eq!(state, given_up);
        assert!(
            events
                .iter()
                .all(|e| matches!(e, AttemptEvent::StaleObservationIgnored(_)))
        );
    }
}

#[test]
fn should_wait_for_the_removal_when_the_attempt_given_up_holds_a_registration() {
    // given: a restart orphaned the config; verified afresh, the guest answers nothing
    let (silent, _) = reach(&silent(backoff_holding_registration(), 2, QUESTIONS));

    // when
    let (given_up, events) = go(&silent, give_up(2, 32));
    let launch = apply(
        &given_up,
        at(
            2,
            SAGA,
            AttemptCommand::RecordJitHandle {
                handle_id: crate::support::handle(),
                registration_ref: crate::support::event(9),
            },
        ),
    );
    let (removed, _) = go(&given_up, at(2, SAGA, AttemptCommand::ConfirmRetirement));

    // then: nothing is launched meanwhile, and GitHub's answer retires it
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::VerificationGivenUp(_),
            AttemptEvent::AttemptBackedOff(backed_off),
            AttemptEvent::RetirementRequested(requested),
        ] if requested.reason == RetireReason::StageFailed
            && backed_off.stage == Stage::Activate
            && backed_off.n == silent.tries
    ));
    assert!(launch.is_err());
    assert!(!matches!(next_step(&given_up), SagaStep::Issue(_)));
    assert_eq!(removed.phase, Phase::Retiring);
}

#[test]
fn should_refuse_to_give_up_when_anything_else_than_a_spent_verification_is_pending() {
    // given: questions left; the last one not sent, and its answer still due; another directive; and
    // an export asked as often
    let few = reach(&spent_verification(QUESTIONS - 1)).0;
    let spent = reach(&spent_verification(QUESTIONS)).0;
    let mut unsent = spent_verification(QUESTIONS);
    unsent.truncate(unsent.len() - 2);
    let mut due = spent_verification(QUESTIONS);
    due.pop();
    let mut early = give_up(1, 32);
    early.issued_at = Millis::new(179_999);
    let sent = |n| AttemptCommand::RecordDirectiveSent {
        directive_id: directive(n),
        deadline: Deadline::at(Millis::new(60_000)),
    };
    let mut clone = then(cloning(), [sent(1)]);
    let mut timeout = give_up(1, 1);
    timeout.body = AttemptCommand::RecordDirectiveTimeout {
        directive_id: directive(1),
    };
    clone.push(timeout);
    let retiring = AttemptCommand::RequestRetirement {
        reason: RetireReason::Drain,
    };
    let export = silent(then(prepared(), [retiring]), 1, QUESTIONS);

    // when
    let refused = [
        apply(&few, give_up(1, 31)),
        apply(&reach(&unsent).0, give_up(1, 32)),
        apply(&reach(&due).0, early),
        apply(&reach(&clone).0, give_up(1, 1)),
        apply(&reach(&export).0, give_up(1, 32)),
        apply(&spent, give_up(1, 31)),
        apply(&spent, give_up(2, 32)),
    ]
    .map(Result::err);
    let mut again = give_up(1, 32);
    again.body = AttemptCommand::AskAgain {
        unanswered: directive(32),
        directive_id: directive(33),
        deadline: Deadline::at(Millis::new(LONG_OVER + 60_000)),
    };
    let fourth = apply(&spent, again).err();

    // then
    assert_eq!(
        refused,
        [
            Some(AttemptRejection::QuestionsLeft),
            Some(AttemptRejection::DirectiveNotSent),
            Some(AttemptRejection::DeadlineNotReached),
            Some(AttemptRejection::OutcomeUnknown),
            Some(AttemptRejection::OutcomeUnknown),
            Some(AttemptRejection::DirectiveNotPending),
            Some(AttemptRejection::NotAdopted),
        ]
    );
    // the verification has had its last question, the export has none
    assert_eq!(fourth, Some(AttemptRejection::QuestionsSpent));
    assert!(apply(&spent, saga(issue(33))).is_err());
}
