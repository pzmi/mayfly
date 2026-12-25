//! The breaker policy over a real store (P15, CP-06; component level): what it counts on the
//! pool of each attempt, once, and what trips the breaker. F36's bound is here; the terms and
//! the admission it closes are P4's (`tests/store/terms.rs`) and the reconciler's.

use mayfly_control::breaker::{BreakerPolicy, count_of};
use mayfly_control::delivery::{ConsumerError, DeliveryConfig, DeliveryWorker};
use mayfly_control::store::{Clock as _, NoNotifier, Outcome};
use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::{AttemptCommand, Fact, RefusalReason, RetireReason, Stage};
use mayfly_control_domain::pool::{Pool, PoolCommand, PoolEvent, terms};
use mayfly_control_domain::registration::RegistrationRejection;
use mayfly_domain::{Epoch, EventId, Millis, PoolName, Sample};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::delivery::MemoryLedger;
use mayfly_testkit::failing::{FailingAttempts, WINDOW, attempt_stream, image};
use mayfly_testkit::fleet::EPOCH;
use mayfly_testkit::journal::MemoryJournal;

type Policy<'s> = BreakerPolicy<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier>;

const fn policy(w: &FailingAttempts) -> Policy<'_> {
    BreakerPolicy::new(&w.store, EPOCH)
}

/// Delivers every event of attempts `ns`, in the order given.
fn deliver(w: &FailingAttempts, ns: &[u128]) {
    for n in ns {
        for event in w.stream(&attempt_stream(*n)) {
            assert_eq!(w.deliver(&policy(w), &event), Ok(()));
        }
    }
}

/// How many failures the pool ever counted.
fn counted(w: &FailingAttempts) -> usize {
    w.pool_events()
        .iter()
        .filter(|e| matches!(e, PoolEvent::AttemptFailureCounted(_)))
        .count()
}

fn tripped(w: &FailingAttempts, n: u8) -> bool {
    w.breaker(&image(n)).tripped_at.is_some()
}

#[test]
fn should_derive_the_golden_id_when_an_event_id_is_given() {
    // given: SHA-256 of the domain tag, the part's length and the event id, computed outside Rust
    let event = EventId::from_u128(0xe1);

    // when
    let command = count_of(event);

    // then
    assert_eq!(command.to_string(), "aec93edc4a7c6a868d4374faa8540597");
}

#[test]
fn should_trip_the_breaker_when_two_vms_vanish_inside_the_window() {
    // given: a threshold of two, and two listening attempts of one image
    let mut w = FailingAttempts::new(2);
    for n in [1, 2] {
        w.boot(n, image(1));
        w.serve(n);
    }
    let open = terms(&w.pool()).map(|t| t.open);

    // when: their VMs vanish, the second just inside the window
    w.observe(1, Fact::VmAbsent);
    deliver(&w, &[1]);
    let after_one = tripped(&w, 1);
    w.clock.advance(Millis::new(WINDOW.get() - 1));
    w.observe(2, Fact::VmAbsent);
    deliver(&w, &[2]);

    // then: the second trips it, under the stage they vanished in, and the pool's terms close
    assert!(!after_one);
    assert!(tripped(&w, 1));
    assert!(
        w.pool_events().iter().all(
            |e| !matches!(e, PoolEvent::AttemptFailureCounted(f) if f.stage != Stage::Activate)
        )
    );
    assert_eq!(open, Some(true));
    assert_eq!(terms(&w.pool()).map(|t| t.open), Some(false));
}

#[test]
fn should_not_trip_when_two_vms_vanish_a_window_apart() {
    // given
    let mut w = FailingAttempts::new(2);
    for n in [1, 2] {
        w.boot(n, image(1));
    }

    // when
    w.observe(1, Fact::VmAbsent);
    w.clock.advance(WINDOW);
    w.observe(2, Fact::VmAbsent);
    deliver(&w, &[1, 2]);

    // then
    assert!(!tripped(&w, 1));
    assert_eq!(counted(&w), 2);
}

#[test]
fn should_trip_the_breaker_when_unbound_exits_reach_the_threshold_in_the_window() {
    // given: the default threshold of three
    let mut w = FailingAttempts::new(3);

    for n in [1, 2, 3] {
        assert!(!tripped(&w, 1));
        // when
        w.boot(n, image(1));
        w.serve(n);
        w.exit_unbound(n);
        deliver(&w, &[n]);
    }

    // then
    assert!(tripped(&w, 1));
}

