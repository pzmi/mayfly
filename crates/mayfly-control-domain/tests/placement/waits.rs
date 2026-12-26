//! What a placement does about a host that declined, about tries that came to nothing, about what is
//! held back and about what is left behind (CP-26, `formal/placement.qnt`).

use mayfly_control_domain::capacity::Dimension;
use mayfly_control_domain::capacity::Footprint;
use mayfly_control_domain::placement::policy::{
    DueDirective, PlacementAction, PlacementView, PolicyInputs, Room, anchored, may_try, next_try,
    pin_marks, plan, wait_delay,
};
use mayfly_control_domain::placement::{
    EvictionScope, Pending, PendingOutcome, PlacementDirective, PlacementFailure, PlacementPhase,
    PlacementState, Stall, WaitReason, Waiting,
};
use mayfly_domain::{Deadline, DirectiveId, Epoch, Millis, Resources};

use super::policy::{host, inputs, mark, pin, placement};
use super::support::{
    EARLY, LATE, apply, at, auto, declined, digest, evict, evicted, id, issue, left_behind,
    materialised, not_applied, other_digest, outcome, pulled, reach, refresh, refused, request,
    runner, sent, then_unknown, to_materialised, to_refreshed, unknown, withdraw,
};

const GIB: u64 = 1 << 30;

fn next(state: &PlacementState, step: super::support::Step) -> PlacementState {
    apply(state, step).unwrap_or_else(|r| panic!("{r:?}")).0
}

fn tries(state: &PlacementState) -> Option<(u32, bool)> {
    state.stall.as_ref().map(|s| (s.tries, s.resting))
}

#[test]
fn should_keep_what_was_due_when_the_host_declines() {
    // given: a pull, and the first build
    let requested = vec![auto(request())];
    let pulled_image = vec![auto(request()), auto(issue()), auto(pulled())];
    let phases = [requested, pulled_image].map(|path| {
        let due = reach(path);

        // when: declined twice in a row
        let mut state = due.clone();
        for now in [EARLY, LATE] {
            state = next(&state, at(1, now, issue()));
            state = next(&state, at(1, now, sent()));
            state = next(&state, at(1, now, declined()));
        }

        // then: nothing failed, the same is due, and the wait is counted from the first
        assert_eq!((state.phase, state.failure), (due.phase, None));
        assert_eq!(state.wanted, due.wanted);
        assert_eq!(
            state.waiting,
            Some(Waiting {
                reason: WaitReason::InsufficientResources,
                dimension: Some(Dimension::Disk),
                since: Millis::new(EARLY),
                last: Millis::new(LATE),
                declines: 2,
                epoch: Epoch::new(1),
            })
        );
        assert_eq!(outcome(&state, auto(issue())), "accepted");
        state.phase
    });
    assert_eq!(phases, [PlacementPhase::Wanted, PlacementPhase::Pulled]);
}

#[test]
fn should_read_a_late_decline_as_not_applied_when_the_outcome_is_unknown() {
    // given
    let lost = reach(then_unknown(vec![auto(request())]));

    // when
    let late = next(&lost, at(1, LATE, declined()));
    let observed = next(&lost, at(1, LATE, not_applied()));

    // then: it says that nothing was done, as a listing would, and no decline is counted
    assert_eq!(late, observed);
    assert_eq!((late.waiting, late.phase), (None, PlacementPhase::Wanted));
}

#[test]
fn should_count_the_fruitless_tries_when_no_answer_comes_between() {
    // given: three pulls whose outcome was lost and which did nothing
    let mut state = reach([auto(request())]);
    let mut seen = Vec::new();
    for _ in 0..3 {
        state = then_unknown(Vec::new())
            .into_iter()
            .fold(state, |state, step| next(&state, step));
        seen.push(tries(&state));
        state = next(&state, auto(not_applied()));
        seen.push(tries(&state));
    }

    // when: the next one is answered
    let answered = next(&next(&state, auto(issue())), auto(pulled()));

    // then: issuing one ends the rest and keeps the count, and only an answer ends the count
    assert_eq!(
        seen,
        [
            None,
            Some((1, true)),
            Some((1, false)),
            Some((2, true)),
            Some((2, false)),
            Some((3, true)),
        ]
    );
    assert_eq!(answered.stall, None);
}

