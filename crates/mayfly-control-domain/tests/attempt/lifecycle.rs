//! The lifecycle rules of plan §6, each the Rust side of an invariant of
//! `formal/lifecycle.qnt`.

use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, AttemptRejection, AttemptState, DiagnosticsLoss, DirectiveKind,
    Fact, Jit, Outcome, Pending, Phase, QuarantineReason, RefusalReason, RetireReason,
    RunnerRequestId, SagaStep, Stage, StopDeregistration, VanishDiscovery, VmCondition, VmVanished,
    issuable, next_step,
};
use mayfly_control_domain::{Actor, Rejection};

use super::support::Step;
use super::support::{
    OPERATOR, SAGA, activating, apply, at, backoff_holding_registration, booting, busy,
    busy_retirement_waiting, cloning, deleting, directive, doubted, event, facts, finished,
    finished_without_a_job, handle, held_delete_adopted, held_delete_not_applied,
    held_unsent_delete_adopted, instance, issue, jit_issued, listening, observe, observe_in,
    other_instance, prepared, quarantined, quarantined_busy, quarantined_registered, reach,
    retiring, saga, started, stimuli, stopped, then, unknown, unknown_clone, verified_activation,
    verifying,
};

fn issued_kind(events: &[AttemptEvent]) -> Option<DirectiveKind> {
    events.iter().find_map(|e| match e {
        AttemptEvent::DirectiveIssued(issued) => Some(issued.kind.clone()),
        AttemptEvent::AttemptStarted(..)
        | AttemptEvent::DirectiveSent(..)
        | AttemptEvent::DirectiveRefused(..)
        | AttemptEvent::DirectiveOutcomeUnknown(..)
        | AttemptEvent::DirectiveObservedNotApplied(..)
        | AttemptEvent::VmCloned(..)
        | AttemptEvent::VmBooted(..)
        | AttemptEvent::GuestVerified(..)
        | AttemptEvent::GuestRejected(..)
        | AttemptEvent::AttemptPrepared(..)
        | AttemptEvent::ActivationStarted(..)
        | AttemptEvent::JitHandleIssued(..)
        | AttemptEvent::JitHandleTaken(..)
        | AttemptEvent::JitHandleOrphaned(..)
        | AttemptEvent::RunnerLaunched(..)
        | AttemptEvent::RunnerLaunchUnknown(..)
        | AttemptEvent::JobBound(..)
        | AttemptEvent::RunnerExited(..)
        | AttemptEvent::VmObservedStopped(..)
        | AttemptEvent::AttemptBackedOff(..)
        | AttemptEvent::RetirementRequested(..)
        | AttemptEvent::RetirementWithdrawn(..)
        | AttemptEvent::AttemptRetired(..)
        | AttemptEvent::DiagnosticsExported(..)
        | AttemptEvent::DiagnosticsLost(..)
        | AttemptEvent::VmStopped(..)
        | AttemptEvent::VmDeleted(..)
        | AttemptEvent::AttemptLost(..)
        | AttemptEvent::VmVanished(..)
        | AttemptEvent::AttemptQuarantined(..)
        | AttemptEvent::AttemptAdopted(..)
        | AttemptEvent::StopDeregistrationRequested(..)
        | AttemptEvent::StopDeregistrationConfirmed(..)
        | AttemptEvent::StopDeregistrationRefusedBusy(..)
        | AttemptEvent::CleanupHeld(..)
        | AttemptEvent::CleanupReleased(..)
        | AttemptEvent::StaleObservationIgnored(..)
        | AttemptEvent::VerificationGivenUp(..)
        | AttemptEvent::AttemptClosed(..)
        | AttemptEvent::AttemptAbandoned(..) => None,
    })
}

fn code(result: Result<impl Sized, AttemptRejection>) -> Option<&'static str> {
    result.err().map(|rejection| rejection.code())
}

fn record_jit() -> AttemptCommand {
    AttemptCommand::RecordJitHandle {
        handle_id: handle(),
        registration_ref: event(2),
    }
}

#[test]
fn should_refuse_a_jit_handle_when_activation_lacks_a_grant_or_a_fresh_verification() {
    // given
    let (prepared, _) = reach(&prepared());
    let (unverified, _) = reach(&activating());
    let (verified, _) = reach(&verified_activation());
    let adopted = apply(
        &verified,
        at(
            2,
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: event(3),
            },
        ),
    )
    .map(|(state, _)| state);
    // when
    let without_grant = apply(&prepared, saga(record_jit()));
    let without_verification = apply(&unverified, saga(record_jit()));
    let after_restart = adopted
        .clone()
        .and_then(|state| apply(&state, at(2, SAGA, record_jit())));
    let reverified = adopted
        .and_then(|state| apply(&state, at(2, SAGA, issue(9))))
        .and_then(|(state, events)| {
            assert_eq!(issued_kind(&events), Some(DirectiveKind::VerifyGuest));
            apply(
                &state,
                at(
                    2,
                    SAGA,
                    AttemptCommand::RecordObservation(
                        mayfly_control_domain::attempt::Observation {
                            observation_id: mayfly_domain::ObservationId::from_u128(0x0C1),
                            epoch: mayfly_domain::Epoch::new(2),
                            generation: mayfly_domain::Generation::FIRST,
                            fact: Fact::GuestVerified {
                                directive_id: directive(9),
                                facts: facts(),
                            },
                        },
                    ),
                ),
            )
        })
        .and_then(|(state, _)| apply(&state, at(2, SAGA, record_jit())));
    // then
    assert_eq!(code(without_grant), Some("no_grant"));
    assert_eq!(code(without_verification), Some("no_fresh_verification"));
    assert_eq!(code(after_restart), Some("no_fresh_verification"));
    assert_eq!(
        reverified.map(|(state, _)| state.jit),
        Ok(Jit::Issued(handle()))
    );
}

#[test]
fn should_leave_unknown_only_on_an_observation_when_every_command_is_tried() {
    // given
    let (unknown, _) = reach(&unknown_clone());
    let still_unknown = |state: &mayfly_control_domain::attempt::AttemptState| {
        matches!(
            state.pending.map(|p| p.outcome),
            Some(Outcome::Unknown { .. })
        )
    };
    // when
    let after_commands: Vec<(&str, bool)> = stimuli(&unknown)
        .into_iter()
        .filter(|(_, step)| !matches!(step.body, AttemptCommand::RecordObservation(..)))
        .map(|(name, step)| {
            let next = apply(&unknown, step).map_or(unknown.clone(), |(state, _)| state);
            (name, still_unknown(&next))
        })
        .collect();
    let repeated = apply(
        &unknown,
        saga(observe(Fact::OutcomeUnknown {
            directive_id: directive(1),
        })),
    );
    let observed = apply(
        &unknown,
        saga(observe(Fact::VmPresent {
            instance_id: instance(),
            running: false,
        })),
    );
    // then: but for the abandonment, which gives the whole attempt up and asserts no outcome
    // (OPS-01C)
    assert_eq!(after_commands.len(), 23);
    let left: Vec<&str> = after_commands
        .iter()
        .filter(|(_, unknown)| !unknown)
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(left, ["abandon"], "{after_commands:?}");
    assert!(repeated.is_ok_and(|(state, events)| events.is_empty() && still_unknown(&state)));
    let (state, _) = observed.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(state.pending, None);
    assert_eq!(state.phase, Phase::Booting);
    assert_eq!(state.instance_id, Some(instance()));
}

#[test]
fn should_keep_name_and_generation_when_a_stage_is_retried() {
    // given
    let (cloning, _) = reach(&cloning());
    let name = cloning.identity.clone().map(|i| (i.vm_name, i.generation));
    let refuse = |n| {
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(n),
            reason: mayfly_control_domain::attempt::RefusalReason::EffectFailed,
        }))
    };
    // when
    let first = apply(&cloning, refuse(1));
    let retried = first
        .clone()
        .and_then(|(state, _)| apply(&state, saga(issue(2))));
    let second = retried
        .clone()
        .and_then(|(state, _)| apply(&state, refuse(2)));
    // then
    let (backoff, _) = first.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(backoff.phase, Phase::Backoff { n: 1, .. }));
    let (retry, events) = retried.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(issued_kind(&events), Some(DirectiveKind::CloneVm));
    assert_eq!(retry.phase, Phase::Cloning);
    assert_eq!(retry.identity.map(|i| (i.vm_name, i.generation)), name);
    let (spent, _) = second.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(spent.retire_reason, Some(RetireReason::StageFailed));
    assert_eq!(spent.phase, Phase::Deleted);
}

#[test]
fn should_bind_one_job_when_a_second_is_offered() {
    // given
    let (busy, _) = reach(&busy());
    let bind = |n| {
        saga(AttemptCommand::BindJob {
            request_id: RunnerRequestId(n),
        })
    };
    // when
    let other = apply(&busy, bind(2));
    let same = apply(&busy, bind(1));
    // then
    assert_eq!(code(other), Some("job_already_bound"));
    assert!(same.is_ok_and(|(state, events)| events.is_empty() && state == busy));
    assert_eq!(busy.job_binding, Some(RunnerRequestId(1)));
}

#[test]
fn should_never_return_to_prepared_when_a_runner_has_served() {
    // given
    let served = [
        reach(&listening()).0,
        reach(&busy()).0,
        reach(&finished()).0,
        reach(&retiring()).0,
    ];
    // when
    let reached: Vec<(Phase, &str, Phase)> = served
        .iter()
        .flat_map(|state| {
            stimuli(state).into_iter().filter_map(move |(name, step)| {
                apply(state, step)
                    .ok()
                    .map(|(next, _)| (state.phase, name, next.phase))
            })
        })
        .collect();
    // then
    assert!(!reached.is_empty());
    assert!(
        reached
            .iter()
            .all(|(_, _, next)| !matches!(next, Phase::Prepared | Phase::Activating)),
        "{reached:?}"
    );
}

#[test]
fn should_never_launch_again_when_a_launch_outcome_is_unknown() {
    // given
    let (jit, _) = reach(&jit_issued());
    let launched = apply(&jit, saga(issue(5)));
    // when
    let unknown = launched.and_then(|(state, events)| {
        assert!(matches!(
            issued_kind(&events),
            Some(DirectiveKind::LaunchRunner { .. })
        ));
        apply(
            &state,
            saga(observe(Fact::RunnerLaunchUnknown {
                directive_id: directive(5),
            })),
        )
    });
    // then
    let (state, _) = unknown.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(state.jit, Jit::Taken(handle()));
    assert_eq!(
        code(apply(&state, saga(issue(6)))),
        Some("nothing_to_issue")
    );
    assert_eq!(
        code(apply(&state, saga(record_jit()))),
        Some("jit_already_issued")
    );
    assert_eq!(
        code(apply(
            &state,
            saga(AttemptCommand::BindJob {
                request_id: RunnerRequestId(1)
            })
        )),
        Some("not_listening")
    );
}

