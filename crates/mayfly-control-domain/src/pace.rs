//! How often a pool is tried again on a host that keeps refusing it (CP-30, policy P5; ADR 0024).
//! After a refusal the reconciler's pass holds the whole host until a newer capacity report
//! ([`crate::reconcile`]). That paces a refused clone, which leaves the host as it was. A refused
//! start leaves a VM to delete, its deletion changes the data plane's ledger, and the report of it
//! ends the hold: without more, the next VM would be cloned, refused and deleted at once, for as long
//! as the host refuses while its report shows room.
//!
//! So a pool refused again soon after its last hold is also held back on that host by time: 30 s,
//! 1 min, then 2 min after each refusal, whatever the reports say, and then tried with one VM at a
//! time. The rules:
//!
//! - **The first refusal costs a report only.** One refusal is usually a race: the room went
//!   between the plan and the start.
//! - **Per pool, not per host.** Which VM a host refuses depends on its size and its guest OS, so
//!   the pools it was not asked for go on once it has reported.
//! - **One try, one step.** What is started together is refused together, twice each: refusals of
//!   attempts started before the last step lengthen nothing.
//! - **One VM a try.** From the second refusal in a row on, a next VM of the pool is reserved and
//!   started on the host only once the one started since the latest refused try became Prepared, is
//!   of unknown outcome or is gone ([`one_at_a_time`]; after a refused launch, below): the room that a
//!   report shows for eight costs one VM to disprove.
//!   A first refusal does not limit the next try: it would make a pool wait for a boot over a race
//!   that the newer report settled.
//! - **It ends** with a VM of the pool that became Prepared there, started since the latest step or
//!   refused at it and tried again; after a refused launch with a launch instead (below); or once
//!   the pool was free of any hold for 5 min. Every hold of the host begins those 5 min again, whichever
//!   pool it is for. The pass then forgets the pace, so a later hold for another pool's refusal does
//!   not bring it back. A report that shows new room does not end it: it is what each round of the
//!   loop brings. The pace so adds at most 2 min after a refusal; the host's hold for a report is
//!   separate, and may last longer.
//! - **A refused launch is another matter** (CP-23F). A host may be in time for each boot and for no
//!   launch, whose directive then expires. A VM that became Prepared says nothing of that: it would end
//!   the pace at every round, each of which costs a VM and a runner's registration at GitHub. So once a
//!   launch was refused, only a runner launched since ends the pace ([`launch_proves`]), and the one VM
//!   tried is under way until its runner is launched. A start refused in between keeps this. A pool
//!   without a job keeps at most that VM until 5 min passed without any hold of the host: for as long
//!   as another pool there is refused again and again.
//! - **A launch of unknown outcome is not waited for**, nor such a verification: it may stay unknown
//!   for good (CP-17). The next VM is then tried beside it. Each keeps its slot, so there are never
//!   more of them than slots.
//! - **Memory only.** A restart begins the schedule again: two tries at once, then 30 s.
//! - A wall clock set back to before the refusal ends the wait; set back within it, it costs at most
//!   one more wait ([`waits`]).
//!
//! Model: `formal/pace.qnt`, replayed over the real pass by `mayfly-conformance`'s `pace` driver.

use std::collections::BTreeSet;

use mayfly_domain::{AttemptId, Millis};

/// How long a pool is held back on a host after its second refusal in a row there.
pub const PACE_FIRST: Millis = Millis::new(30_000);

/// The longest it is held back after any refusal.
pub const PACE_MAX: Millis = Millis::new(120_000);

/// How long the pool must have been free of any hold for its next refusal to be a first one again.
pub const PACE_QUIET: Millis = Millis::new(300_000);

/// The pace of one pool on one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pace {
    /// How long it is held back after its latest refusal; zero after a first one.
    pub wait: Millis,
    /// When that ends.
    pub until: Millis,
    /// When a pass last saw it refused, or the host still held for a report.
    pub held: Millis,
    /// The pool's attempts already started on the host at the latest step.
    pub known: BTreeSet<AttemptId>,
    /// Those of them refused at that step or since: one that becomes Prepared after all proves the
    /// room as much as a new one.
    pub refused: BTreeSet<AttemptId>,
    /// Set by a refused launch (CP-23F): the pool's attempts whose runner was launched by then, which
    /// prove nothing; any other's launch ends the pace, and no Prepared VM does.
    pub launch: Option<BTreeSet<AttemptId>>,
}

/// What one pass read refused of one pool on a host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refused {
    /// The attempts.
    pub attempts: BTreeSet<AttemptId>,
    /// One of the refusals was of a launch.
    pub launch: bool,
}

