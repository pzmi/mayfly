//! `LinkSink`, the directive relay's sink over the link (component level, P7, I29): it sends a
//! directive only while it is the attempt's pending one, stamped with the host session's
//! epoch, holds create and destroy kinds in safe mode, and bounds each send below the relay's
//! handle budget (DC-26), and holds the pending directive of an attempt whose cleanup is held
//! until it is released (CP-04C).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mayfly_control::delivery::{
    DeliveryConfig, DeliveryWorker, DirectiveDetails as _, DirectiveRelay, DirectiveSink as _,
    Kicks, LeaseFence, LinkSink, RelayedDirective, SinkConfig, SinkError, compose, send_deadline,
};
use mayfly_control::journal::Journal;
use mayfly_control::recovery::Recovery;
use mayfly_control::saga::{AttemptSaga, DirectiveTimeouts, SagaConfig};
use mayfly_control::sessions::{HostSession, HostSessions};
use mayfly_control::store::{Clock as _, Outcome, SaveRequest, decode_event};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, DirectiveKind as Decided, Fact, OwnershipProof,
};
use mayfly_control_domain::operations::recovery::GithubView;
use mayfly_control_domain::{Actor, Command};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, Millis,
    ProviderInstanceId, Sample, SecretHandleId,
};
use mayfly_protocol::{AttemptRef, Directive, DirectiveKind, LinkError, Mode};
use mayfly_testkit::attempts::{FixedDetails, instance, observe, save};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::delivery::MemoryLedger;
use mayfly_testkit::journal::MemoryJournal;

use crate::attempts::{EPOCH, Harness, harness, stream};
use crate::recovery_kit::path;

/// The link's sending half: records each frame, or never completes a send while `blocked`.
#[derive(Debug, Clone, Default)]
struct Link {
    sent: Arc<Mutex<Vec<Directive>>>,
    blocked: bool,
}

impl Link {
    fn sent(&self) -> Vec<Directive> {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl mayfly_protocol::DirectiveSink for Link {
    fn send(&self, directive: Directive) -> impl Future<Output = Result<(), LinkError>> + Send {
        let sent = Arc::clone(&self.sent);
        let blocked = self.blocked;
        async move {
            if blocked {
                std::future::pending::<()>().await;
            }
            sent.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(directive);
            Ok(())
        }
    }
}

type Sink<'s> =
    LinkSink<'s, MemoryJournal, FakeClock, SeededRng, Kicks, Link, FakeClock, FixedDetails>;

fn sink<'s>(h: &'s Harness, link: &Link, sessions: &HostSessions) -> Sink<'s> {
    LinkSink::new(
        &h.store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        FixedDetails::default(),
        sessions.clone(),
        SinkConfig::default(),
        &DeliveryConfig::default(),
    )
}

/// Every `DirectiveIssued` of attempt `n`, as the relay hands them over.
fn relayed(h: &Harness, n: u128) -> Vec<RelayedDirective> {
    block_on(h.journal.read_stream(&stream(n), None, None))
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .filter_map(|event| match decode_event::<AttemptEvent>(&event) {
            Ok(AttemptEvent::DirectiveIssued(directive)) => Some(RelayedDirective {
                stream: event.stream,
                revision: event.revision,
                event_id: event.event_id,
                fence: LeaseFence::new(1),
                directive,
            }),
            _ => None,
        })
        .collect()
}

fn issue(h: &Harness, n: u128, id: u128) {
    block_on(save(
        &h.store,
        n,
        0x7000 + id,
        EPOCH,
        mayfly_control_domain::attempt::AttemptCommand::IssueNext {
            directive_id: DirectiveId::from_u128(id),
            deadline: Deadline::at(Millis::new(1_800_000_000_000)),
        },
    ));
}

fn answer(h: &Harness, n: u128, observation: u128, fact: Fact) {
    block_on(save(
        &h.store,
        n,
        0x8000 + observation,
        EPOCH,
        observe(observation, EPOCH, fact),
    ));
}

