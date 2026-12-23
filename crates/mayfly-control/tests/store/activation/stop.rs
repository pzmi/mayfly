//! Terminal mode's graceful stop over granted, activating and listening attempts (RT-05b): GitHub
//! removes a runner before its VM stops (P11), a busy answer keeps both, and a job that ends while
//! the run stops is cleaned up at once. The passes and the registration manager are the run's own;
//! the daemon around them is `mayfly-cli`'s `terminal_stop`.

use mayfly_control_domain::attempt::{Fact, Observation};
use mayfly_control_domain::registration::{JobResult, RegistrationCommand};
use mayfly_domain::ObservationId;

use super::*;

/// What a stop's test drives: one prepared VM on `h1`, the run's reconciler and manager.
struct Run<'s> {
    world: World<'s>,
    reconciler: Reconciler<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier, MemoryJournal>,
    manager: Manager<'s>,
    github: &'s GitHub,
}

impl<'s> Run<'s> {
    fn new(
        store: &'s FleetStore,
        journal: &'s MemoryJournal,
        clock: &FakeClock,
        github: &'s GitHub,
    ) -> Self {
        let (world, _) = prepared_fleet(store, journal, clock, 1);
        Self {
            world,
            reconciler: Reconciler::new(
                store,
                journal,
                ReconcilerConfig::new(EPOCH),
                Kicks::new(8),
            ),
            manager: github.manager(store),
            github,
        }
    }