#[test]
fn should_carry_the_recorded_instance_id_when_a_delete_is_issued() {
    // given
    let (stopped, _) = reach(&stopped());
    // when
    let issued = apply(&stopped, saga(issue(8)));
    // then
    let (state, events) = issued.unwrap_or_else(|r| panic!("{r:?}"));
    let Some(DirectiveKind::DeleteVm { proof }) = issued_kind(&events) else {
        panic!("no delete in {events:?}");
    };
    let identity = state.identity.unwrap_or_else(|| panic!("no identity"));
    assert_eq!(proof.instance_id, instance());
    assert_eq!(proof.vm_name, identity.vm_name);
    assert_eq!(proof.generation, identity.generation);
    assert_eq!(proof.attempt_id, identity.attempt_id);
    assert_eq!(state.phase, Phase::Deleting);
}

#[test]
fn should_never_delete_when_quarantined_until_an_operator_resolves() {
    // given
    let (held, _) = reach(&quarantined());
    // when
    let stop = apply(&held, saga(issue(10)));
    let after_stop = stop.clone().and_then(|(state, _)| {
        apply(
            &state,
            saga(observe(Fact::VmStopped {
                directive_id: directive(10),
            })),
        )
    });
    let (stopped, _) = after_stop.unwrap_or_else(|r| panic!("{r:?}"));
    let automated: Vec<Option<DirectiveKind>> = stimuli(&stopped)
        .into_iter()
        .filter(|(_, step)| !matches!(step.actor, Actor::Operator { .. }))
        .filter_map(|(_, step)| apply(&stopped, step).ok())
        .map(|(_, events)| issued_kind(&events))
        .collect();
    let by_automation = apply(&stopped, saga(AttemptCommand::ResolveQuarantine));
    let by_operator = apply(&stopped, at(1, OPERATOR, AttemptCommand::ResolveQuarantine))
        .and_then(|(state, _)| apply(&state, saga(issue(11))));
    // then
    assert!(matches!(
        stop.map(|(_, events)| issued_kind(&events)),
        Ok(Some(DirectiveKind::StopVm { .. }))
    ));
    assert!(matches!(
        stopped.phase,
        Phase::Quarantined {
            reason: QuarantineReason::GuestIdentityRefused,
            ..
        }
    ));
    assert!(
        automated
            .iter()
            .all(|kind| !matches!(kind, Some(DirectiveKind::DeleteVm { .. }))),
        "{automated:?}"
    );
    assert_eq!(code(by_automation), Some("operator_only"));
    assert!(matches!(
        by_operator.map(|(_, events)| issued_kind(&events)),
        Ok(Some(DirectiveKind::DeleteVm { .. }))
    ));
}

#[test]
fn should_refuse_an_older_run_epoch_when_a_command_arrives() {
    // given
    let (prepared, _) = reach(&prepared());
    let adopted = apply(
        &prepared,
        at(
            3,
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: event(3),
            },
        ),
    );
    // when
    let (state, _) = adopted.unwrap_or_else(|r| panic!("{r:?}"));
    let zombie = apply(
        &state,
        at(
            2,
            SAGA,
            AttemptCommand::BeginActivation {
                grant_ref: event(1),
            },
        ),
    );
    let early = apply(
        &prepared,
        at(
            2,
            SAGA,
            AttemptCommand::BeginActivation {
                grant_ref: event(1),
            },
        ),
    );
    // then
    assert_eq!(code(zombie), Some("stale_run"));
    assert_eq!(code(early), Some("not_adopted"));
    assert_eq!(state.epoch, mayfly_domain::Epoch::new(3));
}

#[test]
fn should_wait_for_deregistration_when_a_registered_runner_is_retired() {
    // given
    let (listening, _) = reach(&listening());
    let retire = saga(AttemptCommand::RequestRetirement {
        reason: RetireReason::Surplus,
    });
    // when
    let requested = apply(&listening, retire);
    let (waiting, _) = requested.unwrap_or_else(|r| panic!("{r:?}"));
    let nothing = apply(&waiting, saga(issue(6)));
    let raced = apply(
        &waiting,
        saga(AttemptCommand::BindJob {
            request_id: RunnerRequestId(1),
        }),
    );
    let confirmed = apply(&waiting, saga(AttemptCommand::ConfirmRetirement));
    // then
    assert_eq!(waiting.phase, Phase::Listening);
    assert_eq!(waiting.retirement_requested, Some(RetireReason::Surplus));
    assert_eq!(code(nothing), Some("nothing_to_issue"));
    let (bound, _) = raced.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        (bound.phase, bound.retirement_requested),
        (Phase::Busy, None)
    );
    let (retired, _) = confirmed.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(retired.phase, Phase::Retiring);
}

const REASONS: [RetireReason; 11] = [
    RetireReason::JobDone,
    RetireReason::Surplus,
    RetireReason::Drain,
    RetireReason::ImageReplaced,
    RetireReason::StageFailed,
    RetireReason::GuestDied,
    RetireReason::VmStopped,
    RetireReason::JitLost,
    RetireReason::JitPresumedLeaked,
    RetireReason::LaunchRefused,
    RetireReason::QuarantineResolved,
];

#[test]
fn should_wait_for_the_deregistration_when_a_busy_attempts_job_is_known_over() {
    // given: GH-12, a busy attempt whose job completed and whose runner's exit was never seen
    let (waiting, history) = reach(&busy_retirement_waiting());
    // when: nothing answers yet; GitHub removed the runner; it answered busy; or the runner's
    // exit is seen after all, and then GitHub answers
    let nothing = apply(&waiting, saga(issue(6)));
    let confirmed = apply(&waiting, saga(AttemptCommand::ConfirmRetirement));
    let withdrawn = apply(&waiting, saga(AttemptCommand::WithdrawRetirement));
    let exited = apply(&waiting, saga(observe(Fact::RunnerExited { code: 0 })))
        .and_then(|(s, _)| apply(&s, saga(AttemptCommand::ConfirmRetirement)));
    // then: the VM is stopped only on the removal's answer, and busy withdraws the retirement
    // alone (I21)
    assert_eq!(
        (waiting.phase, waiting.retirement_requested),
        (Phase::Busy, Some(RetireReason::JobDone))
    );
    assert!(
        !history
            .iter()
            .any(|e| matches!(e, AttemptEvent::AttemptRetired(..)))
    );
    assert_eq!(code(nothing), Some("nothing_to_issue"));
    for retired in [confirmed, exited] {
        let (retired, _) = retired.unwrap_or_else(|r| panic!("{r:?}"));
        assert_eq!(
            (retired.phase, retired.retire_reason),
            (Phase::Retiring, Some(RetireReason::JobDone))
        );
    }
    let (kept, _) = withdrawn.unwrap_or_else(|r| panic!("{r:?}"));
    let (busy, _) = reach(&busy());
    assert_eq!(kept, busy);
}

#[test]
fn should_refuse_every_other_retirement_when_the_attempt_is_busy() {
    // given: GH-12's negative control, nobody said the job is over
    let (busy, _) = reach(&busy());
    // when
    let refused: Vec<_> = REASONS
        .into_iter()
        .filter(|reason| *reason != RetireReason::JobDone)
        .map(|reason| {
            code(apply(
                &busy,
                saga(AttemptCommand::RequestRetirement { reason }),
            ))
        })
        .collect();
    // then
    assert_eq!(refused, vec![Some("busy"); 10]);
}

#[test]
fn should_wait_for_the_deregistration_when_the_runner_exited_without_a_completed_job() {
    // given: GH-12, a runner that exited before any job was bound (`job_done` is then a job read
    // only after the exit), and one that exited under its job
    let (unbound, _) = reach(&finished_without_a_job());
    let (bound, _) = reach(&finished());
    // when
    let requests: Vec<_> = REASONS
        .into_iter()
        .map(|reason| (&unbound, reason))
        .chain([(&bound, RetireReason::GuestDied)])
        .map(|(state, reason)| {
            let (after, _) = apply(state, saga(AttemptCommand::RequestRetirement { reason }))
                .unwrap_or_else(|r| panic!("{r:?}"));
            let confirmed = apply(&after, saga(AttemptCommand::ConfirmRetirement));
            (reason, after.phase, confirmed.map(|(s, _)| s.phase).ok())
        })
        .collect();
    // then: whatever the reason, the removal's answer comes first
    for (reason, waiting, confirmed) in requests {
        assert_eq!(
            (waiting, confirmed),
            (Phase::Finished, Some(Phase::Retiring)),
            "{reason:?}"
        );
    }
}

#[test]
fn should_record_the_exit_before_the_retirement_only_when_an_unbound_exit_retires_as_vm_stopped() {
    // given: every way an attempt ends `vm_stopped`: its VM seen stopped, recovery's request for a
    // listening one (whose runner's exit may still be read while the request waits), and GH-12's
    // retirement of a runner that exited with no job known
    let request = AttemptCommand::RequestRetirement {
        reason: RetireReason::VmStopped,
    };
    let exit = || observe(Fact::RunnerExited { code: 1 });
    let confirm = AttemptCommand::ConfirmRetirement;
    let paths = [
        then(listening(), [observe(Fact::VmObservedStopped)]),
        then(listening(), [request.clone(), confirm.clone()]),
        then(listening(), [request.clone(), exit(), confirm.clone()]),
        then(listening(), [exit(), request, confirm]),
    ];

    // when
    let told: Vec<_> = paths
        .iter()
        .map(|path| {
            let (state, history) = reach(path);
            assert_eq!(state.retire_reason, Some(RetireReason::VmStopped));
            let exited = history
                .iter()
                .position(|e| matches!(e, AttemptEvent::RunnerExited(..)));
            let ended = history.iter().position(|e| {
                matches!(
                    e,
                    AttemptEvent::RetirementRequested(..) | AttemptEvent::AttemptRetired(..)
                )
            });
            exited.is_some() && exited < ended
        })
        .collect();

    // then: the order of the events tells it apart (what P15's breaker reads, CP-06)
    assert_eq!(told, [false, false, false, true]);
}

#[test]
fn should_finish_and_reclaim_when_the_job_ends() {
    // given
    let (finished, _) = reach(&finished());
    // when
    let retired = apply(
        &finished,
        saga(AttemptCommand::RequestRetirement {
            reason: RetireReason::JobDone,
        }),
    );
    let export = retired
        .clone()
        .and_then(|(state, _)| apply(&state, saga(issue(6))));
    // then
    assert_eq!(finished.phase, Phase::Finished);
    assert_eq!(retired.map(|(state, _)| state.phase), Ok(Phase::Retiring));
    assert!(matches!(
        export.map(|(_, events)| issued_kind(&events)),
        Ok(Some(DirectiveKind::ExportDiagnostics))
    ));
}

#[test]
fn should_quarantine_when_the_data_plane_refuses_the_proof_of_a_delete() {
    // given
    let (deleting, _) = reach(&then(stopped(), [issue(8)]));
    // when
    let refused = apply(
        &deleting,
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(8),
            reason: RefusalReason::ProofMismatch,
        })),
    );
    // then
    let (state, _) = refused.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        state.phase,
        Phase::Quarantined {
            reason: QuarantineReason::ProviderIdentityMismatch,
            ..
        }
    ));
    assert_eq!(
        code(apply(&state, saga(issue(9)))),
        Some("nothing_to_issue")
    );
}