#[test]
fn should_take_back_only_what_was_not_sent_when_it_is_withdrawn() {
    // given: a pull and an eviction held, the same sent, and an eviction without its directive
    let pull = reach([auto(request()), auto(issue())]);
    let mut path = to_materialised();
    path.push(auto(evict(EvictionScope::Placement, 0)));
    let requested = reach(path);
    let eviction = next(&requested, auto(issue()));

    // when
    let pull_back = next(&pull, auto(withdraw(Some(id()))));
    let base_back = next(&eviction, auto(withdraw(Some(id()))));
    let unissued = next(&requested, auto(withdraw(None)));
    let after_sending = [&pull, &eviction]
        .map(|held| outcome(&next(held, auto(sent())), auto(withdraw(Some(id())))));

    // then: the placement stands as before, and what may have been done is never taken back
    assert_eq!(
        (pull_back.phase, pull_back.pending),
        (PlacementPhase::Wanted, None)
    );
    for state in [&base_back, &unissued] {
        assert_eq!(
            (state.phase, state.pending),
            (PlacementPhase::Materialised, None)
        );
        assert_eq!((state.base, state.eviction), (Some(runner(330)), None));
    }
    assert_eq!(after_sending, ["already_sent", "already_sent"]);
    assert_eq!(
        outcome(&unissued, auto(withdraw(None))),
        "nothing_to_withdraw"
    );
}

#[test]
fn should_fail_only_without_a_base_that_serves_when_something_is_left_behind() {
    // given: of unknown outcome, the first build, a refresh, the eviction of the previous base and
    // that of the only one
    let first = vec![auto(request()), auto(issue()), auto(pulled())];
    let mut refreshing = to_materialised();
    refreshing.push(auto(refresh(331)));
    let mut previous = to_refreshed();
    previous.push(auto(evict(EvictionScope::Previous, 0)));
    let mut only = to_materialised();
    only.push(auto(evict(EvictionScope::Placement, 0)));

    // when
    let [first, refreshing, previous, only] = [first, refreshing, previous, only]
        .map(|path| next(&reach(then_unknown(path)), auto(left_behind(Some(id())))));

    // then
    for (failed, version) in [(&first, 330), (&only, 330)] {
        assert_eq!(failed.phase, PlacementPhase::Failed);
        assert_eq!(
            failed.failure,
            Some(PlacementFailure::LeftBehind(runner(version)))
        );
        assert_eq!(failed.base, None);
    }
    assert_eq!(refreshing.phase, PlacementPhase::Materialised);
    assert_eq!(refreshing.base, Some(runner(330)));
    assert_eq!(refreshing.wanted, refreshing.base, "the refresh is dropped");
    assert_eq!(previous.phase, PlacementPhase::Materialised);
    assert_eq!(
        (previous.base, previous.previous),
        (Some(runner(331)), None)
    );
    for (state, version) in [
        (&first, 330),
        (&refreshing, 331),
        (&previous, 330),
        (&only, 330),
    ] {
        assert!(state.left_behind.contains(&runner(version)), "{state:?}");
        assert_eq!(state.pending, None);
    }
}

#[test]
fn should_forget_what_was_left_behind_when_a_base_is_built_there() {
    // given
    let path = vec![auto(request()), auto(issue()), auto(pulled())];
    let failed = next(&reach(then_unknown(path)), auto(left_behind(Some(id()))));

    // when: the operator removed it and requested the image again
    let built = [request(), issue(), pulled(), issue(), materialised()]
        .into_iter()
        .fold(failed, |state, body| next(&state, auto(body)));

    // then
    assert!(built.left_behind.is_empty());
    assert_eq!(built.phase, PlacementPhase::Materialised);
}

#[test]
fn should_give_up_the_base_when_its_refused_eviction_can_never_go() {
    // given: the host refused to evict the previous base
    let mut path = to_refreshed();
    path.extend([evict(EvictionScope::Previous, 0), issue(), refused()].map(auto));
    let kept = reach(path);

    // when: a listing shows it there and not `Ready`
    let given_up = next(&kept, auto(left_behind(None)));

    // then: until then it counts, and after it the other base can be evicted at once
    assert_eq!(kept.previous, Some(runner(330)));
    assert_eq!(tries(&kept), Some((1, true)));
    assert_eq!(
        (given_up.base, given_up.previous),
        (Some(runner(331)), None)
    );
    assert!(given_up.left_behind.contains(&runner(330)));
    assert_eq!(tries(&given_up), Some((1, false)));
    assert_eq!(
        outcome(&given_up, auto(left_behind(None))),
        "nothing_left_behind"
    );
}