#[test]
fn should_stamp_the_session_epoch_when_a_pending_directive_is_sent() {
    // given: the clone is pending, decided under epoch 1, and the host's session is at 1
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    let link = Link::default();
    let sink = sink(&h, &link, &h.sessions);
    let clone = relayed(&h, 1).remove(0);

    // when: sent, then sent again (a redelivery)
    let first = block_on(sink.send(clone.clone()));
    let again = block_on(sink.send(clone));

    // then: the same frame twice, under the one directive id
    assert_eq!((first, again), (Ok(()), Ok(())));
    let sent = link.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
    assert_eq!(sent[0].directive_id, DirectiveId::from_u128(0xd1));
    assert_eq!((sent[0].epoch, sent[0].issued_in), (EPOCH, Some(EPOCH)));
    assert_eq!(
        sent[0].attempt,
        Some(AttemptRef {
            attempt_id: AttemptId::from_u128(1),
            generation: Generation::FIRST,
        })
    );
    assert!(matches!(
        &sent[0].kind,
        DirectiveKind::CloneVm { vm_name, .. }
            if vm_name.is_for(&AttemptId::from_u128(1), Generation::FIRST)
    ));
    assert_eq!(sink.stats().sent, 2);
    let deadline = Deadline::after(h.clock.now(), DirectiveTimeouts::default().clone);
    assert_eq!(sent[0].deadline, deadline);
    let pending = h.state(1).pending.unwrap_or_else(|| panic!("pending"));
    assert!(pending.sent && pending.deadline == deadline);
    let recorded = h
        .events(1)
        .iter()
        .filter(|e| matches!(e, AttemptEvent::DirectiveSent(..)))
        .count();
    assert_eq!(recorded, 1);
}

/// Attempt `n` driven along `path`, its last directive pending.
fn driven(h: &Harness, n: u128, path: Vec<mayfly_control_domain::attempt::AttemptCommand>) {
    h.start(n);
    for (step, command) in (0_u128..).zip(path) {
        block_on(save(&h.store, n, 0x9000 + n * 0x100 + step, EPOCH, command));
    }
}

#[test]
fn should_hold_starts_and_launches_and_send_the_rest_when_starts_are_held() {
    // given: a clone, a start, a guest verification, a launch and a delete pending, each on an
    // attempt of its own, and starts held as while recovery only cleans up
    let h = harness();
    let pending = |mut to: Vec<_>, n: u128, k: u128| {
        to.push(path::issue(n, k));
        to
    };
    driven(&h, 1, path::cloning(1));
    driven(&h, 2, pending(path::booting(2), 2, 2));
    driven(&h, 3, pending(path::verifying(3), 3, 3));
    driven(&h, 4, pending(path::jit_issued(4), 4, 5));
    driven(&h, 5, path::deleting(5));
    let link = Link::default();
    let hold = Arc::new(AtomicBool::new(true));
    let sink = sink(&h, &link, &h.sessions).holding_starts(Arc::clone(&hold));
    let last = |n| {
        relayed(&h, n)
            .pop()
            .unwrap_or_else(|| panic!("attempt {n}"))
    };
    let starts: Vec<_> = (1..=4).map(last).collect();

    // when: each delivered, then the held ones again once the hold is lifted
    let held: Vec<_> = starts
        .iter()
        .map(|d| block_on(sink.send(d.clone())))
        .collect();
    let deleted = block_on(sink.send(last(5)));
    let unsent = (1..=4).all(|n| h.state(n).pending.is_some_and(|p| !p.sent));
    hold.store(false, Ordering::Release);
    let lifted: Vec<_> = starts.into_iter().map(|d| block_on(sink.send(d))).collect();

    // then: held unsent, so with no deadline running; the delete went out meanwhile
    assert_eq!(held, vec![Err(SinkError::new("recovery_incomplete")); 4]);
    assert_eq!(deleted, Ok(()));
    assert!(unsent);
    assert_eq!(lifted, vec![Ok(()); 4]);
    let sent: Vec<_> = link.sent().iter().map(|d| d.kind.clone()).collect();
    assert!(
        matches!(
            sent.as_slice(),
            [
                DirectiveKind::DeleteVm { .. },
                DirectiveKind::CloneVm { .. },
                DirectiveKind::StartVm { .. },
                DirectiveKind::VerifyGuest { .. },
                DirectiveKind::LaunchRunner { .. },
            ]
        ),
        "{sent:?}"
    );
    assert_eq!(sink.stats().held_start, 4);
}