/// The pool's attempts on the host when a pass reads refusals of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Present {
    /// Those started.
    pub started: BTreeSet<AttemptId>,
    /// Those of them whose runner was launched.
    pub launched: BTreeSet<AttemptId>,
}

/// Whether `pace` holds its pool back at `now`: from its refusal on, [`Pace::wait`] long. An instant
/// before the refusal is a clock set back, and holds nothing back; one within the wait is told from no
/// other, so a clock set back into it begins that part again. Pinned by
/// `tests::should_hold_nothing_back_when_the_clock_is_set_back_before_the_refusal`.
#[must_use]
pub fn waits(pace: &Pace, now: Millis) -> bool {
    now < pace.until && pace.until.get() - now.get() <= pace.wait.get()
}

/// Whether the pool was free of any hold on the host for [`PACE_QUIET`]: the pace is over.
#[must_use]
pub fn quiet(pace: &Pace, now: Millis) -> bool {
    now.get().saturating_sub(pace.until.max(pace.held).get()) >= PACE_QUIET.get()
}

/// Whether the pool is tried on the host with one VM at a time: refused at least twice in a row there.
/// A pass drops a pace that is over before it asks. Pinned by
/// `tests/reconcile.rs::should_try_one_vm_at_a_time_when_a_pool_was_refused_again`.
#[must_use]
pub fn one_at_a_time(pace: &Pace) -> bool {
    pace.wait.get() > 0
}

/// Whether `attempt` becoming Prepared ends the pace: no launch was refused, and it was started since
/// the latest step, or refused at it. One that ran before proves nothing about the room there is
/// since. Pinned by
/// `tests/reconcile.rs::should_try_the_pool_again_at_once_when_a_vm_that_was_tried_became_prepared`
/// and `should_keep_the_pace_when_a_vm_became_prepared_after_a_refused_launch`.
#[must_use]
pub fn proves_room(pace: &Pace, attempt: AttemptId) -> bool {
    pace.launch.is_none() && (!pace.known.contains(&attempt) || pace.refused.contains(&attempt))
}

/// Whether the launch of `attempt`'s runner ends the pace of a refused launch: it was not launched by
/// then, whenever its VM was started. Pinned by
/// `tests/reconcile.rs::should_end_the_pace_of_a_refused_launch_when_a_runner_was_launched_since`.
#[must_use]
pub fn launch_proves(pace: &Pace, attempt: AttemptId) -> bool {
    pace.launch
        .as_ref()
        .is_some_and(|before| !before.contains(&attempt))
}