#[test]
fn should_wait_one_two_then_five_minutes_when_a_try_comes_to_nothing() {
    // given
    let minutes = [1, 2, 3, 4, 100].map(|n| wait_delay(n).get() / 60_000);

    // when: a wait and a pace, just before and at their time, and with the clock set back
    let mut waits = placement("h1", digest(), PlacementPhase::Wanted);
    waits.waiting = Some(waiting(2, 1));
    let mut rests = placement("h1", digest(), PlacementPhase::Wanted);
    rests.stall = Some(Stall {
        tries: 3,
        at: Millis::new(LATE),
        resting: true,
    });
    let tries_at = |view: &PlacementView, now| {
        let mut given = inputs(vec![pin("mac", digest())], vec![view.clone()]);
        given.now = Millis::new(now);
        may_try(view, &given)
    };

    // then
    assert_eq!(minutes, [1, 2, 5, 5, 5]);
    for (view, delay) in [(&waits, 120_000), (&rests, 300_000)] {
        assert!(!tries_at(view, LATE + delay - 1));
        assert!(tries_at(view, LATE + delay));
        assert!(tries_at(view, LATE - 1), "the clock went back");
        assert_eq!(
            next_try(view.waiting, view.stall.as_ref()),
            Some(Millis::new(LATE + delay))
        );
    }
}

#[test]
fn should_skip_the_pace_when_a_pin_went_and_came_back() {
    // given: a pull that did nothing, issued for the pin of `mac`
    let mut view = placement("h1", digest(), PlacementPhase::Wanted);
    view.stall = Some(Stall {
        tries: 1,
        at: Millis::new(100_000),
        resting: true,
    });
    view.issued_for = Some(vec![mark("mac")]);
    let same = inputs(vec![pin("mac", digest())], vec![view.clone()]);

    // when: it is pinned anew, and another pool pins it too
    let mut anew = same.clone();
    anew.pins[0].revision = 7;
    let mut two = same.clone();
    two.pins.push(pin("linux", digest()));

    // then
    assert!(!may_try(&view, &same));
    assert!(may_try(&view, &anew));
    assert!(may_try(&view, &two));

    // when: the next try is issued for the new pin and does nothing either
    view.issued_for = Some(pin_marks(&anew.pins, &digest()));

    // then: once only
    assert!(!may_try(&view, &anew));
}

fn waiting(declines: u32, epoch: u64) -> Waiting {
    Waiting {
        reason: WaitReason::InsufficientResources,
        dimension: Some(Dimension::Disk),
        since: Millis::new(LATE),
        last: Millis::new(LATE),
        declines,
        epoch: Epoch::new(epoch),
    }
}

fn room(epoch: u64, report: u64, disk: u64) -> Room {
    Room {
        order: (Epoch::new(epoch), report),
        free: Footprint {
            resources: Resources::new(0, disk),
            ..Footprint::ZERO
        },
    }
}

/// `given` after a pass that read it under `room`.
fn seen_under(mut given: PolicyInputs, room: Room) -> PolicyInputs {
    given.rooms.insert(host("h1"), room);
    given.anchors = anchored(&given);
    given
}

#[test]
fn should_try_at_once_only_when_a_newer_report_shows_more_room() {
    // given: a decline read under report 5 with 10 GiB free, long before its delay is over
    let mut view = placement("h1", digest(), PlacementPhase::Wanted);
    view.waiting = Some(waiting(3, 1));
    let mut given = inputs(vec![pin("mac", digest())], vec![view.clone()]);
    given.now = Millis::new(LATE + 1);
    let given = seen_under(given, room(1, 5, 10 * GIB));

    // when
    let tries = [
        room(1, 5, 10 * GIB),
        room(1, 6, 10 * GIB),
        room(1, 6, 9 * GIB),
        room(1, 5, 11 * GIB),
        room(1, 6, 11 * GIB),
    ]
    .map(|room| may_try(&view, &seen_under(given.clone(), room)));

    // then: the same report, or a newer one without more, says nothing new
    assert_eq!(tries, [false, false, false, false, true]);
}