#[test]
fn should_hold_a_clone_until_both_holds_are_lifted_when_either_goes_first() {
    // given: a clone pending on each of two attempts, held for both reasons
    let h = harness();
    driven(&h, 1, path::cloning(1));
    driven(&h, 2, path::cloning(2));
    let lifted = |n: u128, first_recovery: bool| {
        let link = Link::default();
        let recovery = Arc::new(AtomicBool::new(true));
        let unnoted = Arc::new(AtomicBool::new(true));
        let sink = sink(&h, &link, &h.sessions)
            .holding_starts(Arc::clone(&recovery))
            .holding_unnoted(Arc::clone(&unnoted));
        let clone = relayed(&h, n)
            .pop()
            .unwrap_or_else(|| panic!("attempt {n}"));
        let (first, second) = if first_recovery {
            (recovery, unnoted)
        } else {
            (unnoted, recovery)
        };

        // when: one hold lifted, then the other
        first.store(false, Ordering::Release);
        let still = block_on(sink.send(clone.clone()));
        second.store(false, Ordering::Release);
        let sent = block_on(sink.send(clone));
        (still, sent, link.sent().len())
    };

    // then
    let held = |why: &'static str| Err(SinkError::new(why));
    assert_eq!(lifted(1, true), (held("floor_unnoted"), Ok(()), 1));
    assert_eq!(lifted(2, false), (held("recovery_incomplete"), Ok(()), 1));
}

#[test]
fn should_send_a_held_clone_without_waiting_when_the_hold_is_lifted_and_the_relay_expedited() {
    // given: the relay over the ledger, a clone pending and held, refused until it backed off
    // for longer than its base
    let h = harness();
    let clock = FakeClock::at(Millis::new(5_000));
    let worker = DeliveryWorker::new(
        h.journal.clone(),
        MemoryLedger::new(&h.journal, clock.clone()),
        SeededRng::new(3),
        clock.clone(),
        DeliveryConfig::default(),
    );
    let link = Link::default();
    let hold = Arc::new(AtomicBool::new(true));
    let relay = DirectiveRelay::new(sink(&h, &link, &h.sessions).holding_starts(Arc::clone(&hold)));
    block_on(worker.register::<DirectiveRelay<Sink<'_>>>()).unwrap_or_else(|e| panic!("{e}"));
    driven(&h, 1, path::cloning(1));
    let drain = || {
        block_on(worker.drain(&relay, None))
            .unwrap_or_else(|e| panic!("{e}"))
            .failed
    };
    let mut refusals = 0;
    for _ in 0..8 {
        for (_, after) in drain() {
            refusals += 1;
            clock.advance(after);
        }
    }
    let _ = drain();

    // when: the hold lifted, a drain, then one after an expedite, the clock still
    hold.store(false, Ordering::Release);
    let before = drain();
    let unsent = link.sent().len();
    block_on(worker.expedite(&relay)).unwrap_or_else(|e| panic!("{e}"));
    let after = drain();

    // then
    assert_eq!(refusals, 8);
    assert_eq!((before, unsent), (Vec::new(), 0), "still backed off");
    assert_eq!(after, Vec::new());
    assert!(
        matches!(
            link.sent().as_slice(),
            [Directive {
                kind: DirectiveKind::CloneVm { .. },
                ..
            }]
        ),
        "{:?}",
        link.sent()
    );
}

#[test]
fn should_drop_a_late_directive_when_a_later_one_is_pending() {
    // given: directive 5 (the clone) was answered and directive 6 (the start) is pending
    let h = harness();
    h.start(1);
    issue(&h, 1, 5);
    answer(
        &h,
        1,
        1,
        Fact::VmCloned {
            directive_id: DirectiveId::from_u128(5),
            instance_id: ProviderInstanceId::sample(),
        },
    );
    issue(&h, 1, 6);
    let link = Link::default();
    let sink = sink(&h, &link, &h.sessions);
    let both = relayed(&h, 1);

    // when: 6 is sent, then a stale relay worker's 5 arrives late
    let six = block_on(sink.send(both[1].clone()));
    let five = block_on(sink.send(both[0].clone()));

    // then: only 6 went out; 5 was dropped, not an error (the relay must advance past it)
    assert_eq!((six, five), (Ok(()), Ok(())));
    let sent = link.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].directive_id, DirectiveId::from_u128(6));
    assert!(matches!(sent[0].kind, DirectiveKind::StartVm { .. }));
    assert_eq!(sink.stats().superseded, 1);
}

