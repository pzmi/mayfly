//! The bound on a look at one `TART_HOME`: a disk that hangs instead of failing never answers
//! a `stat`, and the listings of the other homes must not wait for it.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

/// What each of `futures` gives, run side by side and answered in their order; `None` for one
/// that panicked. Dropping the call drops them all.
pub(crate) async fn side_by_side<T: Send + 'static>(
    futures: Vec<impl Future<Output = T> + Send + 'static>,
) -> Vec<Option<T>> {
    let mut answers: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    let mut running = JoinSet::new();
    for (at, future) in futures.into_iter().enumerate() {
        running.spawn(async move { (at, future.await) });
    }
    while let Some(done) = running.join_next().await {
        if let Ok((at, answer)) = done {
            answers[at] = Some(answer);
        }
    }
    answers
}

/// Why [`Gate::ask`] has no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoAnswer {
    /// The home did not answer in time, now or at a check not long ago.
    Home,
    /// Its turn did not come within the bound, behind checks that each answered in time: this
    /// says nothing of the home.
    Queue,
}

/// One home's gate. A check runs as a task of its own, so that it goes on when the bound or
/// the caller gives up on it, and only one runs at a time: a hung home holds one thread,
/// however many ask.
///
/// Both tasks of a check, the check and the one that times it, may so outlive their caller
/// (fnd §4.4). There is at most one check per home, and the runtime's shutdown deadline ends
/// them.
#[derive(Debug, Clone)]
pub(crate) struct Gate {
    running: Arc<Semaphore>,
    /// When the check that runs now, or ran last, was started.
    began: Arc<Mutex<Option<Instant>>>,
    /// When a check last ran into its bound; `None` once one has answered.
    hung: Arc<watch::Sender<Option<Instant>>>,
}

impl Gate {
    pub(crate) fn new() -> Self {
        Self {
            running: Arc::new(Semaphore::new(1)),
            began: Arc::new(Mutex::new(None)),
            hung: Arc::new(watch::Sender::new(None)),
        }
    }

    /// Whether the last check of this home ran into its bound.
    pub(crate) fn hangs(&self) -> bool {
        self.hung.borrow().is_some()
    }

    /// Why a turn that did not come within `bound` did not: several checks that each answered in
    /// time may add up to longer, but one that has itself run that long is the home's. The mark
    /// of its timer may be due at the very instant this wait ends, so it is not relied on.
    fn waited_out(&self, bound: Duration) -> NoAnswer {
        let began = *self.began.lock().unwrap_or_else(PoisonError::into_inner);
        if self.hangs() || began.is_some_and(|began| began.elapsed() >= bound) {
            NoAnswer::Home
        } else {
            NoAnswer::Queue
        }
    }

    /// What `work` answers within `bound`; [`NoAnswer::Home`] when it does not, and
    /// [`NoAnswer::Queue`] when `bound` passes while it waits for the check before it. A home whose check ran into
    /// its bound is not waited for again: it is asked `again` after that at the earliest, and
    /// never while the check that hung still runs. Pinned by
    /// `tests::should_not_start_another_check_when_the_one_that_hung_never_returns` and
    /// `tests::should_ask_again_when_the_hung_check_has_ended_and_a_while_has_passed`.
    pub(crate) async fn ask<T: Send + 'static>(
        &self,
        bound: Duration,
        again: Duration,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, NoAnswer> {
        let since = *self.hung.borrow();
        let running = Arc::clone(&self.running);
        let permit = match since {
            Some(since) if since.elapsed() < again => return Err(NoAnswer::Home),
            Some(_) => running.try_acquire_owned().map_err(|_| NoAnswer::Home)?,
            None => {
                let mut hung = self.hung.subscribe();
                tokio::select! {
                    // a free check is taken even when the wait is over too
                    biased;
                    permit = running.acquire_owned() => permit.map_err(|_| NoAnswer::Home)?,
                    // the check this one waits behind hung
                    _ = hung.wait_for(Option::is_some) => return Err(NoAnswer::Home),
                    () = tokio::time::sleep(bound) => return Err(self.waited_out(bound)),
                }
            }
        };
        *self.began.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        let mut check = tokio::spawn(async move {
            let _running = permit;
            work.await
        });
        let hung = Arc::clone(&self.hung);
        // the bound is a task's too: a caller that gives up first must not leave a hung check
        // unmarked, with others waiting behind it
        tokio::spawn(async move {
            match tokio::time::timeout(bound, &mut check).await {
                Ok(done) => {
                    hung.send_replace(None);
                    done.ok()
                }
                Err(_) => {
                    hung.send_replace(Some(Instant::now()));
                    None
                }
            }
        })
        .await
        .ok()
        .flatten()
        .ok_or(NoAnswer::Home)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::sync::oneshot;

    use super::*;

    const BOUND: Duration = Duration::from_secs(10);
    const AGAIN: Duration = Duration::from_secs(60);

    fn counted(ran: &Arc<AtomicU32>) -> impl Future<Output = u32> + Send + 'static {
        let ran = Arc::clone(ran);
        async move { ran.fetch_add(1, Ordering::SeqCst) }
    }