/// The one `VmVanished` of `events`, if it is the last event.
fn last_vanished(events: &[AttemptEvent]) -> Option<&VmVanished> {
    match events.last() {
        Some(AttemptEvent::VmVanished(vanished)) => Some(vanished),
        _ => None,
    }
}

#[test]
fn should_close_as_vanished_when_a_stop_or_start_finds_its_vm_absent() {
    // given: a start of the cloned VM in flight, and a stop of the running one
    let starting = reach(&then(booting(), [issue(2)])).0;
    let stopping = reach(&then(
        retiring(),
        [
            issue(6),
            observe(Fact::DiagnosticsExported {
                directive_id: directive(6),
                bytes: 4_096,
                sha256: [7; 32],
            }),
            issue(7),
        ],
    ))
    .0;

    // and the stop of a quarantined VM (the guest failed its challenge, the VM still running)
    let quarantined_stop = reach(&then(quarantined(), [issue(10)])).0;

    // when
    let refused: Vec<_> = [
        (starting, 2, VanishDiscovery::StartVm, VmCondition::Stopped),
        (stopping, 7, VanishDiscovery::StopVm, VmCondition::Running),
        (
            quarantined_stop,
            10,
            VanishDiscovery::StopVm,
            VmCondition::Running,
        ),
    ]
    .into_iter()
    .map(|(state, n, by, vm)| {
        let (after, events) = apply(
            &state,
            saga(observe(Fact::DirectiveRefused {
                directive_id: directive(n),
                reason: RefusalReason::TargetAbsent,
            })),
        )
        .unwrap_or_else(|r| panic!("{r:?}"));
        (after, events, by, vm)
    })
    .collect();

    // then: the desync recorded, the attempt lost and closable, never quarantined or retried
    for (state, events, by, vm) in refused {
        let vanished = last_vanished(&events).unwrap_or_else(|| panic!("{events:?}"));
        assert_eq!(
            (vanished.discovered_by, &vanished.instance_id, vanished.vm),
            (by, &instance(), vm)
        );
        assert!(matches!(
            events.first(),
            Some(AttemptEvent::DirectiveRefused(_))
        ));
        assert_eq!(
            (state.phase, state.vanished, state.pending, state.vm_running),
            (Phase::Lost, Some(by), None, false)
        );
        assert_eq!(
            code(apply(&state, saga(issue(9)))),
            Some("nothing_to_issue")
        );
        let closed = apply(&state, saga(AttemptCommand::Close));
        assert_eq!(
            closed.map(|(s, _)| (s.phase, s.vanished)),
            Ok((Phase::Closed, Some(by)))
        );
    }
}

#[test]
fn should_close_as_vanished_when_the_inventory_shows_a_recorded_vm_absent() {
    // given: a recorded VM in every kind of phase, a stop in flight, and a quarantined one
    let states = [
        reach(&prepared()).0,
        reach(&listening()).0,
        reach(&busy()).0,
        reach(&then(retiring(), [issue(6)])).0,
        reach(&unknown(then(booting(), [issue(2)]), 2)).0,
        reach(&quarantined()).0,
    ];

    // when
    let absent: Vec<_> = states
        .iter()
        .map(|state| apply(state, saga(observe(Fact::VmAbsent))))
        .collect();

    // then: the same desync a stop's target_absent records, never a silent loss
    for result in absent {
        let (state, events) = result.unwrap_or_else(|r| panic!("{r:?}"));
        let vanished = last_vanished(&events).unwrap_or_else(|| panic!("{events:?}"));
        assert_eq!(vanished.discovered_by, VanishDiscovery::Inventory);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            (state.phase, state.vanished, state.pending),
            (Phase::Lost, Some(VanishDiscovery::Inventory), None)
        );
    }
}

#[test]
fn should_keep_a_mismatched_vm_quarantined_when_it_is_listed_until_it_is_absent() {
    // given: another VM under our name (instance id differs): quarantined
    let (prepared, _) = reach(&prepared());
    let (mismatched, _) = apply(
        &prepared,
        saga(observe(Fact::VmPresent {
            instance_id: other_instance(),
            running: true,
        })),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // when: the inventory keeps listing it, its stop is refused for the proof, then it goes
    let listed = apply(
        &mismatched,
        saga(observe(Fact::VmPresent {
            instance_id: other_instance(),
            running: true,
        })),
    );
    let stop_refused = apply(&mismatched, saga(issue(10))).and_then(|(state, _)| {
        apply(
            &state,
            saga(observe(Fact::DirectiveRefused {
                directive_id: directive(10),
                reason: RefusalReason::ProofMismatch,
            })),
        )
    });
    let gone = apply(&mismatched, saga(observe(Fact::VmAbsent)));

    // then: present and mismatched stays quarantined; absent, our recorded VM vanished
    let quarantined = |result: Result<(AttemptState, Vec<AttemptEvent>), AttemptRejection>| {
        result.map(|(state, _)| state.phase)
    };
    assert!(matches!(
        mismatched.phase,
        Phase::Quarantined {
            reason: QuarantineReason::ProviderIdentityMismatch,
            ..
        }
    ));
    assert_eq!(quarantined(listed), Ok(mismatched.phase));
    assert_eq!(quarantined(stop_refused), Ok(mismatched.phase));
    let (state, events) = gone.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(last_vanished(&events).is_some(), "{events:?}");
    assert_eq!(state.vanished, Some(VanishDiscovery::Inventory));
}

#[test]
fn should_conclude_no_absence_when_a_stop_is_reobserved_on_an_incomplete_listing() {
    // given: a stop in flight
    let (stopping, _) = reach(&then(retiring(), [issue(6)]));

    // when: the data plane answers Unknown{listing_incomplete}, which the link records as an
    // unknown outcome (the inventory's own incomplete listing never reaches the attempt, I25)
    let unknown = apply(
        &stopping,
        saga(observe(Fact::OutcomeUnknown {
            directive_id: directive(6),
        })),
    );

    // then: Unknown, never vanished, lost or deleted
    let (state, events) = unknown.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(last_vanished(&events).is_none(), "{events:?}");
    assert_eq!((state.phase, state.vanished), (Phase::Retiring, None));
    assert!(matches!(
        state.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
}

/// Negative control of the vanish rule: a refusal for any reason but `target_absent`, and a
/// `target_absent` for a directive that re-observes nothing by absence, record no vanish.
#[test]
fn should_record_no_vanish_when_the_refusal_is_not_a_recorded_vm_s_absence() {
    // given
    let starting = reach(&then(booting(), [issue(2)])).0;
    let verifying = reach(&then(verifying(), [issue(3)])).0;
    let others = [
        RefusalReason::EffectFailed,
        RefusalReason::ProofMismatch,
        RefusalReason::SafeMode,
        RefusalReason::StaleEpoch,
        RefusalReason::DeadlineExpired,
        RefusalReason::LaunchConfigAbsent,
        RefusalReason::InsufficientResources,
    ];

    // when
    let mut outcomes: Vec<_> = others
        .into_iter()
        .map(|reason| {
            apply(
                &starting,
                saga(observe(Fact::DirectiveRefused {
                    directive_id: directive(2),
                    reason,
                })),
            )
        })
        .collect();
    outcomes.push(apply(
        &verifying,
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(3),
            reason: RefusalReason::TargetAbsent,
        })),
    ));

    // then
    for outcome in outcomes {
        let (state, events) = outcome.unwrap_or_else(|r| panic!("{r:?}"));
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, AttemptEvent::VmVanished(_))),
            "{events:?}"
        );
        assert_eq!(state.vanished, None);
    }
}

#[test]
fn should_quarantine_when_the_data_plane_refuses_the_proof_of_a_start() {
    // given: the start's name listed but unproven, or absent to a data plane older than 1.2
    let (starting, _) = reach(&then(booting(), [issue(2)]));

    // when
    let refused = apply(
        &starting,
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(2),
            reason: RefusalReason::ProofMismatch,
        })),
    );

    // then
    let (state, _) = refused.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        state.phase,
        Phase::Quarantined {
            reason: QuarantineReason::ProviderIdentityMismatch,
            ..
        }
    ));
}

#[test]
fn should_return_to_the_failed_stage_when_a_backoff_is_retried() {
    // given
    let failing = [
        (then(booting(), [issue(2)]), 2, Stage::Boot, Phase::Booting),
        (
            then(verifying(), [issue(3)]),
            3,
            Stage::Verify,
            Phase::Verifying,
        ),
        (
            then(activating(), [issue(4)]),
            4,
            Stage::Activate,
            Phase::Activating,
        ),
    ];
    // when
    let retried: Vec<(Phase, Phase)> = failing
        .into_iter()
        .map(|(path, n, _, _)| {
            let (state, _) = reach(&then(
                path,
                [observe(Fact::DirectiveRefused {
                    directive_id: directive(n),
                    reason: RefusalReason::EffectFailed,
                })],
            ));
            let backoff = state.phase;
            let (again, _) = apply(&state, saga(issue(20))).unwrap_or_else(|r| panic!("{r:?}"));
            (backoff, again.phase)
        })
        .collect();
    // then
    assert_eq!(
        retried,
        [
            (
                Phase::Backoff {
                    stage: Stage::Boot,
                    n: 1
                },
                Phase::Booting
            ),
            (
                Phase::Backoff {
                    stage: Stage::Verify,
                    n: 1
                },
                Phase::Verifying
            ),
            (
                Phase::Backoff {
                    stage: Stage::Activate,
                    n: 1
                },
                Phase::Activating
            ),
        ]
    );
}

#[test]
fn should_ignore_an_observation_when_it_comes_from_an_older_epoch() {
    // given
    let (adopted, _) = reach(&then(cloning(), []));
    let (adopted, _) = apply(
        &adopted,
        at(
            2,
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: event(3),
            },
        ),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    // when
    let old = apply(
        &adopted,
        at(
            2,
            SAGA,
            observe(Fact::VmCloned {
                directive_id: directive(1),
                instance_id: instance(),
            }),
        ),
    );
    // then
    let (state, events) = old.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::StaleObservationIgnored(..)]
    ));
    assert_eq!(state.instance_id, None);
}

#[test]
fn should_resolve_an_unknown_start_or_stop_when_the_inventory_shows_the_vm() {
    // given
    let (start_unknown, _) = reach(&then(
        booting(),
        [
            issue(2),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(2),
            }),
        ],
    ));
    let (stop_unknown, _) = reach(&then(
        retiring(),
        [
            issue(6),
            observe(Fact::DiagnosticsExported {
                directive_id: directive(6),
                bytes: 1,
                sha256: [0; 32],
            }),
            issue(7),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(7),
            }),
        ],
    ));
    let present = |running| {
        saga(observe(Fact::VmPresent {
            instance_id: instance(),
            running,
        }))
    };
    // when
    let not_started = apply(&start_unknown, present(false));
    let stopped = apply(&stop_unknown, present(false));
    // then
    let (state, _) = not_started.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        state.phase,
        Phase::Backoff {
            stage: Stage::Boot,
            n: 1
        }
    );
    let (state, _) = stopped.unwrap_or_else(|r| panic!("{r:?}"));
    // a stop the listing shows took effect is the stop's success: the delete has its own budget
    // (VER-01F, the model's `unknownStopResolvedByListingTest`)
    assert_eq!(
        (state.pending, state.vm_running, state.tries),
        (None, false, 0)
    );
}