#[test]
fn should_send_a_read_asked_again_with_a_fresh_deadline_when_nobody_answered_it() {
    use mayfly_control_domain::attempt::AttemptCommand;
    // given: a verification sent and answered "unknown", then asked again past its deadline
    let h = harness();
    h.start(1);
    let (clone, boot) = (DirectiveId::from_u128(0xd1), DirectiveId::from_u128(0xd2));
    issue(&h, 1, 0xd1);
    let instance_id = ProviderInstanceId::sample();
    let cloned = Fact::VmCloned {
        directive_id: clone,
        instance_id,
    };
    answer(&h, 1, 1, cloned);
    issue(&h, 1, 0xd2);
    answer(&h, 1, 2, Fact::VmBooted { directive_id: boot });
    issue(&h, 1, 0xd3);
    let link = Link::default();
    let sink = sink(&h, &link, &h.sessions);
    let unanswered = DirectiveId::from_u128(0xd3);
    let first = relayed(&h, 1).remove(2);
    assert_eq!(block_on(sink.send(first.clone())), Ok(()));
    let lost = Fact::OutcomeUnknown {
        directive_id: unanswered,
    };
    answer(&h, 1, 3, lost);
    h.store.clock().advance(Millis::new(120_000));
    let ask = AttemptCommand::AskAgain {
        unanswered,
        directive_id: DirectiveId::from_u128(0xd4),
        deadline: Deadline::at(Millis::new(0)),
    };
    block_on(save(&h.store, 1, 0x70d4, EPOCH, ask));

    // when: the relay hands over the new one, twice, and the old one late
    let again = relayed(&h, 1).remove(3);
    let sent = [again.clone(), again, first].map(|relayed| block_on(sink.send(relayed)));

    // then: sent once, with its own time to answer, and recorded sent
    assert_eq!(sent, [Ok(()), Ok(()), Ok(())]);
    let frames = link.sent();
    let ids: Vec<_> = frames.iter().map(|f| f.directive_id.as_u128()).collect();
    assert_eq!(ids, [0xd3, 0xd4]);
    let two_minutes = Deadline::after(h.store.clock().now(), Millis::new(120_000));
    assert_eq!(frames[1].deadline, two_minutes);
    let pending = h.state(1).pending;
    assert!(pending.is_some_and(|p| p.sent && p.deadline == two_minutes));
}