    fn pass(&self) -> PassReport {
        block_on(self.reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The first Ctrl-C, and the pass it starts.
    fn stop(&self) -> PassReport {
        self.reconciler.set_stopping(Some(h1()));
        self.pass()
    }

    fn step(&self, attempt: AttemptId) -> Step {
        block_on(self.manager.step(attempt)).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The saga and the data plane take the retired attempt to its VM's deletion, and a pass
    /// releases its lease.
    fn clean_up(&mut self, attempt: AttemptId) {
        for _ in 0..12 {
            if self.world.attempt(attempt).phase == Phase::Deleted {
                break;
            }
            self.world.progress(attempt, None);
        }
        let _released = self.pass();
    }

    fn leases(&self) -> usize {
        self.world.host(&h1()).leases.len()
    }
}

#[test]
fn should_remove_the_idle_runner_before_its_attempt_retires_when_the_run_stops() {
    // given: a listening runner whose job was cancelled
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let mut run = Run::new(&store, &journal, &clock, &github);
    let reconciler = &run.reconciler;
    let (attempt, runner) =
        cancelled_under_a_listening_runner(&store, &mut run.world, &github, &run.manager, || {
            block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
        });

    // when: the run stops, and the manager serves the request
    let stop = run.stop();
    let asked = run.world.attempt(attempt);
    let listed = github.api.runner(runner).is_some();
    for _ in 0..3 {
        let _step = run.step(attempt);
    }
    let answered = run.world.attempt(attempt);
    let gone = github.api.runner(runner).is_none();
    run.clean_up(attempt);

    // then: only a request until GitHub removed the runner; then retired, deleted, released
    assert_eq!(retired(&stop), vec![(attempt, RetireReason::Drain)]);
    assert_eq!((asked.phase, listed), (Phase::Listening, true));
    assert_eq!((answered.phase, gone), (Phase::Retiring, true));
    assert_eq!(run.leases(), 0);
}

#[test]
fn should_keep_the_vm_and_clean_it_up_at_once_when_a_late_job_ends_while_the_run_stops() {
    // given: a listening runner that GitHub gave its job; mayfly has not read its start
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let mut run = Run::new(&store, &journal, &clock, &github);
    let reconciler = &run.reconciler;
    let (attempt, runner, job) =
        listening_for_a_job(&store, &mut run.world, &github, &run.manager, || {
            block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
        });
    github.busy(runner);
    let before = github.api.runner_removals();

    // when: the run stops, every withdrawal starting a pass; then the start is read, and, no time
    // passing, the job's end and its runner's exit
    let _stop = run.stop();
    for _ in 0..100 {
        let _step = (run.step(attempt), run.step(attempt));
        let _pass = run.pass();
    }
    let removals = github.api.runner_removals() - before;
    let kept = run.world.attempt(attempt);
    run.world.start_job(&lin(), &job, None);
    let request_id = RunnerRequestId(7);
    let actor = || Actor::Automation { policy: "test" };
    let instance = attempt.to_string();
    let consumed = RegistrationCommand::RecordConsumed { request_id };
    let completed = RegistrationCommand::RecordCompleted {
        result: JobResult::Succeeded,
    };
    let exited = AttemptCommand::RecordObservation(Observation {
        observation_id: ObservationId::from_u128(0xE1),
        epoch: EPOCH,
        generation: kept
            .identity
            .as_ref()
            .map(|i| i.generation)
            .unwrap_or_else(|| panic!("started: {kept:?}")),
        fact: Fact::RunnerExited { code: 0 },
    });
    run.world
        .command::<Attempt>(&instance, actor(), AttemptCommand::BindJob { request_id })
        .unwrap_or_else(|e| panic!("{e}"));
    run.world
        .command::<RunnerRegistration>(&instance, actor(), consumed)
        .unwrap_or_else(|e| panic!("{e}"));
    let during = (run.pass(), run.world.attempt(attempt));
    github
        .api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    run.world
        .command::<Attempt>(&instance, actor(), exited)
        .unwrap_or_else(|e| panic!("{e}"));
    run.world
        .command::<RunnerRegistration>(&instance, actor(), completed)
        .unwrap_or_else(|e| panic!("{e}"));
    for _ in 0..3 {
        let _step = run.step(attempt);
    }
    let ended = run.world.attempt(attempt);
    run.clean_up(attempt);

    // then: GitHub was asked once, the VM kept for the job, whose end alone retired it, at once
    assert_eq!(removals, 1);
    assert_eq!(kept.phase, Phase::Listening);
    assert!(retired(&during.0).is_empty(), "{:?}", during.0);
    assert_eq!(during.1.phase, Phase::Busy);
    assert_eq!(
        (ended.phase, ended.retire_reason),
        (Phase::Retiring, Some(RetireReason::JobDone))
    );
    assert_eq!(run.leases(), 0);
}

#[test]
fn should_retire_the_granted_attempt_and_mint_nothing_when_the_run_stops() {
    // given: an attempt granted for a job, its activation not begun (a pass granted it and died)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let mut run = Run::new(&store, &journal, &clock, &github);
    run.world.trusted_jobs(&lin(), 1);
    let attempt = run.world.leased_attempts()[0].1;
    grant_as_the_reconciler(&store, attempt);

    // when
    let stop = run.stop();
    let retiring = run.world.attempt(attempt);
    let _step = run.step(attempt);
    run.clean_up(attempt);

    // then: nothing was registered, so nothing is asked of GitHub
    assert_eq!(retired(&stop), vec![(attempt, RetireReason::Drain)]);
    assert_eq!(retiring.phase, Phase::Retiring);
    assert_eq!(github.api.runner_removals(), 0);
    assert_eq!(registration_of(&store, attempt).runner_id, None);
    assert_eq!(run.leases(), 0);
}

#[test]
fn should_launch_the_activating_attempt_and_then_remove_its_runner_when_the_run_stops() {
    // given: an activation at each of its points when Ctrl-C arrives: begun, its fresh
    // verification in flight, verified, its runner minted, its launch in flight
    for point in 0..5 {
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = store(&journal, &clock);
        let github = GitHub::new();
        let mut run = Run::new(&store, &journal, &clock, &github);
        run.world.trusted_jobs(&lin(), 1);
        let attempt = activated(&run.pass().accepted)[0];
        let mut done = 0;
        let mut advance = |run: &mut Run<'_>| {
            match done {
                0 | 1 | 3 | 4 => run.world.progress(attempt, None),
                2 => assert_eq!(run.step(attempt), Step::Moved),
                _ => {}
            }
            done += 1;
        };
        for _ in 0..point {
            advance(&mut run);
        }
        let phase = run.world.attempt(attempt).phase;
        assert_eq!(phase, Phase::Activating, "point {point}");

        // when: the run stops, the activation goes on to its end, and the next pass follows it
        let stop = run.stop();
        for _ in point..5 {
            advance(&mut run);
        }
        let launched = run.world.attempt(attempt).phase;
        let next = run.pass();
        for _ in 0..3 {
            let _step = run.step(attempt);
        }
        let answered = run.world.attempt(attempt).phase;
        run.clean_up(attempt);

        // then: nothing cuts it half done; its runner is removed and its VM goes
        assert!(retired(&stop).is_empty(), "point {point}: {stop:?}");
        assert_eq!(launched, Phase::Listening, "point {point}");
        assert_eq!(
            retired(&next),
            vec![(attempt, RetireReason::Drain)],
            "point {point}"
        );
        assert_eq!(answered, Phase::Retiring, "point {point}");
        assert_eq!(run.github.api.runner_removals(), 1, "point {point}");
        assert_eq!(run.leases(), 0, "point {point}");
    }
}