#[test]
fn should_finish_a_presumed_leaked_runner_when_it_exits() {
    // given
    let (unknown, _) = reach(&then(
        jit_issued(),
        [
            issue(5),
            observe(Fact::RunnerLaunchUnknown {
                directive_id: directive(5),
            }),
        ],
    ));
    // when
    let requested = apply(
        &unknown,
        saga(AttemptCommand::RequestRetirement {
            reason: RetireReason::JitPresumedLeaked,
        }),
    );
    let (waiting, _) = requested.unwrap_or_else(|r| panic!("{r:?}"));
    let twice = apply(
        &waiting,
        saga(AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        }),
    );
    let withdrawn = apply(&waiting, saga(AttemptCommand::WithdrawRetirement));
    let exited = apply(&waiting, saga(observe(Fact::RunnerExited { code: 1 })));
    // then
    assert_eq!(code(twice), Some("already_retiring"));
    assert_eq!(withdrawn.map(|(s, _)| s.retirement_requested), Ok(None));
    assert_eq!(exited.map(|(s, _)| s.phase), Ok(Phase::Finished));
}

#[test]
fn should_record_a_late_launch_and_never_bind_a_job_when_a_restart_orphaned_its_handle() {
    // given
    let (launching, _) = reach(&then(jit_issued(), [issue(5)]));
    let (adopted, adopt_events) = apply(
        &launching,
        at(
            2,
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: event(3),
            },
        ),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    // when
    let launched = apply(
        &adopted,
        at(
            2,
            SAGA,
            observe_in(
                2,
                Fact::RunnerLaunched {
                    directive_id: directive(5),
                },
            ),
        ),
    );
    // then
    assert!(matches!(
        adopt_events.as_slice(),
        [
            AttemptEvent::AttemptAdopted(..),
            AttemptEvent::JitHandleOrphaned(..)
        ]
    ));
    let (state, _) = launched.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        (state.phase, state.pending, state.jit),
        (Phase::Listening, None, Jit::Orphaned(handle()))
    );
    let bind = at(
        2,
        SAGA,
        AttemptCommand::BindJob {
            request_id: RunnerRequestId(1),
        },
    );
    assert_eq!(code(apply(&state, bind)), Some("jit_presumed_leaked"));
    let retire = at(
        2,
        SAGA,
        AttemptCommand::RequestRetirement {
            reason: RetireReason::JitPresumedLeaked,
        },
    );
    assert_eq!(
        apply(&state, retire).map(|(s, _)| s.retirement_requested),
        Ok(Some(RetireReason::JitPresumedLeaked))
    );
}

#[test]
fn should_quarantine_when_a_delete_is_refused_again_and_again() {
    // given
    let (stopped, _) = reach(&stopped());
    let refuse = |n| {
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(n),
            reason: RefusalReason::SafeMode,
        }))
    };
    // when
    let after = apply(&stopped, saga(issue(8)))
        .and_then(|(s, _)| apply(&s, refuse(8)))
        .and_then(|(s, _)| {
            assert_eq!((s.phase, s.pending), (Phase::Deleting, None));
            apply(&s, saga(issue(9)))
        })
        .and_then(|(s, _)| apply(&s, refuse(9)));
    // then
    let (state, _) = after.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        state.phase,
        Phase::Quarantined {
            reason: QuarantineReason::DeleteRefusedRepeatedly,
            ..
        }
    ));
    assert_eq!(
        code(apply(&state, saga(issue(10)))),
        Some("nothing_to_issue")
    );
}

#[test]
fn should_stop_trying_when_quarantined_stops_are_refused() {
    // given
    let (held, _) = reach(&quarantined());
    let refuse = |n, reason| {
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(n),
            reason,
        }))
    };
    // when
    let after = apply(&held, saga(issue(10)))
        .and_then(|(s, _)| apply(&s, refuse(10, RefusalReason::ProofMismatch)))
        .and_then(|(s, events)| {
            assert_eq!(events.len(), 1, "{events:?}");
            apply(&s, saga(issue(11)))
        })
        .and_then(|(s, _)| apply(&s, refuse(11, RefusalReason::SafeMode)));
    // then
    let (state, _) = after.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        state.phase,
        Phase::Quarantined {
            reason: QuarantineReason::GuestIdentityRefused,
            ..
        }
    ));
    assert_eq!(
        code(apply(&state, saga(issue(12)))),
        Some("nothing_to_issue")
    );
}

#[test]
fn should_resolve_an_unknown_stop_when_quarantined_and_the_inventory_shows_the_vm() {
    // given
    let (unknown, _) = reach(&then(
        quarantined(),
        [
            issue(10),
            observe(Fact::OutcomeUnknown {
                directive_id: directive(10),
            }),
        ],
    ));
    // when
    let resolved = apply(
        &unknown,
        saga(observe(Fact::VmPresent {
            instance_id: instance(),
            running: false,
        })),
    );
    // then
    let (state, _) = resolved.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!((state.pending, state.vm_running), (None, false));
    assert!(matches!(state.phase, Phase::Quarantined { .. }));
}

#[test]
fn should_release_a_doubted_quarantine_when_the_vm_is_gone() {
    // given
    let (doubted, _) = reach(&doubted());
    // when
    let stop = apply(&doubted, saga(issue(10)));
    let gone = apply(&doubted, saga(observe(Fact::VmAbsent)));
    // then
    assert_eq!(code(stop), Some("nothing_to_issue"));
    // a VM of our name we never recorded is released, lost: no desync, it was never ours
    assert_eq!(
        gone.map(|(s, _)| (s.phase, s.vanished)),
        Ok((Phase::Lost, None))
    );
}

fn timeout_at(at_ms: u64, n: u128) -> mayfly_control_domain::Command<AttemptCommand> {
    mayfly_control_domain::Command::new(
        mayfly_domain::CommandId::from_u128(0xC1),
        mayfly_domain::Millis::new(at_ms),
        mayfly_domain::Epoch::new(1),
        SAGA,
        AttemptCommand::RecordDirectiveTimeout {
            directive_id: directive(n),
        },
    )
}

fn sent(n: u128, deadline_ms: u64) -> AttemptCommand {
    AttemptCommand::RecordDirectiveSent {
        directive_id: directive(n),
        deadline: mayfly_domain::Deadline::at(mayfly_domain::Millis::new(deadline_ms)),
    }
}

#[test]
fn should_make_the_outcome_unknown_never_success_when_a_deadline_passes() {
    // given: the clone was sent with its deadline at 60 s
    let (cloning, _) = reach(&then(cloning(), [sent(1, 60_000)]));

    // when
    let early = apply(&cloning, timeout_at(59_999, 1));
    let other = apply(&cloning, timeout_at(60_000, 9));
    let (unknown, events) =
        apply(&cloning, timeout_at(60_000, 1)).unwrap_or_else(|r| panic!("{r:?}"));
    let again = apply(&unknown, timeout_at(61_000, 1));
    let reissued = apply(&unknown, saga(issue(2)));

    // then
    assert_eq!(early.err(), Some(AttemptRejection::DeadlineNotReached));
    assert_eq!(other.err(), Some(AttemptRejection::DirectiveNotPending));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(..)]
    ));
    assert_eq!(unknown.phase, Phase::Cloning);
    assert_eq!(unknown.instance_id, None);
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
    assert!(again.is_ok_and(|(state, events)| events.is_empty() && state == unknown));
    assert_eq!(reissued.err(), Some(AttemptRejection::OutcomeUnknown));
}

/// `AskAgain` of directive `unanswered` as `n`, under run epoch `epoch`.
fn ask_again_at(epoch: u64, at_ms: u64, unanswered: u128, n: u128) -> Step {
    mayfly_control_domain::Command::new(
        mayfly_domain::CommandId::from_u128(0xC4),
        mayfly_domain::Millis::new(at_ms),
        mayfly_domain::Epoch::new(epoch),
        SAGA,
        AttemptCommand::AskAgain {
            unanswered: directive(unanswered),
            directive_id: directive(n),
            deadline: mayfly_domain::Deadline::at(mayfly_domain::Millis::new(at_ms + 60_000)),
        },
    )
}

#[test]
fn should_ask_a_read_again_when_nobody_answers_it() {
    // given: a verification and an export of diagnostics whose deadlines passed unanswered
    let exporting = then(
        prepared(),
        [
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
            issue(3),
        ],
    );
    let mut verifying = then(verifying(), [issue(3)]);
    verifying.push(saga(sent(3, 60_000)));
    let exporting = then(exporting, [sent(3, 60_000)]);

    let asked = [(verifying, 2_u128), (exporting, 20)].map(|(path, asks)| {
        let (state, _) = reach(&path);
        let (mut state, _) =
            apply(&state, timeout_at(60_000, 3)).unwrap_or_else(|r| panic!("{r:?}"));
        let before = state.clone();
        let mut spent = Vec::new();

        // when: each further question is as lost as the one before, a verification's to its last one
        for n in 0..asks {
            let at_ms = 100_000 * (u64::try_from(n).unwrap_or(0) + 1);
            let (issued, events) = apply(&state, ask_again_at(1, at_ms, 3 + n, 4 + n))
                .unwrap_or_else(|r| panic!("{r:?}"));
            assert!(matches!(
                events.as_slice(),
                [AttemptEvent::DirectiveIssued(..)]
            ));
            let (sent, _) = apply(&issued, saga(sent(4 + n, at_ms + 60_000)))
                .unwrap_or_else(|r| panic!("{r:?}"));
            spent.push((
                sent.phase,
                sent.tries,
                sent.pending.map(|p| (p.outcome, p.sent)),
            ));
            state = sent;
        }
        (before, spent, state)
    });

    // then: unknown since the same instant throughout, and no try spent; the answer to the last ends it
    for (before, spent, _) in &asked {
        let outcome = before.pending.map(|p| (p.outcome, true));
        assert!(matches!(outcome, Some((Outcome::Unknown { .. }, _))));
        assert_eq!(
            spent,
            &vec![(before.phase, before.tries, outcome); spent.len()]
        );
    }
    let [(_, _, verifying), (_, _, exporting)] = asked;
    let verified = |n| Fact::GuestVerified {
        directive_id: directive(n),
        facts: facts(),
    };
    let late = apply(&verifying, saga(observe(verified(4)))).map(|(s, _)| s.phase);
    let answered = apply(&verifying, saga(observe(verified(5)))).map(|(s, _)| s.phase);
    let lost = apply(
        &exporting,
        saga(observe(Fact::DiagnosticsLost {
            directive_id: directive(23),
            reason: DiagnosticsLoss::GuestUnreachable,
        })),
    )
    .map(|(s, _)| s);
    assert_eq!(
        (late, answered),
        (Ok(Phase::Verifying), Ok(Phase::Prepared))
    );
    let stops =
        lost.map(|s| matches!(next_step(&s), SagaStep::Issue(DirectiveKind::StopVm { .. })));
    assert_eq!(stops, Ok(true));
}