    #[tokio::test(start_paused = true)]
    async fn should_not_start_another_check_when_the_one_that_hung_never_returns() {
        // The wait behind and the hung check's timer end at the same instant, and which is
        // taken first is random: often enough, both are.
        for _ in 0..64 {
            // given: a check that never returns, and one waiting behind it
            let gate = Gate::new();
            let ran = Arc::new(AtomicU32::new(0));
            let hanging = gate.ask(BOUND, AGAIN, std::future::pending::<u32>());

            // when
            let (first, behind) = tokio::join!(hanging, gate.ask(BOUND, AGAIN, counted(&ran)));
            tokio::time::advance(AGAIN * 2).await;
            let later = gate.ask(BOUND, AGAIN, counted(&ran)).await;

            // then
            let none = Err(NoAnswer::Home);
            assert_eq!((first, behind, later), (none, none, none));
            assert_eq!(ran.load(Ordering::SeqCst), 0);
            assert!(gate.hangs());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn should_ask_again_when_the_hung_check_has_ended_and_a_while_has_passed() {
        // given: a check that ran into its bound and then ends
        let gate = Gate::new();
        let ran = Arc::new(AtomicU32::new(0));
        let (release, released) = oneshot::channel::<()>();
        let hung = gate
            .ask(BOUND, AGAIN, async { released.await.is_ok() })
            .await;
        release.send(()).expect("still running");
        tokio::task::yield_now().await;

        // when
        let soon = gate.ask(BOUND, AGAIN, counted(&ran)).await;
        tokio::time::advance(AGAIN).await;
        let later = gate.ask(BOUND, AGAIN, counted(&ran)).await;

        // then
        assert_eq!(
            (hung, soon, later),
            (Err(NoAnswer::Home), Err(NoAnswer::Home), Ok(0))
        );
        assert!(!gate.hangs());
    }

    #[tokio::test(start_paused = true)]
    async fn should_give_up_in_the_queue_when_the_checks_before_add_up_to_the_bound() {
        // given: two checks of 8 s each before a third, the bound being 10 s
        let gate = Gate::new();
        let ran = Arc::new(AtomicU32::new(0));
        let (first, first_ends) = oneshot::channel::<()>();
        let (second, second_ends) = oneshot::channel::<()>();
        let began = Instant::now();

        // when: each of the two is ended 8 s after it began
        let (one, two, (three, gave_up), ()) = tokio::join!(
            gate.ask(BOUND, AGAIN, async { first_ends.await.is_ok() }),
            gate.ask(BOUND, AGAIN, async { second_ends.await.is_ok() }),
            async {
                let three = gate.ask(BOUND, AGAIN, counted(&ran)).await;
                (three, began.elapsed())
            },
            async {
                tokio::time::advance(Duration::from_secs(8)).await;
                first.send(()).expect("the first runs");
                tokio::task::yield_now().await;
                // to where the third has waited out its bound, and then to the second's end
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_secs(6)).await;
                second.send(()).expect("the second runs");
            },
        );

        // then
        assert_eq!(
            (one, two, three),
            (Ok(true), Ok(true), Err(NoAnswer::Queue))
        );
        assert!(
            (BOUND..BOUND + Duration::from_secs(1)).contains(&gave_up),
            "{gave_up:?}"
        );
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert!(!gate.hangs());
    }

    #[tokio::test(start_paused = true)]
    async fn should_mark_the_hang_when_the_caller_gives_up_first() {
        // given
        let gate = Gate::new();
        let asked = gate.ask(BOUND, AGAIN, std::future::pending::<()>());

        // when: the caller leaves before the bound, and the bound passes
        {
            let mut asked = std::pin::pin!(asked);
            tokio::select! {
                biased;
                _ = &mut asked => unreachable!("the check never returns"),
                () = tokio::task::yield_now() => {}
            }
        }
        tokio::time::advance(BOUND).await;
        tokio::task::yield_now().await;

        // then
        assert!(gate.hangs());
    }
}