#[test]
fn should_hold_create_and_destroy_kinds_when_the_session_is_in_safe_mode() {
    // given: attempt 1's clone and attempt 2's verification are pending; safe mode
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    h.start(2);
    issue(&h, 2, 0xd2);
    answer(
        &h,
        2,
        2,
        Fact::VmCloned {
            directive_id: DirectiveId::from_u128(0xd2),
            instance_id: ProviderInstanceId::sample(),
        },
    );
    issue(&h, 2, 0xd3);
    answer(
        &h,
        2,
        3,
        Fact::VmBooted {
            directive_id: DirectiveId::from_u128(0xd3),
        },
    );
    issue(&h, 2, 0xd4);
    h.sessions.set_mode(&HostId::sample(), Mode::Safe);
    let link = Link::default();
    let sink = sink(&h, &link, &h.sessions);
    let clone = relayed(&h, 1).remove(0);
    let verify = relayed(&h, 2).remove(2);

    // when
    let held = block_on(sink.send(clone.clone()));
    let observed = block_on(sink.send(verify));
    h.sessions.set_mode(&HostId::sample(), Mode::Normal);
    let released = block_on(sink.send(clone));

    // then: the clone waited for normal mode; verification ran in safe mode
    assert_eq!(held, Err(SinkError::new("held_in_safe_mode")));
    assert_eq!((observed, released), (Ok(()), Ok(())));
    let kinds: Vec<_> = link.sent().iter().map(|d| d.kind.tag()).collect();
    assert_eq!(
        kinds,
        [
            mayfly_protocol::DirectiveTag::VerifyGuest,
            mayfly_protocol::DirectiveTag::CloneVm
        ]
    );
    assert_eq!(sink.stats().held, 1);
}

/// CP-35: an earlier session may have begun it, so no data plane may say that it did not.
#[test]
fn should_not_say_where_a_directive_was_issued_when_the_attempt_was_adopted_since() {
    // given: a clone issued under epoch 1; the next run, epoch 2, adopted the attempt
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    let next = Epoch::new(2);
    let adopt = Command::new(
        CommandId::from_u128(0xAD),
        h.clock.now(),
        next,
        Actor::Startup,
        AttemptCommand::Adopt {
            inventory_ref: EventId::from_u128(3),
        },
    );
    let attempt = instance(1);
    let adopted = block_on(
        h.store
            .execute::<Attempt>(SaveRequest::new(&attempt, adopt)),
    );
    assert!(
        matches!(adopted, Ok(Outcome::Accepted { .. })),
        "{adopted:?}"
    );
    let sessions = HostSessions::new();
    let session = HostSession {
        epoch: next,
        mode: Mode::Normal,
    };
    sessions.open(HostId::sample(), session);
    let link = Link::default();
    let sink = sink(&h, &link, &sessions);

    // when: the new session sends it
    let sent = block_on(sink.send(relayed(&h, 1).remove(0)));

    // then
    assert_eq!(sent, Ok(()));
    let frames: Vec<_> = link.sent().iter().map(|d| (d.epoch, d.issued_in)).collect();
    assert_eq!(frames, [(next, None)]);
}

#[test]
fn should_wait_for_adoption_when_the_session_is_of_another_epoch() {
    // given: the clone was decided under epoch 1; the host's session is now at 2
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    let sessions = HostSessions::new();
    sessions.open(
        HostId::sample(),
        HostSession {
            epoch: Epoch::new(2),
            mode: Mode::Normal,
        },
    );
    let link = Link::default();
    let other_epoch = sink(&h, &link, &sessions);
    let no_session = sink(&h, &link, &HostSessions::new());

    // when
    let sent = block_on(other_epoch.send(relayed(&h, 1).remove(0)));
    let without = block_on(no_session.send(relayed(&h, 1).remove(0)));

    // then
    assert_eq!(sent, Err(SinkError::new("attempt_not_adopted")));
    assert_eq!(without, Err(SinkError::new("no_session")));
    assert!(link.sent().is_empty());
}

#[test]
fn should_bound_the_send_below_the_handle_budget_when_built() {
    // given
    let delivery = DeliveryConfig::default();
    let short = DeliveryConfig {
        lease_ttl: Millis::new(4),
        handle_deadline: Millis::new(4),
        ..DeliveryConfig::default()
    };

    // when
    let wanted = send_deadline(Millis::new(5_000), &delivery);
    let capped = send_deadline(Millis::new(60_000), &delivery);
    let tiny = send_deadline(Millis::new(60_000), &short);

    // then: below the 20 s budget, at most half of it, never zero
    assert_eq!(wanted, Millis::new(5_000));
    assert_eq!(capped, Millis::new(10_000));
    assert!(capped < delivery.handle_budget());
    assert_eq!(tiny, Millis::new(1));
}