#[test]
fn should_wait_for_the_delay_when_the_free_disk_only_drifts() {
    // given: a decline for want of disk and one for want of memory, each read with 10 GiB free
    let tries = |dimension, more: u64| {
        let mut view = placement("h1", digest(), PlacementPhase::Wanted);
        view.waiting = Some(Waiting {
            dimension: Some(dimension),
            ..waiting(3, 1)
        });
        let report = |n, bytes| Room {
            order: (Epoch::new(1), n),
            free: Footprint {
                resources: Resources::new(bytes, bytes),
                ..Footprint::ZERO
            },
        };
        let mut given = inputs(vec![pin("mac", digest())], vec![view.clone()]);
        given.now = Millis::new(LATE + 1);
        let given = seen_under(given, report(5, 10 * GIB));
        may_try(&view, &seen_under(given, report(6, 10 * GIB + more)))
    };

    // when
    let disk = [1, GIB - 1, GIB].map(|more| tries(Dimension::Disk, more));
    let memory = tries(Dimension::Memory, 1);

    // then: what a job that ends frees is a step anyway, for the memory
    assert_eq!(disk, [false, false, true]);
    assert!(memory);
}

#[test]
fn should_ask_for_a_failed_image_once_more_when_it_is_pinned_anew() {
    // given: a failed placement whose latest directive was issued for the pin of `mac`, one whose base was
    // evicted while no pool pinned it, and one that an older build issued
    let failed = |issued_for| {
        let mut view = placement("h1", digest(), PlacementPhase::Failed);
        view.issued_for = issued_for;
        view
    };
    let (pinned, bare, old) = (
        failed(Some(vec![mark("mac")])),
        failed(Some(Vec::new())),
        failed(None),
    );
    let mut anew = pin("mac", digest());
    anew.revision = 7;
    let asks = |view: &PlacementView, pins: Vec<_>| {
        let mut given = inputs(pins, vec![view.clone()]);
        given.hosts.truncate(1);
        plan(&given)
            .iter()
            .any(|action| matches!(action, PlacementAction::Request { .. }))
    };

    // when
    let same = [&pinned, &old].map(|view| asks(view, vec![pin("mac", digest())]));
    let unpinned = [&pinned, &bare].map(|view| asks(view, Vec::new()));
    let again = [&pinned, &bare].map(|view| asks(view, vec![anew.clone()]));
    let two = failed(Some(vec![mark("lin"), mark("mac")]));
    let one_left = asks(&two, vec![pin("mac", digest())]);
    let once_issued = asks(
        &failed(Some(pin_marks(&[anew.clone()], &digest()))),
        vec![anew],
    );

    // then
    assert_eq!(same, [false, false]);
    assert_eq!(unpinned, [false, false]);
    assert_eq!(again, [true, true]);
    assert!(!one_left, "a pool that leaves the image is no new pin");
    assert!(!once_issued, "it failed again: once for each pin");
}

#[test]
fn should_try_once_when_the_run_that_was_declined_ended() {
    // given: declined in run 1, and this is run 2
    let mut view = placement("h1", digest(), PlacementPhase::Wanted);
    view.waiting = Some(waiting(3, 1));
    let mut given = inputs(vec![pin("mac", digest())], vec![view.clone()]);
    given.now = Millis::new(LATE + 1);
    given.run_epoch = Epoch::new(2);

    // when
    let tries = [room(1, 9, 50), room(2, 1, 0), room(2, 1, 1)]
        .map(|room| may_try(&view, &seen_under(given.clone(), room)));
    view.waiting = Some(waiting(4, 2));
    given.placements = vec![view.clone()];
    let declined_again = may_try(&view, &seen_under(given, room(2, 1, 1)));

    // then: a report of this run with any room is good for one try
    assert_eq!(tries, [false, false, true]);
    assert!(!declined_again);
}

#[test]
fn should_wait_for_the_delay_alone_when_the_reason_is_not_room() {
    // given
    let reasons = [
        WaitReason::SafeMode,
        WaitReason::DeadlineExpired,
        WaitReason::Busy,
    ];
    for reason in reasons {
        let mut view = placement("h1", digest(), PlacementPhase::Wanted);
        view.waiting = Some(Waiting {
            reason,
            dimension: None,
            ..waiting(1, 1)
        });
        let mut given = inputs(vec![pin("mac", digest())], vec![view.clone()]);
        given.now = Millis::new(LATE + 1);

        // when
        let given = seen_under(seen_under(given, room(1, 1, 0)), room(1, 2, 99));

        // then
        assert!(!may_try(&view, &given), "{reason:?}");
    }
}

fn held(directive: PlacementDirective) -> Pending {
    Pending {
        directive_id: DirectiveId::from_u128(9),
        directive,
        deadline: Deadline::at(Millis::new(200_000)),
        sent: false,
        sent_epoch: None,
        outcome: PendingOutcome::InFlight,
    }
}