#[test]
fn should_not_count_when_the_attempt_ended_without_failing() {
    // given: a threshold of one, so a single count would trip
    let mut w = FailingAttempts::new(1);
    for n in 1..=5 {
        w.boot(n, image(1));
        w.serve(n);
    }

    // when: a short job read within the grace
    w.observe(1, Fact::RunnerExited { code: 0 });
    w.read_job(1);
    w.ask(1, RetireReason::GuestDied);
    w.attempt(1, AttemptCommand::ConfirmRetirement);
    // a job read after the grace asked, before the runner was deregistered
    w.observe(2, Fact::RunnerExited { code: 0 });
    w.ask(2, RetireReason::VmStopped);
    w.read_job(2);
    w.attempt(2, AttemptCommand::ConfirmRetirement);
    // a drain's retirement of an exited runner
    w.observe(3, Fact::RunnerExited { code: 1 });
    w.ask(3, RetireReason::Drain);
    w.attempt(3, AttemptCommand::ConfirmRetirement);
    // a VM seen stopped
    w.observe(4, Fact::VmObservedStopped);
    // recovery's retirement of a stopped VM, whose exit is read while it waits
    w.ask(5, RetireReason::VmStopped);
    w.observe(5, Fact::RunnerExited { code: 1 });
    w.attempt(5, AttemptCommand::ConfirmRetirement);
    deliver(&w, &[1, 2, 3, 4, 5]);

    // then
    assert_eq!(counted(&w), 0);
    assert!(!tripped(&w, 1));
}

#[test]
fn should_bound_the_attempts_of_a_broken_image_when_they_all_fail() {
    // given: F36, an image whose guests never verify, beside a sound one that failed once
    let mut w = FailingAttempts::new(3);
    w.boot(9, image(2));
    w.fail_stage(9);
    deliver(&w, &[9]);

    // when: attempts start while the breaker is closed, as admission allows
    let mut started = 0;
    for n in 1..=8 {
        if tripped(&w, 1) {
            break;
        }
        w.boot(n, image(1));
        w.fail_stage(n);
        deliver(&w, &[n]);
        started += 1;
    }

    // then: three attempts, and the other image's breaker holds its own failure only
    assert_eq!(started, 3);
    assert!(!tripped(&w, 2));
    assert_eq!(w.breaker(&image(2)).failures.len(), 1);
}

#[test]
fn should_count_once_when_a_failure_is_delivered_again_after_a_reset() {
    // given: a rejected guest that tripped a threshold of one, and an operator's reset
    let mut w = FailingAttempts::new(1);
    w.boot(1, image(1));
    w.reject_guest(1);
    deliver(&w, &[1]);
    assert!(tripped(&w, 1));
    w.reset(image(1));

    // when: the crash before the checkpoint delivers it again, later and to the next run too,
    // then its VM vanishes
    w.clock.advance(Millis::new(1));
    deliver(&w, &[1]);
    let next = BreakerPolicy::new(&w.store, Epoch::new(2));
    for event in w.stream(&attempt_stream(1)) {
        assert_eq!(w.deliver(&next, &event), Ok(()));
    }
    w.observe(1, Fact::VmAbsent);
    deliver(&w, &[1]);

    // then
    assert_eq!(counted(&w), 1);
    assert!(!tripped(&w, 1));
}

#[test]
fn should_count_by_the_time_of_the_failure_when_the_delivery_comes_late() {
    // given: two failures a window apart, read together by a daemon started much later
    let mut w = FailingAttempts::new(2);
    w.boot(1, image(1));
    w.boot(2, image(1));
    w.fail_stage(1);
    w.clock.advance(WINDOW);
    w.fail_stage(2);
    w.clock.advance(WINDOW);

    // when: the newer stream first
    deliver(&w, &[2, 1]);

    // then
    assert!(!tripped(&w, 1));
}

