//! The placement's own rules (`doc/domain-model.md` §6.7, P17, ADRs 0030 and 0039): one pull per
//! host and digest, bases named by digest and runner version, eviction only unreferenced from
//! `Materialised`, the base pointer with its previous base for rollback, unknown outcomes (I10)
//! and the run-epoch fence (I18).

use mayfly_control_domain::Aggregate as _;
use mayfly_control_domain::image::base_name;
use mayfly_control_domain::placement::{
    EvictionScope, ImagePlacement, LossEvidence, PendingOutcome, PlacementCommand,
    PlacementDirective, PlacementEvent, PlacementPhase, placement_instance,
};
use mayfly_domain::HostId;
use mayfly_domain::Sample;

use super::support::{
    EARLY, LATE, POLICY, apply, at, auto, digest, evict, evicted, issue, lost, materialised,
    not_applied, outcome, pulled, reach, refresh, refused, request, runner, sent, to_materialised,
    to_refreshed, unknown,
};

fn issued(events: &[PlacementEvent]) -> Vec<PlacementDirective> {
    events
        .iter()
        .filter_map(|e| match e {
            PlacementEvent::PlacementDirectiveIssued(i) => Some(i.directive),
            _ => None,
        })
        .collect()
}

#[test]
fn should_pull_once_when_a_pull_is_pending_or_unknown() {
    // given
    let requested = reach([auto(request())]);
    let (pulling, first) = apply(&requested, auto(issue())).unwrap_or_else(|r| panic!("{r:?}"));
    let (sent_pull, _) = apply(&pulling, auto(sent())).unwrap_or_else(|r| panic!("{r:?}"));
    let (unknown_pull, _) =
        apply(&sent_pull, at(1, LATE, unknown())).unwrap_or_else(|r| panic!("{r:?}"));

    // when
    let while_in_flight = outcome(&pulling, auto(issue()));
    let while_unknown = outcome(&unknown_pull, auto(issue()));
    let (cleared, _) =
        apply(&unknown_pull, auto(not_applied())).unwrap_or_else(|r| panic!("{r:?}"));
    let (_, again) = apply(&cleared, auto(issue())).unwrap_or_else(|r| panic!("{r:?}"));

    // then: a second pull only once a complete listing showed the first did not apply
    assert_eq!(issued(&first), vec![PlacementDirective::PullImage]);
    assert_eq!(while_in_flight, "directive_pending");
    assert_eq!(while_unknown, "directive_pending");
    assert_eq!(cleared.phase, PlacementPhase::Wanted);
    assert_eq!(issued(&again), vec![PlacementDirective::PullImage]);
}

#[test]
fn should_record_nothing_when_the_digest_is_requested_again() {
    // given: every phase in which the placement is under way
    let paths = [
        vec![auto(request())],
        vec![auto(request()), auto(issue())],
        vec![auto(request()), auto(issue()), auto(pulled())],
        to_materialised(),
    ];
    for path in paths {
        let state = reach(path);

        // when
        let (_, events) = apply(&state, auto(request())).unwrap_or_else(|r| panic!("{r:?}"));

        // then
        assert!(events.is_empty(), "{:?} records {events:?}", state.phase);
    }
}