#[test]
fn should_keep_an_unanswered_verification_unknown_when_a_later_one_never_began() {
    // given: a verification in flight, one unanswered and asked again, and the same of an export
    let refuse = |n, reason| {
        saga(observe(Fact::DirectiveRefused {
            directive_id: directive(n),
            reason,
        }))
    };
    let mut verifying = then(verifying(), [issue(3)]);
    verifying.push(saga(sent(3, 60_000)));
    let retiring = AttemptCommand::RequestRetirement {
        reason: RetireReason::Drain,
    };
    let exporting = then(prepared(), [retiring, issue(3), sent(3, 60_000)]);
    let (in_flight, _) = reach(&verifying);
    let [question, export] = [verifying, exporting].map(|path| {
        let mut state = reach(&path).0;
        for step in [
            timeout_at(60_000, 3),
            ask_again_at(1, 60_000, 3, 4),
            saga(sent(4, 120_000)),
        ] {
            state = apply(&state, step).unwrap_or_else(|r| panic!("{r:?}")).0;
        }
        state
    });
    let never_began = [
        RefusalReason::DeadlineExpired,
        RefusalReason::StaleEpoch,
        RefusalReason::SafeMode,
        RefusalReason::InsufficientResources,
    ];

    // when
    let kept = never_began.map(|reason| apply(&question, refuse(4, reason)));
    let asked_next = apply(&question, ask_again_at(1, 120_000, 4, 5));
    let failed = apply(&question, refuse(4, RefusalReason::EffectFailed));
    let first = apply(&in_flight, refuse(3, RefusalReason::DeadlineExpired));
    let lost = apply(&export, refuse(4, RefusalReason::DeadlineExpired));

    // then: only that it never began is recorded, nothing is spent, and it can be asked again
    let never_asked = AttemptState {
        pending: question.pending.map(|pending| Pending {
            not_begun: true,
            ..pending
        }),
        ..question.clone()
    };
    for decided in kept {
        assert_eq!(decided.map(|(state, _)| state), Ok(never_asked.clone()));
    }
    assert!(asked_next.is_ok());
    // one that was tried, or never unanswered, is answered; an export is lost and its stop goes on
    for decided in [failed, first] {
        let (state, _) = decided.unwrap_or_else(|r| panic!("{r:?}"));
        assert_eq!(state.pending, None);
    }
    let stops =
        lost.map(|(s, _)| matches!(next_step(&s), SagaStep::Issue(DirectiveKind::StopVm { .. })));
    assert_eq!(stops, Ok(true));
}

#[test]
fn should_retire_when_the_vm_of_an_unanswered_verification_is_seen_stopped() {
    // given: a verification in flight whose VM stops, then unanswered; one unanswered; and one asked again
    let mut path = then(verifying(), [issue(3)]);
    path.push(saga(sent(3, 60_000)));
    let stopped = || saga(observe(Fact::VmObservedStopped));
    let go = |state: &AttemptState, step| apply(state, step).unwrap_or_else(|r| panic!("{r:?}"));
    let (in_flight, _) = reach(&path);
    let (recorded, _) = go(&in_flight, stopped());
    let (seen_before, _) = go(&recorded, timeout_at(60_000, 3));
    let (unanswered, _) = go(&in_flight, timeout_at(60_000, 3));
    let (asked, _) = go(&unanswered, ask_again_at(1, 60_000, 3, 4));

    // when
    let retired = [&seen_before, &unanswered, &asked].map(|state| go(state, stopped()));
    let late = apply(
        &retired[1].0,
        saga(observe(Fact::GuestVerified {
            directive_id: directive(3),
            facts: facts(),
        })),
    );

    // then: in flight it is only recorded; unanswered, the attempt retires and its VM is deleted, with
    // its proof and without a stop; an answer that still comes changes nothing
    assert_eq!(recorded.phase, Phase::Verifying);
    assert!(recorded.pending.is_some() && !recorded.vm_running);
    for (state, events) in &retired {
        assert!(matches!(
            events.as_slice(),
            [
                AttemptEvent::VmObservedStopped(..),
                AttemptEvent::AttemptRetired(retired)
            ] if retired.reason == RetireReason::VmStopped
        ));
        assert_eq!(state.pending, None);
        assert!(matches!(
            next_step(state),
            SagaStep::Issue(DirectiveKind::DeleteVm { .. })
        ));
    }
    assert!(late.is_ok_and(|(state, _)| state == retired[1].0));
}

#[test]
fn should_refuse_to_ask_again_when_it_is_no_read_or_its_answer_may_still_come() {
    // given
    let (in_flight, _) = reach(&then(verifying(), [issue(3), sent(3, 60_000)]));
    let (unanswered, _) =
        apply(&in_flight, timeout_at(60_000, 3)).unwrap_or_else(|r| panic!("{r:?}"));
    let (asked, _) =
        apply(&unanswered, ask_again_at(1, 60_000, 3, 4)).unwrap_or_else(|r| panic!("{r:?}"));
    let (sent_again, _) = apply(&asked, saga(sent(4, 120_000))).unwrap_or_else(|r| panic!("{r:?}"));
    let (cloning, _) = reach(&then(cloning(), [sent(1, 60_000)]));
    let (clone, _) = apply(&cloning, timeout_at(60_000, 1)).unwrap_or_else(|r| panic!("{r:?}"));

    // when
    let refusals = [
        apply(&in_flight, ask_again_at(1, 60_000, 3, 4)),
        apply(&unanswered, ask_again_at(1, 60_000, 2, 4)),
        apply(&unanswered, ask_again_at(2, 60_000, 3, 4)),
        apply(&asked, ask_again_at(1, 900_000, 4, 5)),
        apply(&sent_again, ask_again_at(1, 119_999, 4, 5)),
        apply(&clone, ask_again_at(1, 60_000, 1, 2)),
    ]
    .map(|decided| decided.err());

    // then
    assert_eq!(
        refusals,
        [
            Some(AttemptRejection::DirectivePending),
            Some(AttemptRejection::DirectiveNotPending),
            Some(AttemptRejection::NotAdopted),
            Some(AttemptRejection::DirectiveNotSent),
            Some(AttemptRejection::DeadlineNotReached),
            Some(AttemptRejection::OutcomeUnknown),
        ]
    );
}

#[test]
fn should_time_out_only_a_sent_directive_when_its_deadline_passes() {
    // given: the clone issued with its deadline at 60 s, held unsent long past it
    let (held, _) = reach(&cloning());

    // when: timed out while held; then sent at 3,600 s with a fresh deadline
    let while_held = apply(&held, timeout_at(3_600_000, 1));
    let (sent_late, events) =
        apply(&held, saga(sent(1, 3_660_000))).unwrap_or_else(|r| panic!("{r:?}"));
    let repeat = apply(&sent_late, saga(sent(1, 3_700_000)));
    let before_new = apply(&sent_late, timeout_at(3_659_999, 1));
    let after_new = apply(&sent_late, timeout_at(3_660_000, 1));
    let answered = apply(&reach(&booting()).0, saga(sent(1, 60_000)));

    // then: never Unknown while held; the deadline runs from the send; tries unchanged
    assert_eq!(while_held.err(), Some(AttemptRejection::DirectiveNotSent));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveSent(..)]
    ));
    assert_eq!(sent_late.tries, held.tries);
    assert!(sent_late.pending.is_some_and(|p| p.sent
        && p.deadline == mayfly_domain::Deadline::at(mayfly_domain::Millis::new(3_660_000))));
    assert!(repeat.is_ok_and(|(state, events)| events.is_empty() && state == sent_late));
    assert_eq!(before_new.err(), Some(AttemptRejection::DeadlineNotReached));
    assert!(after_new.is_ok_and(|(_, events)| matches!(
        events.as_slice(),
        [AttemptEvent::DirectiveOutcomeUnknown(..)]
    )));
    assert_eq!(answered.err(), Some(AttemptRejection::DirectiveNotPending));
}

#[test]
fn should_wait_for_adoption_when_a_timeout_comes_from_a_newer_run() {
    // given
    let (cloning, _) = reach(&cloning());
    let newer = mayfly_control_domain::Command::new(
        mayfly_domain::CommandId::from_u128(0xC2),
        mayfly_domain::Millis::new(60_000),
        mayfly_domain::Epoch::new(2),
        SAGA,
        AttemptCommand::RecordDirectiveTimeout {
            directive_id: directive(1),
        },
    );

    // when
    let decided = apply(&cloning, newer);

    // then
    assert_eq!(decided.err(), Some(AttemptRejection::NotAdopted));
}

/// `Adopt` under run epoch 2, issued at `at_ms`.
fn adopt_at(at_ms: u64) -> Step {
    mayfly_control_domain::Command::new(
        mayfly_domain::CommandId::from_u128(0xC3),
        mayfly_domain::Millis::new(at_ms),
        mayfly_domain::Epoch::new(2),
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    )
}

#[test]
fn should_make_a_sent_directive_unknown_when_its_attempt_is_adopted() {
    // given: the clone sent under run 1, unanswered when the run died
    let (sent_clone, _) = reach(&then(cloning(), [sent(1, 600_000)]));

    // when: the next run adopts it, long before the clone's deadline
    let (adopted, events) = apply(&sent_clone, adopt_at(5_000)).unwrap_or_else(|r| panic!("{r:?}"));
    let timed_out = apply(&adopted, timeout_at(600_000, 1));
    let listed = apply(
        &adopted,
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
    let absent = apply(&adopted, at(2, SAGA, observe_in(2, Fact::VmAbsent)));

    // then: Unknown from the adoption's time; the inventory resolves it either way, and the
    // retry after an absence keeps the name and generation (I13)
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::AttemptAdopted(..),
            AttemptEvent::DirectiveOutcomeUnknown(unknown),
        ] if unknown.directive_id == directive(1)
            && unknown.since == mayfly_domain::Millis::new(5_000)
    ));
    assert_eq!(adopted.phase, Phase::Cloning);
    assert_eq!(
        next_step(&adopted),
        SagaStep::Idle,
        "no deadline to wait for"
    );
    assert_eq!(timed_out.err(), Some(AttemptRejection::StaleRun));
    let (booting, _) = listed.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(booting.phase, Phase::Booting);
    assert_eq!(booting.instance_id, Some(instance()));
    assert_eq!(booting.pending, None);
    let (backed_off, _) = absent.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        backed_off.phase,
        Phase::Backoff {
            stage: Stage::Clone,
            ..
        }
    ));
    assert!(matches!(
        next_step(&backed_off),
        SagaStep::Issue(DirectiveKind::CloneVm)
    ));
    assert_eq!(backed_off.identity, sent_clone.identity);
}

#[test]
fn should_keep_a_held_directive_in_flight_when_its_attempt_is_adopted() {
    // given: the clone issued and never recorded sent (held by the relay) when the run died
    let (held, _) = reach(&cloning());

    // when
    let (adopted, events) = apply(&held, adopt_at(5_000)).unwrap_or_else(|r| panic!("{r:?}"));

    // then: still in flight, for the relay to send under the new epoch
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::AttemptAdopted(..)]
    ));
    assert!(
        adopted
            .pending
            .is_some_and(|p| p.outcome == Outcome::InFlight && !p.sent)
    );
    assert_eq!(adopted.epoch, mayfly_domain::Epoch::new(2));
}