#[test]
fn should_not_trip_when_the_failures_are_read_long_after_they_happened() {
    // given: six failures together, and a daemon that first reads them sixty days later
    let mut w = FailingAttempts::new(3);
    for n in 1..=6 {
        w.boot(n, image(1));
        w.fail_stage(n);
    }
    w.clock.advance(Millis::new(60 * 24 * 3_600_000));

    // when
    deliver(&w, &[1, 2, 3, 4, 5, 6]);
    let old = (counted(&w), tripped(&w, 1));
    for n in [7, 8, 9] {
        w.boot(n, image(1));
        w.fail_stage(n);
        deliver(&w, &[n]);
    }

    // then: the old ones count nothing, and a fresh burst still trips
    assert_eq!(old, (0, false));
    assert_eq!(counted(&w), 3);
    assert!(tripped(&w, 1));
}

#[test]
fn should_keep_the_first_answer_when_the_clock_moves_before_a_redelivery() {
    // given: a failure counted at once, and one first read when it was too old
    let mut w = FailingAttempts::new(3);
    w.boot(1, image(1));
    w.boot(2, image(1));
    w.fail_stage(1);
    deliver(&w, &[1]);
    w.fail_stage(2);
    let failed_at = w.clock.now();
    w.clock.advance(Millis::new(WINDOW.get() + 1));
    deliver(&w, &[2]);
    let first = w.pool_events();

    // when: both again, now, and after the clock went back to when they failed
    deliver(&w, &[1, 2]);
    w.clock.set(failed_at);
    deliver(&w, &[1, 2]);

    // then
    assert_eq!(counted(&w), 1);
    assert_eq!(w.pool_events(), first);
}

#[test]
fn should_count_only_what_was_tried_when_the_host_declines_or_a_launch_fails() {
    // given: a threshold of one, so a single count would trip
    let mut w = FailingAttempts::new(1);
    for n in 1..=4 {
        w.boot(n, image(1));
    }

    // when: no room for a stage, no launch in safe mode, a quarantined VM removed by hand
    w.refuse_stage(1, [RefusalReason::InsufficientResources; 2]);
    w.refuse_launch(2, RefusalReason::SafeMode);
    w.quarantine(3);
    w.observe(3, Fact::VmAbsent);
    deliver(&w, &[1, 2, 3]);
    let declined = counted(&w);
    w.refuse_launch(4, RefusalReason::EffectFailed);
    deliver(&w, &[4]);

    // then: only the launch that was tried
    assert_eq!(declined, 0);
    assert_eq!(counted(&w), 1);
    assert!(tripped(&w, 1));
}

/// Attempt `n`'s runner removed by its id and its retirement confirmed.
fn remove_and_retire(w: &mut FailingAttempts, n: u128) {
    w.deregister(n);
    w.attempt(n, AttemptCommand::ConfirmRetirement);
}

#[test]
fn should_bound_the_attempts_when_every_launch_is_of_unknown_outcome() {
    // given: an image whose launcher takes its config and breaks, so nobody knows that it failed
    let mut w = FailingAttempts::new(3);

    // when: attempts start while the breaker is closed, as admission allows
    let mut started = 0;
    for n in 1..=8 {
        if tripped(&w, 1) {
            break;
        }
        w.boot(n, image(1));
        w.lose_launch(n);
        w.ask(n, RetireReason::JitPresumedLeaked);
        remove_and_retire(&mut w, n);
        deliver(&w, &[n]);
        started += 1;
    }

    // then
    assert_eq!(started, 3);
    assert_eq!(counted(&w), 3);
}

#[test]
fn should_bound_the_attempts_when_every_guest_is_given_up() {
    // given: an image whose guests answer nothing (CP-17)
    let mut w = FailingAttempts::new(3);

    // when: attempts start while the breaker is closed, as admission allows
    let mut started = 0;
    for n in 1..=8 {
        if tripped(&w, 1) {
            break;
        }
        w.boot(n, image(1));
        w.leave_guest_unanswered(n);
        w.give_guest_up(n);
        deliver(&w, &[n]);
        started += 1;
    }

    // then: each counted once, by the giving up and not again by its retirement
    assert_eq!(started, 3);
    assert_eq!(counted(&w), 3);
}

#[test]
fn should_trip_at_the_third_launch_when_restarts_cut_them_off_and_no_job_is_known() {
    // given: CP-17, four launches cut off by a restart before their answer; the first runner had a
    // job (rule 5 of CP-06: "a launch that was cut off or timed out counts too")
    let mut w = FailingAttempts::new(3);
    for n in 1..=4 {
        w.boot(n, image(1));
        w.cut_launch_off(n);
        w.ask(n, RetireReason::JitPresumedLeaked);
    }
    w.read_job(1);

    // when: GitHub removed the runners one after the other
    let mut seen = Vec::new();
    for n in 1..=4 {
        w.deregister(n);
        w.runner_removed(n);
        deliver(&w, &[n]);
        seen.push((counted(&w), tripped(&w, 1)));
    }

    // then
    assert_eq!(seen, [(0, false), (1, false), (2, false), (3, true)]);
}

