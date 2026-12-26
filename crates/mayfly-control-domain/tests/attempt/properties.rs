//! The invariants of `formal/lifecycle.qnt`, asserted on the Rust aggregate over every
//! accepted transition two stimuli deep from every matrix state: a check of the code, where the
//! model's invariants check the model.

use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, AttemptState, DirectiveKind, DirectiveTag, Jit, Outcome, Phase,
    QUESTIONS, RetireReason, questions, read_of,
};

use super::support::{apply, matrix_states, stimuli};

/// Why the transition `before --stimulus--> after` breaks an invariant, if it does.
fn broken(
    before: &AttemptState,
    stimulus: &AttemptCommand,
    events: &[AttemptEvent],
    after: &AttemptState,
) -> Option<&'static str> {
    let was_unknown = matches!(
        before.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    );
    let is_unknown = matches!(
        after.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    );
    let observed = matches!(stimulus, AttemptCommand::RecordObservation(..));
    let issued: Vec<&DirectiveKind> = events
        .iter()
        .filter_map(|e| match e {
            AttemptEvent::DirectiveIssued(issued) => Some(&issued.kind),
            _ => None,
        })
        .collect();
    let minted = events
        .iter()
        .any(|e| matches!(e, AttemptEvent::JitHandleIssued(..)));
    let bound = events
        .iter()
        .any(|e| matches!(e, AttemptEvent::JobBound(..)));
    let served = matches!(
        before.phase,
        Phase::Listening | Phase::Busy | Phase::Finished
    );
    // giving a verification up says nothing of how it ended (CP-17)
    let given_up = events
        .iter()
        .any(|e| matches!(e, AttemptEvent::VerificationGivenUp(..)));
    // nor does giving the whole attempt up with its folder (OPS-01C)
    let abandoned = events
        .iter()
        .any(|e| matches!(e, AttemptEvent::AttemptAbandoned(..)));
    // a verification no question of which ever began has no outcome to wait for (CP-35)
    let unasked = matches!(stimulus, AttemptCommand::RequestRetirement { .. })
        && before.pending.is_some_and(|p| {
            p.tag == DirectiveTag::VerifyGuest && p.not_begun && questions(&p) == 0
        });
    if was_unknown && !is_unknown && !observed && !given_up && !abandoned && !unasked {
        return Some("I10: Unknown left without an observation");
    }
    // the one exception: a read nobody answered, asked again as the same read (CP-17)
    let asked_again = before.pending.is_some_and(|p| {
        let read = read_of(p.tag);
        was_unknown
            && p.sent
            && is_unknown
            && read.is_some()
            && issued.first() == read.as_ref().as_ref()
    });
    if !issued.is_empty() && before.pending.is_some() && !asked_again {
        return Some("I13: a directive issued while another is pending");
    }
    if minted && !(before.grant_ref.is_some() && before.fresh_verification) {
        return Some("I22: a JIT handle without a grant and a fresh verification");
    }
    if issued
        .iter()
        .any(|k| matches!(k, DirectiveKind::LaunchRunner { .. }))
        && !matches!(before.jit, Jit::Issued(..))
    {
        return Some("I22: a launch of a handle that is not freshly issued");
    }
    if bound && !matches!(before.jit, Jit::Taken(..)) {
        return Some("I22: a job bound to a runner whose JIT is presumed leaked");
    }
    if given_up
        && !before.pending.is_some_and(|p| {
            was_unknown && p.tag == DirectiveTag::VerifyGuest && questions(&p) >= QUESTIONS
        })
    {
        return Some("givenUpOnlyUnanswered: given up with questions left, or no verification");
    }
    if bound && before.job_binding.is_some() {
        return Some("I14: a second job");
    }
    if served && after.phase == Phase::Prepared {
        return Some("busyNeverWarm: back to Prepared");
    }
    if before.identity.is_some() && after.identity != before.identity {
        return Some("retryKeepsNameAndGeneration: the identity changed");
    }
    // I21 (KER-04G): a runner of the registration may be registered in the VM (a launch was
    // answered or is of unknown outcome) and was not seen exiting: retiring the running VM
    // (which commits to its stop) waits for the deregistration's `ConfirmRetirement`
    let retired = events
        .iter()
        .any(|e| matches!(e, AttemptEvent::AttemptRetired(..)));
    let runner_may_live = matches!(before.jit, Jit::Taken(..))
        || (matches!(before.jit, Jit::Orphaned(..))
            && !matches!(
                before.pending.map(|p| p.tag),
                Some(DirectiveTag::LaunchRunner)
            ));
    if retired
        && runner_may_live
        && !before.runner_exited
        && after.vm_running
        && !matches!(before.phase, Phase::Quarantined { .. })
        && !matches!(stimulus, AttemptCommand::ConfirmRetirement)
    {
        return Some("I21: retired before the deregistration answered");
    }
    // GH-12: a busy attempt's retirement waits only on the policy's word that its job is over
    let job_done = matches!(
        stimulus,
        AttemptCommand::RequestRetirement {
            reason: RetireReason::JobDone
        }
    );
    if before.phase == Phase::Busy
        && before.retirement_requested.is_none()
        && after.phase == Phase::Busy
        && after.retirement_requested.is_some()
        && !job_done
    {
        return Some("busyRetiredOnlyOnceJobOver: a busy attempt retired with its job live");
    }
    if retired
        && before.phase == Phase::Finished
        && before.job_binding.is_none()
        && after.vm_running
        && !matches!(stimulus, AttemptCommand::ConfirmRetirement)
    {
        return Some("exitWithoutJobDeregisteredFirst: retired before the removal answered");
    }
    if matches!(before.phase, Phase::Quarantined { .. })
        && issued
            .iter()
            .any(|k| matches!(k, DirectiveKind::DeleteVm { .. }))
    {
        return Some("quarantineNeverAutoDeleted: a delete while quarantined");
    }
    None
}

#[test]
fn should_keep_the_lifecycle_invariants_when_any_two_stimuli_are_accepted() {
    // given
    let starts = matrix_states();
    let mut checked = 0;
    let mut failures = Vec::new();
    // when
    for (name, start) in &starts {
        for (first, step) in stimuli(start) {
            let body = step.body.clone();
            let Ok((middle, events)) = apply(start, step) else {
                continue;
            };
            checked += 1;
            if let Some(why) = broken(start, &body, &events, &middle) {
                failures.push(format!("{name} x {first}: {why}"));
            }
            for (second, step) in stimuli(&middle) {
                let body = step.body.clone();
                let Ok((end, events)) = apply(&middle, step) else {
                    continue;
                };
                checked += 1;
                if let Some(why) = broken(&middle, &body, &events, &end) {
                    failures.push(format!("{name} x {first} x {second}: {why}"));
                }
            }
        }
    }
    // then
    assert!(checked > 1_000, "{checked}");
    assert!(failures.is_empty(), "{failures:#?}");
}