/// A retirement requested while activating, after a restart orphaned the handle; then the
/// fresh verification of the new epoch is refused, so the attempt backs off with the request
/// still waiting for its deregistration.
fn retirement_waiting_in_backoff() -> AttemptState {
    let mut path = jit_issued();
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
        AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        },
    ));
    path.push(at(2, SAGA, issue(5)));
    path.push(at(
        2,
        SAGA,
        observe_in(
            2,
            Fact::DirectiveRefused {
                directive_id: directive(5),
                reason: RefusalReason::EffectFailed,
            },
        ),
    ));
    reach(&path).0
}

#[test]
fn should_retire_when_a_retirement_is_confirmed_after_the_attempt_backed_off() {
    // given
    let waiting = retirement_waiting_in_backoff();
    // when
    let confirmed = apply(&waiting, at(2, SAGA, AttemptCommand::ConfirmRetirement));
    // then
    assert_eq!(
        (waiting.phase, waiting.retirement_requested),
        (
            Phase::Backoff {
                stage: Stage::Activate,
                n: 1
            },
            Some(RetireReason::Surplus)
        )
    );
    let (retired, events) = confirmed.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        (
            retired.phase,
            retired.retirement_requested,
            retired.retire_reason
        ),
        (Phase::Retiring, None, Some(RetireReason::Surplus))
    );
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::AttemptRetired(..)]
    ));
}

#[test]
fn should_withdraw_when_a_busy_answer_arrives_after_the_attempt_backed_off() {
    // given
    let waiting = retirement_waiting_in_backoff();
    // when
    let withdrawn = apply(&waiting, at(2, SAGA, AttemptCommand::WithdrawRetirement));
    // then
    let (state, _) = withdrawn.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(state.phase, Phase::Backoff { .. }));
    assert_eq!(state.retirement_requested, None);
}

#[test]
fn should_retire_when_a_retirement_is_confirmed_after_the_runner_exited() {
    // given: a launch of unknown outcome, the retirement requested, then the runner exits
    let (waiting, _) = reach(&then(
        jit_issued(),
        [
            issue(5),
            observe(Fact::RunnerLaunchUnknown {
                directive_id: directive(5),
            }),
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JitPresumedLeaked,
            },
            observe(Fact::RunnerExited { code: 1 }),
        ],
    ));
    // when
    let confirmed = apply(&waiting, saga(AttemptCommand::ConfirmRetirement));
    // then
    assert_eq!(
        (waiting.phase, waiting.retirement_requested),
        (Phase::Finished, Some(RetireReason::JitPresumedLeaked))
    );
    let (retired, _) = confirmed.unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        (retired.phase, retired.retire_reason),
        (Phase::Retiring, Some(RetireReason::JitPresumedLeaked))
    );
}

fn request_in_epoch_2(reason: RetireReason) -> Step {
    at(2, SAGA, AttemptCommand::RequestRetirement { reason })
}

#[test]
fn should_wait_for_the_deregistration_when_a_retirement_is_requested_in_backoff_holding_a_registration()
 {
    // given
    let (backoff, _) = reach(&backoff_holding_registration());
    // when
    let requested = apply(&backoff, request_in_epoch_2(RetireReason::Surplus));
    // then: no AttemptRetired, so no stop is issued before P11's deregistration answers
    assert!(matches!(
        (backoff.phase, backoff.jit),
        (
            Phase::Backoff {
                stage: Stage::Activate,
                ..
            },
            Jit::Taken(..)
        )
    ));
    let (waiting, events) = requested.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::RetirementRequested(..)]
    ));
    assert!(matches!(waiting.phase, Phase::Backoff { .. }));
    assert_eq!(waiting.retirement_requested, Some(RetireReason::Surplus));
}

#[test]
fn should_refuse_a_second_request_when_a_retirement_waits_in_backoff() {
    // given
    let (backoff, _) = reach(&backoff_holding_registration());
    let (waiting, _) = apply(&backoff, request_in_epoch_2(RetireReason::Surplus))
        .unwrap_or_else(|r| panic!("{r:?}"));
    // when
    let again = apply(&waiting, request_in_epoch_2(RetireReason::Drain));
    // then
    assert_eq!(code(again), Some("already_retiring"));
}

#[test]
fn should_not_retry_the_stage_when_a_retirement_waits_in_backoff() {
    // given
    let (backoff, _) = reach(&backoff_holding_registration());
    let (waiting, _) = apply(&backoff, request_in_epoch_2(RetireReason::Surplus))
        .unwrap_or_else(|r| panic!("{r:?}"));
    // when
    let retried = apply(&waiting, at(2, SAGA, issue(7)));
    // then: the stage is retried only once the retirement is withdrawn
    assert_eq!(code(retried), Some("nothing_to_issue"));
    let (withdrawn, _) = apply(&waiting, at(2, SAGA, AttemptCommand::WithdrawRetirement))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let (_, events) = apply(&withdrawn, at(2, SAGA, issue(7))).unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        issued_kind(&events),
        Some(DirectiveKind::VerifyGuest)
    ));
}

#[test]
fn should_request_the_retirement_when_the_activation_budget_is_spent_holding_a_registration() {
    // given: the second fresh verification (the budget is 2) is refused
    let (retrying, _) = reach(&then_in_epoch_2(backoff_holding_registration(), issue(7)));
    // when
    let spent = apply(
        &retrying,
        at(
            2,
            SAGA,
            observe_in(
                2,
                Fact::DirectiveRefused {
                    directive_id: directive(7),
                    reason: RefusalReason::EffectFailed,
                },
            ),
        ),
    );
    // then: it backs off and waits for the deregistration instead of retiring at once
    let (waiting, events) = spent.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::DirectiveRefused(..),
            AttemptEvent::AttemptBackedOff(..),
            AttemptEvent::RetirementRequested(..)
        ]
    ));
    assert_eq!(
        waiting.retirement_requested,
        Some(RetireReason::StageFailed)
    );
    let (retired, _) = apply(&waiting, at(2, SAGA, AttemptCommand::ConfirmRetirement))
        .unwrap_or_else(|r| panic!("{r:?}"));
    assert_eq!(
        (retired.phase, retired.retire_reason),
        (Phase::Retiring, Some(RetireReason::StageFailed))
    );
}

/// Negative control of the two tests above: without a registration (no JIT issued), a spent
/// activation retires at once and a retirement requested in Backoff does too, as before.
#[test]
fn should_retire_at_once_when_the_activation_budget_is_spent_without_a_registration() {
    // given: a fresh verification refused twice before any JIT was issued
    let refused = |n| {
        observe(Fact::DirectiveRefused {
            directive_id: directive(n),
            reason: RefusalReason::EffectFailed,
        })
    };
    let (backoff, _) = reach(&then(activating(), [issue(4), refused(4)]));
    let (retrying, _) = reach(&then(activating(), [issue(4), refused(4), issue(5)]));
    // when
    let requested = apply(
        &backoff,
        saga(AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        }),
    );
    let spent = apply(&retrying, saga(refused(5)));
    // then
    assert!(matches!(
        (backoff.phase, backoff.jit),
        (
            Phase::Backoff {
                stage: Stage::Activate,
                ..
            },
            Jit::None
        )
    ));
    let (_, events) = requested.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::AttemptRetired(..)]
    ));
    let (retired, events) = spent.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::DirectiveRefused(..),
            AttemptEvent::AttemptRetired(..)
        ]
    ));
    assert_eq!(retired.retire_reason, Some(RetireReason::StageFailed));
}

fn then_in_epoch_2(mut path: Vec<Step>, body: AttemptCommand) -> Vec<Step> {
    path.push(at(2, SAGA, body));
    path
}

#[test]
fn should_refuse_a_confirmation_when_the_vm_was_lost_while_a_retirement_waited() {
    // given
    let (lost, _) = reach(&then(
        listening(),
        [
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Surplus,
            },
            observe(Fact::VmAbsent),
        ],
    ));
    // when
    let confirmed = apply(&lost, saga(AttemptCommand::ConfirmRetirement));
    // then
    assert_eq!(lost.phase, Phase::Lost);
    assert_eq!(code(confirmed), Some("no_retirement_requested"));
}

#[test]
fn should_stop_a_quarantined_vm_only_after_the_deregistration_when_a_runner_may_be_registered() {
    // given: a listening runner quarantined (ADR 0076)
    let (held, history) = reach(&quarantined_registered());
    // when
    let early = apply(&held, saga(issue(10)));
    let confirmed = apply(&held, saga(AttemptCommand::ConfirmRetirement));
    let (cleared, confirmation) = confirmed.unwrap_or_else(|r| panic!("{r:?}"));
    let stop = apply(&cleared, saga(issue(10)));
    // then
    assert!(matches!(
        history.last(),
        Some(AttemptEvent::StopDeregistrationRequested(..))
    ));
    assert_eq!(held.stop_deregistration, StopDeregistration::Requested);
    assert_eq!(next_step(&held), SagaStep::Idle);
    assert_eq!(code(early), Some("nothing_to_issue"));
    assert!(matches!(
        confirmation.as_slice(),
        [AttemptEvent::StopDeregistrationConfirmed(..)]
    ));
    assert!(matches!(cleared.phase, Phase::Quarantined { .. }));
    assert_eq!(cleared.retire_reason, None);
    assert!(matches!(
        stop.map(|(_, events)| issued_kind(&events)),
        Ok(Some(DirectiveKind::StopVm { .. }))
    ));
}

#[test]
fn should_keep_a_quarantined_vm_running_when_github_answers_busy_for_its_deregistration() {
    // given: a job runs on the quarantined VM's runner (ADR 0076)
    let (busy_answer, _) = reach(&quarantined_busy());
    // when
    let under_job = apply(&busy_answer, saga(issue(10)));
    let confirmed = apply(&busy_answer, saga(AttemptCommand::ConfirmRetirement));
    let exited = apply(&busy_answer, saga(observe(Fact::RunnerExited { code: 0 })));
    let (after_exit, _) = exited.unwrap_or_else(|r| panic!("{r:?}"));
    let stop = apply(&after_exit, saga(issue(10)));
    // then
    assert_eq!(
        busy_answer.stop_deregistration,
        StopDeregistration::RefusedBusy
    );
    assert!(busy_answer.vm_running);
    assert_eq!(code(under_job), Some("nothing_to_issue"));
    assert_eq!(code(confirmed), Some("no_retirement_requested"));
    assert!(matches!(after_exit.phase, Phase::Quarantined { .. }));
    assert!(matches!(
        stop.map(|(_, events)| issued_kind(&events)),
        Ok(Some(DirectiveKind::StopVm { .. }))
    ));
}