#[test]
fn should_not_count_an_unknown_launch_when_its_runner_took_a_job() {
    // given: a threshold of one; the job is read before the retirement, or while it waits
    let mut w = FailingAttempts::new(1);
    for n in [1, 2] {
        w.boot(n, image(1));
        w.lose_launch(n);
    }

    // when
    w.read_job(1);
    w.ask(1, RetireReason::JitPresumedLeaked);
    w.ask(2, RetireReason::JitPresumedLeaked);
    w.read_job(2);
    for n in [1, 2] {
        remove_and_retire(&mut w, n);
    }
    deliver(&w, &[1, 2]);

    // then
    assert_eq!(counted(&w), 0);
}

#[test]
fn should_refuse_a_late_job_when_the_unknown_launch_was_counted() {
    // given: an unknown launch counted at a threshold of one
    let mut w = FailingAttempts::new(1);
    w.boot(1, image(1));
    w.lose_launch(1);
    w.ask(1, RetireReason::JitPresumedLeaked);
    remove_and_retire(&mut w, 1);
    deliver(&w, &[1]);
    let first = w.pool_events();

    // when: its `JobStarted` comes after the runner was removed, and the events again
    let late = w.offer_job(1);
    deliver(&w, &[1]);

    // then: refused, so the count and the trip stand as they were
    assert!(
        matches!(
            late,
            Outcome::Refused {
                rejection: RegistrationRejection::Terminal,
                ..
            }
        ),
        "{late:?}"
    );
    assert_eq!(counted(&w), 1);
    assert!(tripped(&w, 1));
    assert_eq!(w.pool_events(), first);
}

#[test]
fn should_leave_the_failure_to_the_newer_run_when_the_pool_moved_past_this_one() {
    // given: a run that ended, and the pool already commanded by the next
    let mut w = FailingAttempts::new(1);
    w.boot(1, image(1));
    w.fail_stage(1);
    let old = BreakerPolicy::new(&w.store, Epoch::new(0));
    let event = w
        .stream(&attempt_stream(1))
        .pop()
        .unwrap_or_else(|| panic!("no events"));

    // when
    let by_old = w.deliver(&old, &event);
    let by_new = w.deliver(&policy(&w), &event);

    // then
    assert_eq!(by_old, Err(ConsumerError::new("stale_run")));
    assert_eq!(by_new, Ok(()));
    assert!(tripped(&w, 1));
}

#[test]
fn should_handle_the_failure_when_the_pool_is_decommissioned() {
    // given
    let mut w = FailingAttempts::new(1);
    w.boot(1, image(1));
    w.fail_stage(1);
    for body in [
        PoolCommand::StartPoolDrain,
        PoolCommand::CompletePoolDrain,
        PoolCommand::Decommission,
    ] {
        w.save::<Pool>(
            PoolName::sample().as_str(),
            Actor::Operator { uid: 501 },
            body,
        );
    }

    // when
    deliver(&w, &[1]);

    // then
    assert_eq!(counted(&w), 0);
}

#[test]
fn should_count_each_failure_when_the_delivery_worker_catches_up() {
    // given: failures recorded before the policy was ever registered
    let mut w = FailingAttempts::new(2);
    for n in [1, 2] {
        w.boot(n, image(1));
        w.fail_stage(n);
    }
    let clock = FakeClock::at(Millis::new(5_000));
    let worker = DeliveryWorker::new(
        w.journal.clone(),
        MemoryLedger::new(&w.journal, clock.clone()),
        SeededRng::new(3),
        clock,
        DeliveryConfig::default(),
    );

    // when
    let first = block_on(worker.catch_up(&policy(&w))).unwrap_or_else(|e| panic!("{e}"));
    let again = block_on(worker.catch_up(&policy(&w))).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert!(first.failed.is_empty() && again.failed.is_empty());
    assert!(tripped(&w, 1));
    assert_eq!(counted(&w), 2);
}