#[test]
fn should_fail_at_its_own_deadline_when_the_link_does_not_take_the_frame() {
    // given: a link whose send never completes, and a timer that fires at once
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    let link = Link {
        blocked: true,
        ..Link::default()
    };
    let sink = sink(&h, &link, &h.sessions);

    // when
    let sent = block_on(sink.send(relayed(&h, 1).remove(0)));

    // then: a sink error the relay backs off on, not a handle cut at the relay's budget
    assert_eq!(sent, Err(SinkError::new("send_deadline")));
}

#[test]
fn should_refuse_to_compose_a_clone_when_the_image_is_not_materialised() {
    // given
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    let link = Link::default();
    let sink = LinkSink::new(
        &h.store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        FixedDetails { base: None },
        h.sessions.clone(),
        SinkConfig::default(),
        &DeliveryConfig::default(),
    );

    // when
    let sent = block_on(sink.send(relayed(&h, 1).remove(0)));

    // then
    assert_eq!(sent, Err(SinkError::new("image_base_unknown")));
    assert!(link.sent().is_empty());
}

#[test]
fn should_compose_every_kind_from_the_stream_and_the_details_when_sent() {
    // given: attempt 1's identity, a recorded instance and its proof
    let h = harness();
    h.start(1);
    let identity = h.state(1).identity.unwrap_or_else(|| panic!("started"));
    let proof = OwnershipProof {
        attempt_id: identity.attempt_id,
        host_id: identity.host_id.clone(),
        slot: identity.slot,
        generation: identity.generation,
        vm_name: identity.vm_name.clone(),
        instance_id: ProviderInstanceId::sample(),
    };
    let handle_id = SecretHandleId::from_u128(0x5ec);
    let kinds = [
        Decided::CloneVm,
        Decided::StartVm,
        Decided::VerifyGuest,
        Decided::LaunchRunner { handle_id },
        Decided::ExportDiagnostics,
        Decided::StopVm {
            proof: proof.clone(),
        },
        Decided::DeleteVm {
            proof: proof.clone(),
        },
    ];
    let details = FixedDetails::default();
    let id = DirectiveId::from_u128(0xd1);

    // when
    let composed: Vec<DirectiveKind> = kinds
        .iter()
        .map(|kind| {
            compose(&identity, Some(&proof.instance_id), id, kind, &details)
                .unwrap_or_else(|e| panic!("{e}"))
        })
        .collect();

    // then: every VM kind names the stream's VM; the proof is the stream's; only the handle
    // crosses for a launch, beside the recorded instance id
    assert!(
        composed
            .iter()
            .all(|k| k.vm_name() == Some(&identity.vm_name)),
        "{composed:?}"
    );
    assert!(matches!(
        &composed[1],
        DirectiveKind::StartVm { run_options, .. } if *run_options == details.run_options(&identity.pool).unwrap_or_else(|| panic!("known"))
    ));
    assert!(matches!(
        &composed[2],
        DirectiveKind::VerifyGuest { nonce, .. } if *nonce == details.nonce(id)
    ));
    assert!(matches!(
        &composed[3],
        DirectiveKind::LaunchRunner { launch, instance_id: Some(i), .. }
            if launch.handle_id == handle_id && *i == proof.instance_id
    ));
    assert!(matches!(
        &composed[5],
        DirectiveKind::StopVm { grace, proof: p }
            if *grace == Millis::new(10_000) && p.instance_id == proof.instance_id
    ));
    assert!(matches!(
        &composed[6],
        DirectiveKind::DeleteVm { proof: p } if p.vm_name == proof.vm_name
    ));
}

#[test]
fn should_report_its_send_deadline_when_built_or_shown() {
    // given
    let h = harness();
    let link = Link::default();

    // when
    let sink = sink(&h, &link, &h.sessions);
    let shown = format!("{sink:?}");

    // then
    assert_eq!(sink.deadline(), Millis::new(5_000));
    assert!(shown.contains("send_deadline"), "{shown}");
}