#[test]
fn should_deregister_before_the_stop_when_a_listening_runner_s_vm_is_listed_mismatched() {
    // given: a listening runner, and another VM listed under its name (instance id differs)
    let (held, _) = reach(&listening());

    // when
    let mismatched = apply(
        &held,
        saga(observe(Fact::VmPresent {
            instance_id: other_instance(),
            running: true,
        })),
    );
    let (quarantined, events) = mismatched.unwrap_or_else(|r| panic!("{r:?}"));
    let early = apply(&quarantined, saga(issue(10)));

    // then: quarantined for the mismatch, and the stop waits for the deregistration (ADR 0076)
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::AttemptQuarantined(..),
            AttemptEvent::StopDeregistrationRequested(..)
        ]
    ));
    assert!(matches!(
        quarantined.phase,
        Phase::Quarantined {
            reason: QuarantineReason::ProviderIdentityMismatch,
            ..
        }
    ));
    assert_eq!(
        quarantined.stop_deregistration,
        StopDeregistration::Requested
    );
    assert_eq!(code(early), Some("nothing_to_issue"));
}

#[test]
fn should_close_and_end_the_wait_when_a_quarantined_vm_vanishes_before_its_deregistration() {
    // given: quarantine stops waiting for the deregistration, unanswered and answered busy
    let states = [
        reach(&quarantined_registered()).0,
        reach(&quarantined_busy()).0,
    ];

    // when
    let vanished: Vec<_> = states
        .iter()
        .map(|state| apply(state, saga(observe(Fact::VmAbsent))))
        .collect();

    // then: the desync closes the attempt; nothing is left to stop, so nothing is waited for,
    // a late answer from P11 confirms nothing, and `Close` follows (the model's `vanish`)
    for result in vanished {
        let (state, events) = result.unwrap_or_else(|r| panic!("{r:?}"));
        assert!(
            matches!(events.as_slice(), [AttemptEvent::VmVanished(..)]),
            "{events:?}"
        );
        assert_eq!(
            (state.phase, state.vanished, state.pending),
            (Phase::Lost, Some(VanishDiscovery::Inventory), None)
        );
        assert_eq!(state.stop_deregistration, StopDeregistration::NotNeeded);
        assert!(apply(&state, saga(AttemptCommand::ConfirmRetirement)).is_err());
        assert_eq!(next_step(&state), SagaStep::Close);
    }
}

#[test]
fn should_keep_waiting_when_the_deregistration_of_a_quarantine_stop_is_not_answered() {
    // given: GitHub cannot be reached, so P11 records no answer; the daemon restarts meanwhile
    let mut path = quarantined_registered();
    path.push(at(
        2,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(9),
        },
    ));
    // when
    let (adopted, _) = reach(&path);
    // then: the VM keeps running and nothing stops it; the quarantine holds its capacity
    assert_eq!(adopted.stop_deregistration, StopDeregistration::Requested);
    assert!(adopted.vm_running);
    assert_eq!(next_step(&adopted), SagaStep::Idle);
    assert_eq!(
        code(apply(&adopted, at(2, SAGA, issue(10)))),
        Some("nothing_to_issue")
    );
}

#[test]
fn should_stop_a_quarantined_vm_at_once_when_no_runner_can_be_registered_in_it() {
    // given: negative controls of ADR 0076: no JIT was ever issued, or the runner exited
    let (unregistered, unregistered_history) = reach(&quarantined());
    let (exited, exited_history) = reach(&then(
        finished(),
        [AttemptCommand::Quarantine {
            reason: QuarantineReason::ForensicRetention,
        }],
    ));
    // when
    let stops: Vec<Option<DirectiveKind>> = [&unregistered, &exited]
        .into_iter()
        .map(|state| {
            apply(state, saga(issue(10)))
                .ok()
                .and_then(|(_, events)| issued_kind(&events))
        })
        .collect();
    // then
    for history in [&unregistered_history, &exited_history] {
        assert!(
            !history
                .iter()
                .any(|e| matches!(e, AttemptEvent::StopDeregistrationRequested(..))),
            "{history:?}"
        );
    }
    assert!(
        stops
            .iter()
            .all(|kind| matches!(kind, Some(DirectiveKind::StopVm { .. }))),
        "{stops:?}"
    );
}

#[test]
fn should_request_the_stop_deregistration_when_quarantined_during_a_pending_retirement() {
    // given: a retirement waits for P11 when the attempt is quarantined (DEC-06F, the model's
    // `quarantineDuringPendingRetirementTest`): the stop's request is the new key P11 answers,
    // so a busy answer to the retirement's own request cannot withdraw the stop
    let (waiting, _) = reach(&then(
        listening(),
        [AttemptCommand::RequestRetirement {
            reason: RetireReason::Surplus,
        }],
    ));
    // when
    let quarantined = apply(
        &waiting,
        saga(AttemptCommand::Quarantine {
            reason: QuarantineReason::ForensicRetention,
        }),
    );
    // then
    let (state, events) = quarantined.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(waiting.retirement_requested.is_some());
    assert!(matches!(
        events.as_slice(),
        [
            AttemptEvent::AttemptQuarantined(..),
            AttemptEvent::StopDeregistrationRequested(..)
        ]
    ));
    assert_eq!(state.retirement_requested, None);
    assert_eq!(state.stop_deregistration, StopDeregistration::Requested);
    assert_eq!(
        code(apply(&state, saga(issue(10)))),
        Some("nothing_to_issue")
    );
}

#[test]
fn should_request_the_deregistration_once_when_a_quarantined_attempt_is_quarantined_again() {
    // given: the quarantined runner's VM replaced behind its back (ADR 0026), seen by the
    // inventory: the case gains its reason, and the request already made is not repeated
    let (held, _) = reach(&quarantined_registered());
    // when
    let seen = apply(
        &held,
        saga(observe(Fact::VmPresent {
            instance_id: mayfly_domain::ProviderInstanceId::new("02:00:00:00:00:99")
                .unwrap_or_else(|e| panic!("{e:?}")),
            running: true,
        })),
    );
    // then
    let (state, events) = seen.unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::AttemptQuarantined(..)]
    ));
    assert_eq!(state.stop_deregistration, StopDeregistration::Requested);
}

