//! When to ask a held host for a new capacity report (CP-20). After a refusal the reconciler holds
//! the host until a newer report is applied (CP-03F), and the data plane sends one only when its
//! report changed. A pass that first reads the refusal together with the report that followed it
//! holds the host at that very report, and an idle host then sends no other. So a host still held
//! after a while is asked for one, which carries a new id whatever it says.
//!
//! **Paced.** Each answer ends the hold, and a host that then refuses again is held again: the wait
//! doubles from [`ASK_FIRST`] to [`ASK_MAX`] and starts afresh only once the host was not held for
//! [`ASK_MAX`]. A clone that is refused every time so costs at most one try in [`ASK_MAX`]. A
//! refused start needs no ask, since its VM is deleted and the report of that ends the hold; what
//! spaces its tries is the pool's pace on the host (`mayfly_control_domain::pace`, CP-30).
//!
//! **By a clock that only goes forward.** A step of the wall clock neither delays nor hastens an
//! ask: [`HoldWatch::turn`] is given monotonic time, and only the directive's deadline is wall time.

use std::sync::{Mutex, PoisonError};

use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, Millis};
use mayfly_protocol::{Directive, DirectiveKind};

use crate::ids::derive;

const ID_DOMAIN: &[u8] = b"mayfly-capacity-ask-v1\n";

/// How long a host is held before the first ask: a report on its way comes far sooner.
pub const ASK_FIRST: Millis = Millis::new(10_000);

/// The longest wait between two asks.
pub const ASK_MAX: Millis = Millis::new(5 * 60_000);

/// How long the data plane has to answer.
const ASK_DEADLINE: Millis = Millis::new(60_000);

#[derive(Debug, Clone, Copy)]
struct Pace {
    /// Since when the host is held, or was last asked.
    since: Option<Millis>,
    last_held: Millis,
    wait: Millis,
}

/// The watch over one host's hold, for one run.
#[derive(Debug)]
pub struct HoldWatch(Mutex<Pace>);

impl Default for HoldWatch {
    fn default() -> Self {
        Self(Mutex::new(Pace {
            since: None,
            last_held: Millis::new(0),
            wait: ASK_FIRST,
        }))
    }
}

/// What a turn of the watch found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    /// Whether to ask the host for a report now.
    pub ask: bool,
    /// When it is next due, by the same clock, while the host is held.
    pub next_due: Option<Millis>,
}

impl HoldWatch {
    /// One turn at `now`, read from a monotonic clock since any fixed instant, the reconciler
    /// holding the host or not. Pinned by
    /// `tests::should_ask_once_the_hold_outlasts_the_wait_when_no_report_comes`,
    /// `should_ask_ever_less_often_when_every_answer_is_followed_by_a_refusal` and
    /// `should_start_afresh_when_the_host_was_free_for_long`.
    pub fn turn(&self, held: bool, now: Millis) -> Turn {
        let mut pace = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if !held {
            pace.since = None;
            return Turn {
                ask: false,
                next_due: None,
            };
        }
        if now.get().saturating_sub(pace.last_held.get()) >= ASK_MAX.get() {
            pace.wait = ASK_FIRST;
        }
        pace.last_held = now;
        let since = *pace.since.get_or_insert(now);
        let ask = now.get().saturating_sub(since.get()) >= pace.wait.get();
        if ask {
            pace.since = Some(now);
            pace.wait = Millis::new(pace.wait.get().saturating_mul(2)).min(ASK_MAX);
        }
        let from = pace.since.unwrap_or(now);
        Turn {
            ask,
            next_due: Some(Millis::new(from.get().saturating_add(pace.wait.get()))),
        }
    }
}

/// The `ReportCapacity` to send `host` at `now`, by the wall clock, under `epoch`.
#[must_use]
pub fn ask(host: &HostId, epoch: Epoch, now: Millis) -> Directive {
    Directive {
        directive_id: DirectiveId::from_u128(derive(
            ID_DOMAIN,
            &[
                host.as_str().as_bytes(),
                &epoch.get().to_be_bytes(),
                &now.get().to_be_bytes(),
            ],
        )),
        epoch,
        issued_in: None,
        attempt: None,
        deadline: Deadline::after(now, ASK_DEADLINE),
        kind: DirectiveKind::ReportCapacity,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The seconds at which a watch asks, turned each second of `span` with the hold as `held`
    /// says.
    fn asks(span: u64, held: impl Fn(u64) -> bool) -> Vec<u64> {
        let watch = HoldWatch::default();
        (0..span)
            .filter(|s| watch.turn(held(*s), Millis::new(1_000_000 + s * 1_000)).ask)
            .collect()
    }

    #[test]
    fn should_ask_once_the_hold_outlasts_the_wait_when_no_report_comes() {
        // given: a hold that lasts, and one that ends after 9 s
        let (for_good, for_nine) = (|_| true, |s| s < 9);

        // when
        let (lasting, short) = (asks(80, for_good), asks(80, for_nine));

        // then
        assert_eq!(lasting, [10, 30, 70]);
        assert_eq!(short, [] as [u64; 0]);
    }

    #[test]
    fn should_ask_ever_less_often_when_every_answer_is_followed_by_a_refusal() {
        // given: the answer frees the host for the second after each ask
        let just_asked = std::cell::Cell::new(false);
        let watch = HoldWatch::default();

        // when
        let asked: Vec<u64> = (0..1_000)
            .filter(|s| {
                let turn = watch.turn(!just_asked.get(), Millis::new(1_000_000 + s * 1_000));
                just_asked.set(turn.ask);
                turn.ask
            })
            .collect();

        // then
        assert_eq!(asked, [10, 32, 74, 156, 318, 620, 922]);
    }

    #[test]
    fn should_start_afresh_when_the_host_was_free_for_long() {
        // given: free after one ask for more than the longest wait, then held again
        let held = |s| !(11..400).contains(&s);

        // when
        let asked = asks(420, held);

        // then
        assert_eq!(asked, [10, 410]);
    }

    #[test]
    fn should_say_when_it_is_due_when_the_host_is_held() {
        // given
        let watch = HoldWatch::default();
        let now = Millis::new(1_000_000);

        // when
        let (held, free) = (watch.turn(true, now), watch.turn(false, now));

        // then
        assert_eq!(held.next_due, Some(Millis::new(1_010_000)));
        assert_eq!(free.next_due, None);
    }
}