#[test]
fn should_fix_the_deadline_at_the_first_send_when_a_directive_was_held() {
    // given: the clone is held for an hour of safe mode
    let h = harness();
    h.start(1);
    issue(&h, 1, 0xd1);
    h.sessions.set_mode(&HostId::sample(), Mode::Safe);
    let link = Link::default();
    let sink = sink(&h, &link, &h.sessions);
    let clone = relayed(&h, 1).remove(0);
    let held = block_on(sink.send(clone.clone()));
    let tries = h.state(1).tries;
    h.clock.advance(Millis::new(3_600_000));
    let still_held = h.state(1).pending;

    // when: safe mode ends and the relay delivers it again
    h.sessions.set_mode(&HostId::sample(), Mode::Normal);
    let sent = block_on(sink.send(clone));

    // then: its deadline runs from the send, not from the decision an hour earlier, and
    // nothing was counted against it while held
    assert_eq!(held, Err(SinkError::new("held_in_safe_mode")));
    assert!(still_held.is_some_and(|p| !p.sent));
    assert_eq!(sent, Ok(()));
    let deadline = Deadline::after(h.clock.now(), DirectiveTimeouts::default().clone);
    assert_eq!(link.sent()[0].deadline, deadline);
    let state = h.state(1);
    assert!(
        state
            .pending
            .is_some_and(|p| p.sent && p.deadline == deadline)
    );
    assert_eq!(state.tries, tries);

    // and the saga times it out only past that deadline (plus the reply grace)
    let config = SagaConfig::default();
    let saga = AttemptSaga::new(&h.store, h.sessions.clone(), config);
    block_on(h.worker.catch_up(&saga)).unwrap_or_else(|e| panic!("{e}"));
    let due = Deadline::after(deadline.instant(), config.reply_grace).instant();
    assert_eq!(saga.next_due(), Some(due));
    h.clock
        .advance(Millis::new(due.get() - h.clock.now().get() - 1));
    assert_eq!(block_on(saga.expire_due()), Default::default());
    h.clock.advance(Millis::new(1));
    assert_eq!(
        block_on(saga.expire_due()).unknown,
        vec![DirectiveId::from_u128(0xd1)]
    );
}

/// Every `DirectiveIssued` of the recovery kit's attempt `n`, as the relay hands them over.
fn relayed_in(kit: &crate::recovery_kit::Kit, n: u128) -> Vec<RelayedDirective> {
    let attempt = crate::recovery_kit::attempt(n);
    block_on(kit.memory.read_stream(
        &crate::recovery_kit::stream(&format!("attempt-{attempt}")),
        None,
        None,
    ))
    .unwrap_or_else(|e| panic!("{e}"))
    .into_iter()
    .filter_map(|event| match decode_event::<AttemptEvent>(&event) {
        Ok(AttemptEvent::DirectiveIssued(directive)) => Some(RelayedDirective {
            stream: event.stream,
            revision: event.revision,
            event_id: event.event_id,
            fence: LeaseFence::new(1),
            directive,
        }),
        _ => None,
    })
    .collect()
}

#[test]
fn should_hold_the_pending_delete_when_the_attempt_s_cleanup_is_held() {
    // given: a restart found the deleting VM's runner busy, so recovery adopted the attempt
    // with its cleanup held; its delete was issued before the restart and never sent
    let (kit, _) = held_at_recovery();
    let link = Link::default();
    let sink = LinkSink::new(
        &kit.store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        FixedDetails::default(),
        kit.sessions.clone(),
        SinkConfig::default(),
        &DeliveryConfig::default(),
    );
    let delete = relayed_in(&kit, 1)
        .pop()
        .unwrap_or_else(|| panic!("a delete"));

    // when: the relay delivers it, twice
    let first = block_on(sink.send(delete.clone()));
    let again = block_on(sink.send(delete));

    // then: held, not dropped, so the relay keeps its checkpoint; nothing reached the link
    assert_eq!(first, Err(SinkError::new("cleanup_held")));
    assert_eq!(again, Err(SinkError::new("cleanup_held")));
    assert!(link.sent().is_empty());
    assert_eq!(sink.stats().held_cleanup, 2);
    assert!(kit.state(1).pending.is_some_and(|p| !p.sent));
}

