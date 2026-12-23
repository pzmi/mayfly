//! P16's thresholds, read from the case's opening.

use mayfly_control_domain::attempt::QuarantineReason;
use mayfly_control_domain::operations::quarantine::{
    Case, EscalateAfter, EscalationLevel, Holds, level_due, next_escalation,
};
use mayfly_domain::{AttemptId, Millis};

const HOUR: u64 = 3_600_000;

#[test]
fn should_be_due_each_level_at_its_threshold_when_a_case_ages() {
    // given
    let opened = 1_000;
    let case = Case {
        attempt_id: AttemptId::from_u128(1),
        reason: QuarantineReason::ForensicRetention,
        instance_id: None,
        holds: Holds {
            disk_bytes: 1,
            memory_bytes: None,
            macos_guest: false,
        },
        evidence: Vec::new(),
        opened_at: Millis::new(opened),
    };
    let after = EscalateAfter::default();
    let at = |age: u64| Millis::new(opened + age);

    // when
    let levels = [
        0,
        4 * HOUR - 1,
        4 * HOUR,
        24 * HOUR - 1,
        24 * HOUR,
        9_000 * HOUR,
    ]
    .map(|age| level_due(after, &case, at(age)));
    let next = [
        None,
        Some(EscalationLevel::Ticket),
        Some(EscalationLevel::Page),
    ]
    .map(|level| next_escalation(after, &case, level));

    // then: nothing comes after the page
    let (ticket, page) = (Some(EscalationLevel::Ticket), Some(EscalationLevel::Page));
    assert_eq!(levels, [None, None, ticket, ticket, page, page]);
    assert_eq!(next, [Some(at(4 * HOUR)), Some(at(24 * HOUR)), None]);
}