/// The pace after a pass at `now` read `what` of the pool refused, `present` being its attempts on the
/// host, the refused ones among them. All that one pass reads is one refusal:
/// which came first is not known, and changes nothing. Pinned by
/// `tests::should_wait_ever_longer_up_to_the_longest_when_each_try_is_refused`,
/// `should_wait_no_longer_when_a_known_attempt_is_refused_again`,
/// `should_take_one_step_when_a_known_and_a_new_attempt_are_refused_together`,
/// `should_stay_the_pace_of_a_launch_when_a_start_is_refused_next` and
/// `should_begin_anew_when_the_pool_was_free_for_long`.
#[must_use]
pub fn refused(before: Option<&Pace>, what: &Refused, present: &Present, now: Millis) -> Pace {
    let launch = what.launch.then(|| present.launched.clone());
    let step = |wait: Millis, launch| Pace {
        wait,
        until: Millis::new(now.get().saturating_add(wait.get())),
        held: now,
        known: present.started.clone(),
        refused: what.attempts.clone(),
        launch,
    };
    match before {
        Some(pace) if !quiet(pace, now) => {
            if waits(pace, now) || what.attempts.is_subset(&pace.known) {
                let mut same = pace.clone();
                same.held = now;
                same.refused.extend(&what.attempts);
                same.launch = same.launch.or(launch);
                return same;
            }
            let doubled = Millis::new(pace.wait.get().saturating_mul(2));
            step(
                doubled.clamp(PACE_FIRST, PACE_MAX),
                pace.launch.clone().or(launch),
            )
        }
        _ => step(Millis::new(0), launch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_700_000_000_000;

    fn at(second: u64) -> Millis {
        Millis::new(START + second * 1_000)
    }

    fn ids(ids: &[u128]) -> BTreeSet<AttemptId> {
        ids.iter().map(|n| AttemptId::from_u128(*n)).collect()
    }

    /// The pace once `attempts`, of those `started`, were refused before their VMs were Prepared.
    fn refused(
        before: Option<&Pace>,
        attempts: &BTreeSet<AttemptId>,
        started: &BTreeSet<AttemptId>,
        now: Millis,
    ) -> Pace {
        let what = Refused {
            attempts: attempts.clone(),
            launch: false,
        };
        let present = Present {
            started: started.clone(),
            launched: BTreeSet::new(),
        };
        super::refused(before, &what, &present, now)
    }

    fn refuse(before: Option<&Pace>, n: u128, now: Millis) -> Pace {
        refused(before, &ids(&[n]), &ids(&[n]), now)
    }

    #[test]
    fn should_wait_ever_longer_up_to_the_longest_when_each_try_is_refused() {
        // given: a pool tried again as soon as it is not held back, and refused each time
        let (mut now, mut pace) = (at(0), None);

        // when
        let mut waits_s = Vec::new();
        for n in 1..=5 {
            let next = refuse(pace.as_ref(), n, now);
            waits_s.push(next.wait.get() / 1_000);
            now = next.until;
            assert!(!waits(&next, now));
            pace = Some(next);
        }

        // then
        assert_eq!(waits_s, [0, 30, 60, 120, 120]);
    }

    #[test]
    fn should_wait_no_longer_when_a_known_attempt_is_refused_again() {
        // given: the second try of a pool, two attempts started together, one refused
        let first = refuse(None, 1, at(0));
        let second = refused(Some(&first), &ids(&[2]), &ids(&[2, 3]), at(10));

        // when: the other is refused at once, and once more after the wait
        let at_once = refused(Some(&second), &ids(&[3]), &ids(&[2, 3]), at(11));
        let later = refused(Some(&at_once), &ids(&[3]), &ids(&[3]), at(60));

        // then
        assert_eq!(second.until, at(40));
        assert_eq!([at_once.until, later.until], [at(40); 2]);
        assert_eq!(later.held, at(60));
        assert_eq!((later.known, later.refused), (ids(&[2, 3]), ids(&[2, 3])));
    }

    #[test]
    fn should_take_one_step_when_a_known_and_a_new_attempt_are_refused_together() {
        // given: a pool refused once, two attempts of it started by then
        let first = refused(None, &ids(&[2]), &ids(&[1, 2]), at(0));

        // when: one of them is refused again, and one started since
        let second = refused(Some(&first), &ids(&[1, 3]), &ids(&[1, 2, 3]), at(10));

        // then: a second try refused, and either proves the room if it works after all
        assert_eq!((second.wait, second.until), (PACE_FIRST, at(40)));
        assert_eq!(second.refused, ids(&[1, 3]));
    }

    #[test]
    fn should_stay_the_pace_of_a_launch_when_a_start_is_refused_next() {
        // given: the launch of 2 refused, 1 running
        let what = Refused {
            attempts: ids(&[2]),
            launch: true,
        };
        let present = Present {
            started: ids(&[1, 2]),
            launched: ids(&[1]),
        };
        let first = super::refused(None, &what, &present, at(0));

        // when: the start of 3 is refused, or, after another refused start, that launch
        let second = refuse(Some(&first), 3, at(10));
        let late = super::refused(
            Some(&refused(None, &ids(&[3]), &ids(&[1, 2, 3]), at(0))),
            &what,
            &present,
            at(1),
        );

        // then: no Prepared VM ends it, nor the runner from before
        assert_eq!((second.wait, second.launch), (PACE_FIRST, Some(ids(&[1]))));
        assert_eq!((late.wait.get(), late.launch), (0, Some(ids(&[1]))));
        assert!(!proves_room(&first, AttemptId::from_u128(4)));
        assert!(!launch_proves(&first, AttemptId::from_u128(1)));
        assert!(launch_proves(&first, AttemptId::from_u128(2)));
    }

    #[test]
    fn should_begin_anew_when_the_pool_was_free_for_long() {
        // given: a pool held back until 40 s
        let first = refuse(None, 1, at(0));
        let second = refuse(Some(&first), 2, at(10));

        // when: it is refused again just before and at 5 min after that
        let (soon, late) = (
            refuse(Some(&second), 3, at(339)),
            refuse(Some(&second), 3, at(340)),
        );

        // then
        assert_eq!(
            [soon.wait, late.wait],
            [at(60), at(0)].map(|t| Millis::new(t.get() - START))
        );
    }

    #[test]
    fn should_hold_nothing_back_when_the_clock_is_set_back_before_the_refusal() {
        // given: a pool held back from 10 s to 40 s
        let first = refuse(None, 1, at(0));
        let second = refuse(Some(&first), 2, at(10));

        // when: the clock reads a time before the refusal, or one within the wait
        let held = [9, 10, 39, 40].map(|s| waits(&second, at(s)));

        // then
        assert_eq!(held, [false, true, true, false]);
    }
}