#[test]
fn should_take_back_a_held_directive_when_the_pins_do_not_ask_for_it() {
    // given: each directive held, and an eviction not issued, with the image pinned and not
    let version = PlacementDirective::EvictImage {
        runner_version: runner(330),
    };
    let pull = PlacementDirective::PullImage;
    let evicting = |scope, pending| {
        let mut view = placement("h1", digest(), PlacementPhase::Evicting);
        view.base = Some(runner(330));
        view.eviction = Some(scope);
        view.pending = pending;
        view
    };
    let mut pulling = placement("h1", digest(), PlacementPhase::Pulling);
    pulling.pending = Some(held(pull));
    let only = evicting(EvictionScope::Placement, Some(held(version)));
    let unissued = evicting(EvictionScope::Placement, None);
    let previous = evicting(EvictionScope::Previous, Some(held(version)));
    let withdrawn = |view: &PlacementView, pinned: bool| {
        let image = if pinned { digest() } else { other_digest() };
        let given = inputs(vec![pin("mac", image)], vec![view.clone()]);
        plan(&given).into_iter().find_map(|action| match action {
            PlacementAction::Withdraw { directive_id, .. } => Some(directive_id),
            _ => None,
        })
    };

    // when
    let table = [&pulling, &only, &unissued, &previous]
        .map(|view| [true, false].map(|pinned| withdrawn(view, pinned)));

    // then: a pull goes with its pin, the eviction of the only base with a pin that came back, and
    // that of the previous base is wanted either way
    let id = Some(DirectiveId::from_u128(9));
    assert_eq!(
        table,
        [
            [None, Some(id)],
            [Some(id), None],
            [Some(None), None],
            [None, None],
        ]
    );
}

#[test]
fn should_leave_a_sent_directive_alone_when_the_pins_do_not_ask_for_it() {
    // given
    let mut view = placement("h1", digest(), PlacementPhase::Pulling);
    view.pending = Some(Pending {
        sent: true,
        ..held(PlacementDirective::PullImage)
    });

    // when
    let actions = plan(&inputs(vec![], vec![view]));

    // then
    assert_eq!(actions, vec![]);
}

#[test]
fn should_evict_the_previous_base_first_when_no_pool_pins_the_image() {
    // given
    let mut view = placement("h1", digest(), PlacementPhase::Materialised);
    view.previous = Some(runner(329));
    let scope_of = |view: PlacementView| match plan(&inputs(vec![], vec![view])).as_slice() {
        [PlacementAction::Evict { scope, .. }] => Some(*scope),
        _ => None,
    };

    // when
    let with_previous = scope_of(view.clone());
    view.previous = None;
    let alone = scope_of(view);

    // then
    assert_eq!(with_previous, Some(EvictionScope::Previous));
    assert_eq!(alone, Some(EvictionScope::Placement));
}

#[test]
fn should_issue_the_eviction_of_a_previous_base_when_its_image_is_pinned() {
    // given: asked for by the operator
    let mut view = placement("h1", digest(), PlacementPhase::Evicting);
    view.base = Some(runner(330));
    view.previous = Some(runner(329));
    view.eviction = Some(EvictionScope::Previous);
    let mut given = inputs(vec![pin("mac", digest())], vec![view]);
    given.hosts = vec![host("h1")];

    // when
    let actions = plan(&given);

    // then
    assert!(
        matches!(
            actions.as_slice(),
            [PlacementAction::Issue {
                kind: DueDirective::Evict,
                ..
            }]
        ),
        "{actions:?}"
    );
}

#[test]
fn should_make_the_base_serve_again_when_its_eviction_did_nothing() {
    // given
    let mut path = to_materialised();
    path.push(auto(evict(EvictionScope::Placement, 0)));
    let lost = reach(then_unknown(path));

    // when
    let settled = next(&lost, at(1, LATE, not_applied()));
    let gone = next(&lost, at(1, LATE, evicted()));
    let again = outcome(&lost, at(1, LATE, unknown()));

    // then: decided anew, since a pool may pin the image again by now
    assert_eq!(settled.phase, PlacementPhase::Materialised);
    assert_eq!((settled.base, settled.eviction), (Some(runner(330)), None));
    assert_eq!(gone.phase, PlacementPhase::Evicted);
    assert_eq!(again, "accepted");
}