#[test]
fn should_send_no_delete_until_the_hold_is_released_when_a_held_attempt_is_adopted() {
    // given: the held attempt of a restart, its delete issued and never sent
    let (kit, run) = held_at_recovery();
    let link = Link::default();
    let sink = LinkSink::new(
        &kit.store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        FixedDetails::default(),
        kit.sessions.clone(),
        SinkConfig::default(),
        &DeliveryConfig::default(),
    );
    let delete = relayed_in(&kit, 1)
        .pop()
        .unwrap_or_else(|| panic!("a delete"));
    let startup = kit.startup(false);
    let saga = AttemptSaga::new(&kit.store, kit.sessions.clone(), SagaConfig::default());
    let listing = |id| {
        crate::recovery_kit::inventory(
            id,
            run,
            vec![crate::recovery_kit::listed(
                1,
                crate::recovery_kit::instance(),
                true,
            )],
        )
    };
    let attempt = crate::recovery_kit::attempt(1);
    let busy = BTreeMap::from([(attempt, GithubView::Busy)]);

    // when: GitHub shows the runner busy, then cannot be read, and the relay delivers the
    // delete each time
    let still_busy = block_on(startup.resume_held(&listing(0x3), &busy, &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let while_busy = block_on(sink.send(delete.clone()));
    let unread = block_on(startup.resume_held(&listing(0x4), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let while_unread = block_on(sink.send(delete.clone()));

    // then: the hold stays, and the sink holds the delete
    assert_eq!((still_busy, unread), (vec![attempt], vec![attempt]));
    assert_eq!(while_busy, Err(SinkError::new("cleanup_held")));
    assert_eq!(while_unread, Err(SinkError::new("cleanup_held")));
    assert!(link.sent().is_empty(), "no delete while held");

    // and when: GitHub reports the runner gone, and the relay delivers the delete again
    let gone = BTreeMap::from([(attempt, GithubView::Absent)]);
    let released = block_on(startup.resume_held(&listing(0x5), &gone, &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let sent = block_on(sink.send(delete));

    // then: the one delete goes out, under the run's epoch, with its ownership proof
    assert!(released.is_empty());
    assert_eq!(sent, Ok(()));
    let frames = link.sent();
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0].directive_id,
        crate::recovery_kit::path::directive(1, 8)
    );
    assert_eq!(frames[0].epoch, run);
    assert!(matches!(frames[0].kind, DirectiveKind::DeleteVm { .. }));
    let state = kit.state(1);
    assert!(!state.cleanup_held);
    assert!(state.pending.is_some_and(|p| p.sent));
}

/// Attempt 1 issued its delete (unsent) before a restart whose recovery found its runner busy:
/// adopted with its cleanup held. Returns the kit and the run's epoch.
fn held_at_recovery() -> (crate::recovery_kit::Kit, Epoch) {
    let kit = crate::recovery_kit::kit();
    kit.previous_run();
    kit.drive(1, crate::recovery_kit::path::deleting(1));
    let (opened, _) = kit.open(1);
    let saga = AttemptSaga::new(&kit.store, kit.sessions.clone(), SagaConfig::default());
    let attempt = crate::recovery_kit::attempt(1);
    let busy = BTreeMap::from([(attempt, GithubView::Busy)]);
    let listing = crate::recovery_kit::inventory(
        0x2,
        opened.epoch,
        vec![crate::recovery_kit::listed(
            1,
            crate::recovery_kit::instance(),
            true,
        )],
    );
    let recovery = block_on(kit.startup(false).recover(&listing, &busy, &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        matches!(&recovery, Recovery::Completed(r) if r.held == vec![attempt]),
        "{recovery:?}"
    );
    let state = kit.state(1);
    assert!(state.cleanup_held && state.epoch == opened.epoch);
    (kit, opened.epoch)
}