#[test]
fn should_hold_an_unsent_delete_across_the_adoption_when_the_cleanup_is_held_first() {
    // given: the delete issued and never recorded sent when the run died
    let (unsent, _) = reach(&deleting());

    // when: start-up holds the cleanup under the new run's epoch, then adopts
    let (held, hold_events) = apply(&unsent, at(2, Actor::Startup, AttemptCommand::HoldCleanup))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let (adopted, adopt_events) = apply(
        &held,
        at(
            2,
            Actor::Startup,
            AttemptCommand::Adopt {
                inventory_ref: event(3),
            },
        ),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let issued = apply(&adopted, at(2, SAGA, issue(9)));
    let (released, _) = apply(
        &adopted,
        at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then: held before the adoption, which keeps the unsent delete in flight; nothing issued
    // while held; released, the same delete is still the one pending, for the relay to send
    assert!(matches!(
        hold_events.as_slice(),
        [AttemptEvent::CleanupHeld(..)]
    ));
    assert!(held.cleanup_held);
    assert_eq!(held.epoch, unsent.epoch, "the hold adopts nothing");
    assert!(matches!(
        adopt_events.as_slice(),
        [AttemptEvent::AttemptAdopted(..)]
    ));
    assert!(adopted.cleanup_held);
    assert!(
        adopted
            .pending
            .is_some_and(|p| p.directive_id == directive(8)
                && p.outcome == Outcome::InFlight
                && !p.sent)
    );
    assert_eq!(next_step(&adopted), SagaStep::Idle);
    assert_eq!(code(issued), Some("directive_pending"));
    assert!(!released.cleanup_held);
    assert_eq!(released.pending, adopted.pending);
    assert_eq!(reach(&held_unsent_delete_adopted()).0, adopted);
}

#[test]
fn should_issue_no_delete_while_the_cleanup_is_held_when_an_adopted_delete_was_read_not_applied() {
    // given: the delete sent before the restart, held, adopted (Unknown), and the inventory
    // listing the VM (not applied)
    let (unknown, _) = reach(&held_delete_adopted());
    let (not_applied, _) = reach(&held_delete_not_applied());

    // when
    let issued = apply(&not_applied, at(2, SAGA, issue(9)));
    let (released_unknown, _) = apply(
        &unknown,
        at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let (released, events) = apply(
        &not_applied,
        at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then: neither the hold nor the release moves an Unknown delete (I10); while held,
    // nothing is issued; once released, the delete is issued again with the recorded proof
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
    assert!(matches!(
        released_unknown.pending.map(|p| p.outcome),
        Some(Outcome::Unknown { .. })
    ));
    assert_eq!(not_applied.phase, Phase::Deleting);
    assert_eq!(not_applied.pending, None);
    assert_eq!(next_step(&not_applied), SagaStep::Idle);
    assert_eq!(code(issued), Some("cleanup_held"));
    assert!(matches!(
        events.as_slice(),
        [AttemptEvent::CleanupReleased(..)]
    ));
    match next_step(&released) {
        SagaStep::Issue(DirectiveKind::DeleteVm { proof }) => {
            assert_eq!(proof.instance_id, instance());
        }
        other => panic!("not a delete: {other:?}"),
    }
}

#[test]
fn should_drop_an_unknown_outcome_and_issue_nothing_when_the_attempt_is_given_up() {
    // given
    let (unknown, _) = reach(&unknown_clone());
    let (reserved, _) = reach(&started());

    // when: given up by start-up under the next run's epoch
    let (lost, events) = apply(&unknown, at(2, Actor::Startup, AttemptCommand::Abandon))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let refused = [
        code(apply(
            &reserved,
            at(1, Actor::Startup, AttemptCommand::Abandon),
        )),
        code(apply(&unknown, at(1, OPERATOR, AttemptCommand::Abandon))),
        code(apply(&lost, at(2, Actor::Startup, AttemptCommand::Abandon))),
    ];

    // then
    assert_eq!(events.len(), 1);
    assert_eq!(lost.phase, Phase::Lost);
    assert!(lost.pending.is_none() && !lost.vm_running);
    assert_eq!(issuable(&lost), Ok(None));
    assert_eq!(
        refused,
        [
            Some("nothing_to_abandon"),
            Some("startup_only"),
            Some("terminal")
        ]
    );
}

#[test]
fn should_change_nothing_when_an_answer_or_a_listing_comes_late_for_a_given_up_attempt() {
    // given: given up with its clone unanswered
    let (unknown, _) = reach(&unknown_clone());
    let (lost, _) = apply(&unknown, at(2, Actor::Startup, AttemptCommand::Abandon))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let late = [
        Fact::VmCloned {
            directive_id: directive(1),
            instance_id: instance(),
        },
        Fact::DirectiveRefused {
            directive_id: directive(1),
            reason: RefusalReason::EffectFailed,
        },
        Fact::VmPresent {
            instance_id: instance(),
            running: true,
        },
        Fact::VmAbsent,
        Fact::NotBegun {
            directive_id: directive(1),
        },
    ];

    for fact in late {
        // when
        let after = apply(&lost, at(2, SAGA, observe_in(2, fact.clone())));

        // then: refused, or recorded without a change to what the attempt is
        if let Ok((after, _)) = after {
            assert_eq!(after.phase, Phase::Lost, "{fact:?}");
            assert!(after.pending.is_none() && !after.vm_running, "{fact:?}");
            assert!(after.stalled.is_none(), "{fact:?}");
            assert_eq!(issuable(&after), Ok(None), "{fact:?}");
        }
    }
}

#[test]
fn should_hold_only_a_deleting_cleanup_when_a_hold_is_asked_elsewhere() {
    // given
    let (prepared, _) = reach(&prepared());
    let (retiring, _) = reach(&retiring());
    let (deleting, _) = reach(&deleting());
    let (held, _) = apply(
        &deleting,
        at(1, Actor::Startup, AttemptCommand::HoldCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let (adopted, _) = reach(&held_delete_adopted());

    // when
    let outcomes = [
        code(apply(
            &prepared,
            at(1, Actor::Startup, AttemptCommand::HoldCleanup),
        )),
        code(apply(
            &retiring,
            at(1, Actor::Startup, AttemptCommand::HoldCleanup),
        )),
        code(apply(
            &held,
            at(1, Actor::Startup, AttemptCommand::HoldCleanup),
        )),
        code(apply(
            &deleting,
            at(1, Actor::Startup, AttemptCommand::ReleaseCleanup),
        )),
        code(apply(
            &held,
            at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
        )),
        code(apply(
            &adopted,
            at(1, Actor::Startup, AttemptCommand::HoldCleanup),
        )),
    ];

    // then: only a deleting cleanup, once; a release needs a hold and the attempt adopted
    // under the release's run; an older run is refused (I18)
    assert_eq!(
        outcomes,
        [
            Some("no_cleanup_to_hold"),
            Some("no_cleanup_to_hold"),
            Some("no_cleanup_to_hold"),
            Some("cleanup_not_held"),
            Some("not_adopted"),
            Some("stale_run"),
        ]
    );
}

#[test]
fn should_refuse_a_hold_or_release_when_the_actor_is_not_startup() {
    // given: a deleting attempt, and the same attempt with its cleanup held by start-up
    let (deleting, _) = reach(&deleting());
    let (held, _) = apply(
        &deleting,
        at(1, Actor::Startup, AttemptCommand::HoldCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // when: the saga, a policy or an operator asks for a hold or a release
    let outcomes = [
        code(apply(&deleting, saga(AttemptCommand::HoldCleanup))),
        code(apply(
            &deleting,
            at(1, OPERATOR, AttemptCommand::HoldCleanup),
        )),
        code(apply(&held, saga(AttemptCommand::ReleaseCleanup))),
        code(apply(
            &held,
            at(1, OPERATOR, AttemptCommand::ReleaseCleanup),
        )),
    ];

    // then: only start-up holds or releases a cleanup; there is no operator release
    assert_eq!(outcomes, [Some("startup_only"); 4]);
    assert!(held.cleanup_held);
}

#[test]
fn should_keep_the_cleanup_held_when_a_held_attempt_is_quarantined_and_resolved() {
    // given: a held cleanup whose sent delete the inventory read not applied
    let (held, _) = reach(&held_delete_not_applied());

    // when: it is quarantined, and an operator resolves the case
    let (quarantined, _) = apply(
        &held,
        at(
            2,
            OPERATOR,
            AttemptCommand::Quarantine {
                reason: QuarantineReason::ForensicRetention,
            },
        ),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let (resolved, _) = apply(
        &quarantined,
        at(2, OPERATOR, AttemptCommand::ResolveQuarantine),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then: the hold survives both, so nothing is issued until start-up releases it; there is no
    // operator release
    assert!(quarantined.cleanup_held && resolved.cleanup_held);
    assert_eq!(next_step(&quarantined), SagaStep::Idle);
    assert_eq!(next_step(&resolved), SagaStep::Idle);
    assert_eq!(
        code(apply(
            &resolved,
            at(2, OPERATOR, AttemptCommand::ReleaseCleanup)
        )),
        Some("startup_only")
    );
    let (released, _) = apply(
        &resolved,
        at(2, Actor::Startup, AttemptCommand::ReleaseCleanup),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    assert!(matches!(
        next_step(&released),
        SagaStep::Issue(DirectiveKind::DeleteVm { .. })
    ));
}

/// A launch sent with its deadline at 60 s, which nothing answered (CP-17).
fn unanswered_launch() -> Vec<Step> {
    let mut path = then(jit_issued(), [issue(5), sent(5, 60_000)]);
    path.push(timeout_at(60_000, 5));
    path
}

fn leaked() -> AttemptCommand {
    AttemptCommand::RequestRetirement {
        reason: RetireReason::JitPresumedLeaked,
    }
}

/// Start-up of run `epoch` adopts the attempt.
fn adopts(epoch: u64) -> Step {
    at(
        epoch,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: event(3),
        },
    )
}

#[test]
fn should_retire_an_unanswered_launch_only_on_the_removals_answer_when_a_retirement_waits() {
    // given
    let (unanswered, _) = reach(&unanswered_launch());

    // when: the removal answered with no retirement asked for; then one asked for, tried to be
    // confirmed by a command, and the removal's answer
    let unasked = apply(&unanswered, saga(observe(Fact::RunnerRemoved)));
    let (waiting, asked) = apply(&unanswered, saga(leaked())).expect("asked");
    let confirmed = apply(&waiting, saga(AttemptCommand::ConfirmRetirement));
    let next = next_step(&waiting);
    let (retired, events) = apply(&waiting, saga(observe(Fact::RunnerRemoved))).expect("removed");

    // then: the request leaves the launch pending and stops nothing; only the answer goes on, and
    // no event says how the launch ended
    assert_eq!(unasked.err(), Some(AttemptRejection::NoRetirementRequested));
    assert!(matches!(asked[..], [AttemptEvent::RetirementRequested(..)]));
    assert_eq!(waiting.pending, unanswered.pending);
    assert_eq!(confirmed.err(), Some(AttemptRejection::OutcomeUnknown));
    assert!(!matches!(next, SagaStep::Issue(..)), "{next:?}");
    assert!(matches!(events[..], [AttemptEvent::AttemptRetired(..)]));
    assert_eq!((retired.phase, retired.pending), (Phase::Retiring, None));
}

#[test]
fn should_keep_an_unanswered_launch_pending_when_github_answers_busy_again_and_again() {
    // given: the runner of a launch nobody answered runs a job, which the attempt cannot bind
    let (unanswered, _) = reach(&unanswered_launch());
    let bound = apply(
        &unanswered,
        saga(AttemptCommand::BindJob {
            request_id: RunnerRequestId(7),
        }),
    );

    // when: each removal is answered busy, so each request is withdrawn
    let mut state = unanswered.clone();
    for _ in 0..3 {
        let (asked, _) = apply(&state, saga(leaked())).expect("asked");
        let (left, _) = apply(&asked, saga(AttemptCommand::WithdrawRetirement)).expect("busy");
        state = left;
    }

    // then
    assert!(bound.is_err());
    assert_eq!(state, unanswered);
}

#[test]
fn should_wait_for_github_when_the_vm_of_an_unanswered_launch_is_seen_stopped() {
    // given: a launch cut short by its deadline, and one by a restart
    let (timed_out, _) = reach(&unanswered_launch());
    let mut cut_off = then(jit_issued(), [issue(5), sent(5, 60_000)]);
    cut_off.push(adopts(2));
    let (cut_off, _) = reach(&cut_off);

    for (epoch, state) in [(1, timed_out), (2, cut_off)] {
        let see = |fact| at(epoch, SAGA, observe_in(epoch, fact));

        // when: the provider reports the VM stopped, then GitHub that it removed the runner
        let (stopped, recorded) = apply(&state, see(Fact::VmObservedStopped)).expect("the stop");
        let ask = AttemptCommand::RequestRetirement {
            reason: RetireReason::JitPresumedLeaked,
        };
        let (asked, _) = apply(&stopped, at(epoch, SAGA, ask)).expect("the request");
        let (_, removed) = apply(&asked, see(Fact::RunnerRemoved)).expect("the answer");

        // then: the stop is recorded and retires nothing; the answer does
        assert!(matches!(
            recorded[..],
            [AttemptEvent::VmObservedStopped(..)]
        ));
        assert_eq!(stopped.phase, state.phase);
        assert_eq!(stopped.pending, state.pending);
        assert!(matches!(removed[..], [AttemptEvent::AttemptRetired(..)]));
    }
}

#[test]
fn should_settle_an_unanswered_launch_when_its_runner_is_seen_exiting() {
    // given: a launch cut short by its deadline, and one by a restart, which orphaned its handle
    let exit = |epoch| {
        at(
            epoch,
            SAGA,
            observe_in(epoch, Fact::RunnerExited { code: 0 }),
        )
    };
    let (timed_out, _) = reach(&unanswered_launch());
    let mut cut_off = then(jit_issued(), [issue(5), sent(5, 60_000)]);
    cut_off.push(adopts(2));
    let (cut_off, _) = reach(&cut_off);

    // when
    let (first, taken) = apply(&timed_out, exit(1)).expect("the exit");
    let (second, launched) = apply(&cut_off, exit(2)).expect("the exit");

    // then: a runner that ended was started, and the attempt is finished
    assert!(matches!(
        taken[..],
        [
            AttemptEvent::JitHandleTaken(..),
            AttemptEvent::RunnerLaunched(..),
            AttemptEvent::RunnerExited(..)
        ]
    ));
    assert!(matches!(
        launched[..],
        [
            AttemptEvent::RunnerLaunched(..),
            AttemptEvent::RunnerExited(..)
        ]
    ));
    for state in [first, second] {
        assert_eq!((state.phase, state.pending), (Phase::Finished, None));
    }
}

#[test]
fn should_keep_the_retirement_of_an_unanswered_launch_when_the_daemon_restarts_again() {
    // given: a launch the first restart cut off, whose retirement the second run asked for
    let mut path = then(jit_issued(), [issue(5), sent(5, 60_000)]);
    path.push(adopts(2));
    path.push(at(2, SAGA, leaked()));
    let (asked, _) = reach(&path);

    // when: a restart between the request and GitHub's answer, which the third run gives; one of
    // a run the attempt has not reached; and a restart between that answer and the stop
    let early = apply(&asked, at(3, SAGA, observe_in(3, Fact::RunnerRemoved)));
    let (waiting, _) = apply(&asked, adopts(3)).expect("adopted");
    let (retired, _) =
        apply(&waiting, at(3, SAGA, observe_in(3, Fact::RunnerRemoved))).expect("removed");
    let (after, _) = apply(&retired, adopts(4)).expect("adopted");

    // then: neither the request nor the unknown is lost, and the stop's stage goes on
    assert_eq!(early.err(), Some(AttemptRejection::NotAdopted));
    assert_eq!(waiting.pending, asked.pending);
    assert_eq!(
        waiting.retirement_requested,
        Some(RetireReason::JitPresumedLeaked)
    );
    assert_eq!((after.phase, after.pending), (Phase::Retiring, None));
    assert!(matches!(next_step(&after), SagaStep::Issue(..)));
}