#[test]
fn should_name_the_base_by_digest_and_runner_version_when_materialising() {
    // given
    let state = reach(to_materialised());
    let refreshed = reach(to_refreshed());

    // when
    let name = state.base_name();
    let refreshed_name = refreshed.base_name();

    // then: `mfb-<digest12>-r<runner>`, distinct per runner version, a valid `mfb-*` base name
    assert_eq!(name.as_deref(), Some("mfb-000000000000-r2-330-0"));
    assert_eq!(refreshed_name.as_deref(), Some("mfb-000000000000-r2-331-0"));
    assert_eq!(
        base_name(&digest(), runner(330)),
        "mfb-000000000000-r2-330-0"
    );
    for n in [name, refreshed_name].into_iter().flatten() {
        assert!(n.len() <= 64);
        assert!(
            n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
    }
    assert_eq!(
        placement_instance(&HostId::sample(), &digest()),
        "host0-000000000000"
    );
}

#[test]
fn should_refuse_eviction_when_the_base_is_referenced() {
    // given
    let state = reach(to_materialised());

    // when
    let referenced = outcome(&state, auto(evict(EvictionScope::Placement, 1)));
    let unreferenced = outcome(&state, auto(evict(EvictionScope::Placement, 0)));

    // then
    assert_eq!(referenced, "base_referenced");
    assert_eq!(unreferenced, "accepted");
}

#[test]
fn should_refuse_eviction_when_the_placement_is_not_materialised() {
    // given: every phase before a base exists, and a materialised base with a refresh pending
    let paths = [
        vec![auto(request())],
        vec![auto(request()), auto(issue())],
        vec![auto(request()), auto(issue()), auto(pulled())],
        vec![auto(request()), auto(issue()), auto(refused())],
    ];
    let mut refreshing = to_materialised();
    refreshing.extend([auto(refresh(331)), auto(issue())]);

    // when
    let codes: Vec<String> = paths
        .into_iter()
        .map(|p| outcome(&reach(p), auto(evict(EvictionScope::Placement, 0))))
        .collect();
    let pending = outcome(&reach(refreshing), auto(evict(EvictionScope::Placement, 0)));

    // then
    assert!(codes.iter().all(|c| c == "not_materialised"), "{codes:?}");
    assert_eq!(pending, "directive_pending");
}

#[test]
fn should_keep_the_previous_base_when_a_refresh_is_materialised() {
    // given
    let state = reach(to_materialised());

    // when
    let refreshed = reach(to_refreshed());

    // then
    assert_eq!(state.base, Some(runner(330)));
    assert_eq!(state.previous, None);
    assert_eq!(refreshed.base, Some(runner(331)));
    assert_eq!(refreshed.previous, Some(runner(330)));
}

#[test]
fn should_point_back_at_the_previous_base_when_rolled_back() {
    // given
    let state = reach(to_refreshed());

    // when
    let (rolled, events) =
        apply(&state, auto(PlacementCommand::RollBackBase)).unwrap_or_else(|r| panic!("{r:?}"));
    let (forward, _) =
        apply(&rolled, auto(PlacementCommand::RollBackBase)).unwrap_or_else(|r| panic!("{r:?}"));

    // then: the pointer swaps and nothing is issued; rolling back again rolls forward
    assert_eq!(rolled.base, Some(runner(330)));
    assert_eq!(rolled.previous, Some(runner(331)));
    assert!(issued(&events).is_empty());
    assert_eq!(outcome(&rolled, auto(issue())), "nothing_to_issue");
    assert_eq!(forward.base, Some(runner(331)));
}

#[test]
fn should_refuse_a_refresh_when_the_previous_base_is_kept() {
    // given
    let state = reach(to_refreshed());

    // when
    let held = outcome(&state, auto(refresh(332)));
    let (released, _) = apply(&state, auto(evict(EvictionScope::Previous, 0)))
        .and_then(|(s, _)| apply(&s, auto(issue())))
        .and_then(|(s, _)| apply(&s, auto(evicted())))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let after_eviction = outcome(&released, auto(refresh(332)));

    // then: at most two bases per placement
    assert_eq!(held, "previous_base_held");
    assert_eq!(released.phase, PlacementPhase::Materialised);
    assert_eq!(released.base, Some(runner(331)));
    assert_eq!(released.previous, None);
    assert_eq!(after_eviction, "accepted");
}

#[test]
fn should_evict_the_previous_base_then_the_current_when_the_placement_is_evicted() {
    // given
    let mut steps = to_refreshed();
    steps.push(auto(evict(EvictionScope::Placement, 0)));
    let evicting = reach(steps);

    // when
    let (first_state, first) = apply(&evicting, auto(issue())).unwrap_or_else(|r| panic!("{r:?}"));
    let (between, _) = apply(&first_state, auto(evicted())).unwrap_or_else(|r| panic!("{r:?}"));
    let (second_state, second) = apply(&between, auto(issue())).unwrap_or_else(|r| panic!("{r:?}"));
    let (done, _) = apply(&second_state, auto(evicted())).unwrap_or_else(|r| panic!("{r:?}"));

    // then
    assert_eq!(
        issued(&first),
        vec![PlacementDirective::EvictImage {
            runner_version: runner(330)
        }]
    );
    assert_eq!(between.phase, PlacementPhase::Evicting);
    assert_eq!(
        issued(&second),
        vec![PlacementDirective::EvictImage {
            runner_version: runner(331)
        }]
    );
    assert_eq!(done.phase, PlacementPhase::Evicted);
    assert_eq!((done.base, done.previous), (None, None));
}

#[test]
fn should_leave_unknown_only_on_an_observation_when_a_pull_times_out() {
    // given: a pull held unsent, and the same pull sent
    let unsent = reach([auto(request()), auto(issue())]);
    let pulling = reach([auto(request()), auto(issue()), auto(sent())]);

    // when
    let held = outcome(&unsent, at(1, LATE, unknown()));
    let early = outcome(&pulling, auto(unknown()));
    let (unknown_pull, _) =
        apply(&pulling, at(1, LATE, unknown())).unwrap_or_else(|r| panic!("{r:?}"));
    let (again, repeat) =
        apply(&unknown_pull, at(1, LATE, unknown())).unwrap_or_else(|r| panic!("{r:?}"));
    let (answered, _) = apply(&unknown_pull, auto(pulled())).unwrap_or_else(|r| panic!("{r:?}"));

    // then: a directive held unsent did nothing, so it never times out (ADR 0025)
    assert_eq!(held, "not_sent");
    assert_eq!(early, "deadline_not_passed");
    assert_eq!(
        unknown_pull.pending.map(|p| p.outcome),
        Some(PendingOutcome::Unknown {
            since: mayfly_domain::Millis::new(LATE)
        })
    );
    assert!(repeat.is_empty());
    assert_eq!(again, unknown_pull);
    assert_eq!(
        outcome(&pulling, auto(not_applied())),
        "outcome_not_unknown"
    );
    assert_eq!(answered.phase, PlacementPhase::Pulled);
    assert_eq!(answered.pending, None);
}

#[test]
fn should_make_a_sent_directive_unknown_when_a_later_run_records_it() {
    // given: a pull and a materialisation, each sent in run epoch 1, before their deadlines
    let pull = reach([auto(request()), auto(issue()), auto(sent())]);
    let materialisation = reach([
        auto(request()),
        auto(issue()),
        auto(pulled()),
        auto(issue()),
        auto(sent()),
    ]);

    // when: the next run (epoch 2) records their outcomes unknown before the deadline
    let (pull_unknown, pull_events) =
        apply(&pull, at(2, EARLY, unknown())).unwrap_or_else(|r| panic!("{r:?}"));
    let (materialisation_unknown, _) =
        apply(&materialisation, at(2, EARLY, unknown())).unwrap_or_else(|r| panic!("{r:?}"));
    let same_run = outcome(&pull, at(1, EARLY, unknown()));

    // then: DP-08's decision B: no answer can come from the run that ended, so the outcome is
    // unknown at once, and only an observation makes it known again
    assert_eq!(same_run, "deadline_not_passed");
    assert!(matches!(
        pull_events.as_slice(),
        [
            PlacementEvent::PlacementEpochAdvanced(_),
            PlacementEvent::PlacementOutcomeUnknown(_)
        ]
    ));
    for state in [&pull_unknown, &materialisation_unknown] {
        assert_eq!(
            state.pending.map(|p| p.outcome),
            Some(PendingOutcome::Unknown {
                since: mayfly_domain::Millis::new(EARLY)
            })
        );
        assert_eq!(outcome(state, at(2, EARLY, issue())), "directive_pending");
    }
    assert_eq!(pull_unknown.phase, PlacementPhase::Pulling);
    assert_eq!(materialisation_unknown.phase, PlacementPhase::Pulled);
}

#[test]
fn should_refuse_an_unknown_outcome_at_a_later_run_when_the_directive_was_held() {
    // given: a pull issued in run epoch 1 and never sent (held: safe mode, or no session)
    let held = reach([auto(request()), auto(issue())]);

    // when
    let at_later_run = outcome(&held, at(2, EARLY, unknown()));
    let (resent, _) = apply(&held, at(2, EARLY, sent())).unwrap_or_else(|r| panic!("{r:?}"));

    // then: it did nothing, so it stays in flight, and the relay's send under the new run
    // records that run's epoch
    assert_eq!(at_later_run, "not_sent");
    let pending = resent
        .pending
        .unwrap_or_else(|| panic!("no pending directive"));
    assert_eq!(pending.outcome, PendingOutcome::InFlight);
    assert_eq!(pending.sent_epoch, Some(mayfly_domain::Epoch::new(2)));
    assert_eq!(
        outcome(&resent, at(2, EARLY, unknown())),
        "deadline_not_passed"
    );
}

#[test]
fn should_wait_for_the_deadline_at_a_later_run_when_the_send_recorded_no_epoch() {
    // given: a pull whose send was recorded by `PlacementDirectiveSent` v1 (the committed golden
    // payload, upcast on load to no recorded epoch), before its deadline at 60 s
    let issued = reach([auto(request()), auto(issue())]);
    let v1 = include_str!("../fixtures/events/placement_directive_sent/v1.json");
    let sent: PlacementEvent = mayfly_testkit::golden::decode("placement_directive_sent", 1, v1)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let sent_v1 = ImagePlacement::evolve(issued, &sent);

    // when
    let at_later_run = outcome(&sent_v1, at(2, EARLY, unknown()));
    let past_deadline = outcome(&sent_v1, at(2, LATE, unknown()));

    // then: with no epoch to tell the send older than the run, DP-08's decision B does not
    // apply, and the outcome becomes unknown only at the deadline, as before DP-08
    assert_eq!(sent_v1.pending.and_then(|p| p.sent_epoch), None);
    assert!(sent_v1.pending.is_some_and(|p| p.sent));
    assert_eq!(at_later_run, "deadline_not_passed");
    assert_eq!(past_deadline, "accepted");
}

#[test]
fn should_fail_the_placement_when_the_pull_drifts_or_is_refused() {
    // given
    let pulling = reach([auto(request()), auto(issue())]);

    // when
    let (drifted, _) = apply(
        &pulling,
        auto(PlacementCommand::RecordDrift {
            directive_id: super::support::id(),
            observed: super::support::other_digest(),
        }),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let (refused_state, _) = apply(&pulling, auto(refused())).unwrap_or_else(|r| panic!("{r:?}"));
    let retried = outcome(&drifted, auto(request()));

    // then
    assert_eq!(drifted.phase, PlacementPhase::Failed);
    assert_eq!(refused_state.phase, PlacementPhase::Failed);
    assert_eq!(retried, "accepted");
}

#[test]
fn should_refuse_an_older_run_epoch_when_a_newer_one_was_accepted() {
    // given
    let state = reach([auto(request()), at(3, EARLY, issue())]);

    // when
    let older = outcome(&state, at(2, EARLY, pulled()));
    let same = outcome(&state, at(3, EARLY, materialised()));

    // then
    assert_eq!(state.epoch.get(), 3);
    assert_eq!(older, "stale_run");
    assert_eq!(same, "not_pending");
    let _ = POLICY;
}

#[test]
fn should_refuse_another_digest_when_it_shares_the_twelve_digit_prefix() {
    // given: a placement of the all-zero digest; another digest with the same first twelve hex
    // digits names the same stream
    let state = reach(to_materialised());
    let twin =
        mayfly_domain::ImageDigest::new(&format!("sha256:{}{}", "0".repeat(12), "1".repeat(52)))
            .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        placement_instance(&HostId::sample(), &twin),
        placement_instance(&HostId::sample(), &digest())
    );

    // when
    let refused = outcome(
        &state,
        auto(PlacementCommand::RequestPlacement {
            host_id: HostId::sample(),
            digest: twin,
            runner_version: runner(330),
        }),
    );
    let other_runner = apply(
        &state,
        auto(PlacementCommand::RequestPlacement {
            host_id: HostId::sample(),
            digest: digest(),
            runner_version: runner(331),
        }),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then: the full digest is the proof; another runner version records nothing
    assert_eq!(refused, "placement_differs");
    assert!(other_runner.1.is_empty());
    assert_eq!(other_runner.0, state);
}

#[test]
fn should_pull_again_when_its_base_is_lost() {
    // given: a refreshed base with the previous one kept
    let state = reach(to_refreshed());

    // when: a later run's listing lacks the base
    let (next, _) = apply(&state, at(2, EARLY, lost(LossEvidence::LaterRun)))
        .unwrap_or_else(|r| panic!("{r:?}"));
    let issued = apply(&next, at(2, EARLY, issue()));

    // then
    assert_eq!(next.phase, PlacementPhase::Wanted);
    assert_eq!((next.base, next.previous, next.pending), (None, None, None));
    assert_eq!(next.wanted, Some(runner(331)));
    let pulls = issued.map(|(s, _)| s.pending.map(|p| p.directive));
    assert_eq!(pulls, Ok(Some(PlacementDirective::PullImage)));
}

#[test]
fn should_drop_a_held_directive_when_its_base_is_lost() {
    // given: a materialisation held unsent, and a refresh held over a base
    let mut refreshing = to_materialised();
    refreshing.extend([refresh(331), issue()].map(auto));
    let pulled_only = reach([request(), issue(), pulled(), issue()].map(auto));

    for state in [pulled_only, reach(refreshing)] {
        // when
        let after = apply(&state, at(2, EARLY, lost(LossEvidence::LaterRun)))
            .map(|(s, _)| (s.phase, s.pending));

        // then
        assert_eq!(after, Ok((PlacementPhase::Wanted, None)));
    }
}

#[test]
fn should_lose_nothing_when_the_listing_is_not_later_or_a_directive_was_sent() {
    // given
    let made = reach(to_materialised());
    let mut sent_path = to_materialised();
    sent_path.extend([refresh(331), issue(), sent()].map(auto));
    let in_flight = reach(sent_path);

    // when
    let same_run = outcome(&made, auto(lost(LossEvidence::LaterRun)));
    let confirmed = outcome(&made, auto(lost(LossEvidence::Confirmed)));
    let pulled_only = reach([request(), issue(), pulled()].map(auto));
    let image = outcome(&pulled_only, auto(lost(LossEvidence::Confirmed)));
    let over_sent = outcome(&in_flight, at(2, EARLY, lost(LossEvidence::Confirmed)));

    // then
    assert_eq!(same_run, "listing_not_later");
    assert_eq!(confirmed, "accepted");
    assert_eq!(image, "listing_not_later");
    assert_eq!(over_sent, "directive_pending");
}
