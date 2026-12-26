//! What follows from each refusal of the data plane (CP-18, component level): one table,
//! `tests/fixtures/refusals.txt`, and the walk that compares each of its rows with what the
//! functions that decide it really do. They are far apart: the inbox reads the protocol's reason,
//! the attempt decides on retry, quarantine and cleanup, the pool on what its breaker counts, the
//! projection and the pass on the hold. Each `match` is exhaustive by itself; only the table says
//! that they agree.
//!
//! No list of the reasons is kept here: serde names every variant of both enums
//! ([`names`]), so a new one fails the walk until it has its row.

use std::collections::BTreeMap;
use std::fmt::Debug;

use mayfly_control::delivery::Kicks;
use mayfly_control::inbox::{self, PlacementRefusal};
use mayfly_control::reconciler::{Reconciler, ReconcilerConfig};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, AttemptState, DirectiveTag, Fact, GuestFacts, GuestOs,
    Observation, Phase, QuarantineReason, RefusalReason, RetireReason, SagaStep, StartAttempt,
    next_step,
};
use mayfly_control_domain::pool::first_failure;
use mayfly_control_domain::{Actor, Aggregate as _, Command};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest,
    Millis, ObservationId, PoolName, ProviderInstanceId, Sample as _, SecretHandleId, Slot,
};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::FakeClock;
use mayfly_testkit::fleet::{self, EPOCH, PoolSpec, T0, World};
use mayfly_testkit::journal::MemoryJournal;
use serde::de::DeserializeOwned;

const TABLE: &str = include_str!("../fixtures/refusals.txt");

/// The tries an attempt of the walk may spend on one stage; more than one, so a retry shows.
const BUDGET: u32 = 2;

/// Where an attempt stands when its directive is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    /// On its way to a job: the first directive of this kind.
    Serving(DirectiveTag),
    /// The fresh verification of its activation (I22).
    Activating,
    /// Retired, its VM running: the first directive of this kind.
    Retired(DirectiveTag),
    /// Quarantined, its VM running: the stop.
    Quarantined,
}

/// The table's columns after the reason: each with the refused directives it speaks for. Two
/// that behave differently under one heading show as two outcomes, which no row holds.
const COLUMNS: [(&str, &[At]); 7] = [
    (
        "clone, verify",
        &[
            At::Serving(DirectiveTag::CloneVm),
            At::Serving(DirectiveTag::VerifyGuest),
            At::Activating,
        ],
    ),
    ("start", &[At::Serving(DirectiveTag::StartVm)]),
    ("launch", &[At::Serving(DirectiveTag::LaunchRunner)]),
    (
        "diagnostics",
        &[At::Retired(DirectiveTag::ExportDiagnostics)],
    ),
    ("stop", &[At::Retired(DirectiveTag::StopVm)]),
    ("delete", &[At::Retired(DirectiveTag::DeleteVm)]),
    ("stop in quarantine", &[At::Quarantined]),
];

/// The heading of the last column.
const HOLD: &str = "holds the host";

/// Every variant of `R`, by its serialised name: serde lists them all when it refuses one that
/// does not exist.
fn names<R: DeserializeOwned + Debug>() -> Vec<String> {
    let refused = serde_json::from_str::<R>("\"no_such_reason\"").map_or_else(
        |refused| refused.to_string(),
        |reason| panic!("no variant has this name: {reason:?}"),
    );
    let (_, expected) = refused
        .split_once("expected ")
        .unwrap_or_else(|| panic!("serde no longer lists the variants: {refused}"));
    let names: Vec<String> = expected
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect();
    assert!(names.len() > 1, "{refused}");
    names
}

/// Every value of the protocol's reason `name`: itself, or one per resource dimension.
fn protocol_values(name: &str) -> Vec<mayfly_protocol::RefusalReason> {
    if let Ok(plain) = serde_json::from_value(serde_json::json!(name)) {
        return vec![plain];
    }
    mayfly_protocol::ResourceDimension::ALL
        .iter()
        .map(|dimension| {
            serde_json::from_value(serde_json::json!({ name: { "dimension": dimension } }))
                .unwrap_or_else(|e| panic!("{name} needs a sample value here: {e}"))
        })
        .collect()
}

fn attempt_value(name: &str) -> RefusalReason {
    serde_json::from_value(serde_json::json!(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn name_of(reason: RefusalReason) -> String {
    match serde_json::to_value(reason) {
        Ok(serde_json::Value::String(name)) => name,
        other => panic!("{other:?}"),
    }
}

/// One attempt, driven by its own `decide` and the saga's `next_step`.
struct Walk {
    state: AttemptState,
    history: Vec<AttemptEvent>,
    ids: u128,
}

impl Walk {
    fn new() -> Self {
        let mut walk = Self {
            state: Attempt::initial(),
            history: Vec::new(),
            ids: 0,
        };
        walk.send(AttemptCommand::StartAttempt(StartAttempt {
            attempt_id: AttemptId::from_u128(1),
            host_id: HostId::sample(),
            slot: Slot::new(0),
            generation: Generation::FIRST,
            pool: PoolName::sample(),
            image_digest: ImageDigest::sample(),
            retry_budget: BUDGET,
        }));
        walk
    }

    fn id(&mut self) -> u128 {
        self.ids += 1;
        self.ids
    }

    fn send(&mut self, body: AttemptCommand) {
        let command = Command::new(
            CommandId::from_u128(self.id()),
            Millis::new(1_000),
            Epoch::FIRST,
            Actor::Automation { policy: "walk" },
            body,
        );
        let events = Attempt::decide(&self.state, command)
            .unwrap_or_else(|e| panic!("{e:?} in {:?}", self.state.phase));
        for event in events {
            self.state = Attempt::evolve(self.state.clone(), &event);
            self.history.push(event);
        }
    }

    fn observe(&mut self, fact: Fact) {
        let observation_id = ObservationId::from_u128(self.id());
        self.send(AttemptCommand::RecordObservation(Observation {
            observation_id,
            epoch: Epoch::FIRST,
            generation: Generation::FIRST,
            fact,
        }));
    }

    /// Issues the saga's next directive and returns its kind; `None` when it has none.
    fn issue(&mut self) -> Option<DirectiveTag> {
        let SagaStep::Issue(kind) = next_step(&self.state) else {
            return None;
        };
        let directive_id = DirectiveId::from_u128(self.id());
        self.send(AttemptCommand::IssueNext {
            directive_id,
            deadline: Deadline::at(Millis::new(60_000)),
        });
        Some(kind.tag())
    }

    fn pending(&self) -> DirectiveId {
        self.state
            .pending
            .map(|p| p.directive_id)
            .unwrap_or_else(|| panic!("no directive pending in {:?}", self.state.phase))
    }

    /// The pending directive did what it was asked.
    fn succeed(&mut self, tag: DirectiveTag) {
        let directive_id = self.pending();
        self.observe(match tag {
            DirectiveTag::CloneVm => Fact::VmCloned {
                directive_id,
                instance_id: ProviderInstanceId::sample(),
            },
            DirectiveTag::StartVm => Fact::VmBooted { directive_id },
            DirectiveTag::VerifyGuest => Fact::GuestVerified {
                directive_id,
                facts: GuestFacts {
                    os: GuestOs::Linux,
                    uptime: Millis::new(1_000),
                },
            },
            DirectiveTag::LaunchRunner => Fact::RunnerLaunched { directive_id },
            DirectiveTag::ExportDiagnostics => Fact::DiagnosticsExported {
                directive_id,
                bytes: 1,
                sha256: [7; 32],
            },
            DirectiveTag::StopVm => Fact::VmStopped { directive_id },
            DirectiveTag::DeleteVm => Fact::VmDeleted { directive_id },
        });
    }

    /// Goes on, every directive done, until one of kind `tag` is pending; where the saga has
    /// nothing to do, the activation's policies act.
    fn until(&mut self, tag: DirectiveTag) {
        loop {
            match self.issue() {
                Some(issued) if issued == tag => return,
                Some(issued) => self.succeed(issued),
                None if self.state.phase == Phase::Prepared => self.activate(),
                None if self.state.phase == Phase::Activating => {
                    let (handle_id, registration_ref) = (
                        SecretHandleId::from_u128(self.id()),
                        EventId::from_u128(self.id()),
                    );
                    self.send(AttemptCommand::RecordJitHandle {
                        handle_id,
                        registration_ref,
                    });
                }
                None => panic!("no {tag:?} is ever sent: {:?}", self.state.phase),
            }
        }
    }

    fn activate(&mut self) {
        let grant_ref = EventId::from_u128(self.id());
        self.send(AttemptCommand::BeginActivation { grant_ref });
    }

    /// Prepared, its VM running and no runner ever registered.
    fn prepare(&mut self) {
        while self.state.phase != Phase::Prepared {
            let tag = self.issue().unwrap_or_else(|| panic!("never prepared"));
            self.succeed(tag);
        }
    }

    /// An attempt whose directive at `at` is pending.
    fn to(at: At) -> (Self, DirectiveTag) {
        let mut walk = Self::new();
        let tag = match at {
            At::Serving(tag) => tag,
            At::Activating => {
                walk.prepare();
                walk.activate();
                DirectiveTag::VerifyGuest
            }
            At::Retired(tag) => {
                walk.prepare();
                walk.send(AttemptCommand::RequestRetirement {
                    reason: RetireReason::Surplus,
                });
                tag
            }
            At::Quarantined => {
                walk.prepare();
                walk.send(AttemptCommand::Quarantine {
                    reason: QuarantineReason::ForensicRetention,
                });
                DirectiveTag::StopVm
            }
        };
        walk.until(tag);
        (walk, tag)
    }
}

/// What follows when every try of the directive at `at` is refused for `reason`, in the table's
/// words: whether it is sent again, where the attempt ends up, and whether the breaker counts it.
fn outcome(at: At, reason: RefusalReason) -> String {
    let (mut walk, tag) = Walk::to(at);
    let mut words = Vec::new();
    for tries in 1.. {
        assert!(tries <= 10, "{at:?} refused {reason:?} is retried for ever");
        let directive_id = walk.pending();
        walk.observe(Fact::DirectiveRefused {
            directive_id,
            reason,
        });
        if tries == 2 {
            words.push("retry");
        }
        // a stop that quarantine sends is another matter: its own column
        let entered_quarantine =
            at != At::Quarantined && matches!(walk.state.phase, Phase::Quarantined { .. });
        match next_step(&walk.state) {
            SagaStep::Issue(next) if next.tag() == tag && !entered_quarantine => {
                let _ = walk.issue();
            }
            // only what never began waits for a time (CP-35)
            SagaStep::IssueAt { .. } => panic!("{at:?} refused {reason:?} is held"),
            SagaStep::Issue(_)
            | SagaStep::AwaitAnswer { .. }
            | SagaStep::Close
            | SagaStep::Idle => break,
        }
    }
    words.push(match (at, walk.state.phase) {
        (At::Retired(_), Phase::Retiring) => "goes on",
        // with no VM cloned there is nothing to clean up
        (At::Serving(_) | At::Activating, Phase::Retiring | Phase::Deleted) => "retired",
        (At::Quarantined, Phase::Quarantined { .. }) => "stays",
        (_, Phase::Quarantined { .. }) => "quarantined",
        (_, Phase::Lost) => "vanished",
        (_, other) => panic!("the table has no word for {other:?}, after {at:?} and {reason:?}"),
    });
    if first_failure(&walk.history, false).is_some() {
        words.push("counts");
    }
    words.join(", ")
}

/// Whether a pass that reads a clone refused for `reason` admits nothing more on its host.
fn holds_the_host(reason: RefusalReason) -> bool {
    let journal = MemoryJournal::new();
    let store = fleet::store(&journal, &FakeClock::at(T0));
    let mut world = World::new(&store);
    let pool = PoolName::sample();
    world.register_host("h1", fleet::report(32, 0, 8));
    world.configure_pool(PoolSpec {
        name: pool.clone(),
        os: GuestOs::Linux,
        memory_gib: 4,
        max_running: 4,
        min_prepared: 0,
        breaker: 3,
    });
    world.trusted_jobs(&pool, 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let _ = pass();
    for (host, attempt) in world.unstarted() {
        assert!(world.start(&host, attempt));
        world.progress(attempt, None);
        world.progress(attempt, Some(reason));
    }
    assert_eq!(world.leased_attempts().len(), 1);
    !pass().pass.memory.held.is_empty()
}

/// The rows the code gives, `heading/reason` to its cells.
fn walked() -> BTreeMap<String, Vec<String>> {
    let mut rows = BTreeMap::new();
    for name in names::<mayfly_protocol::RefusalReason>() {
        let mut read: Vec<String> = protocol_values(&name)
            .into_iter()
            .map(|reason| name_of(inbox::refusal(reason)))
            .collect();
        read.dedup();
        let mut placement: Vec<&str> = protocol_values(&name)
            .into_iter()
            .map(|reason| match inbox::placement_refusal(reason) {
                PlacementRefusal::Declined(..) => "waits",
                PlacementRefusal::Refused(_) => "refused",
            })
            .collect();
        placement.dedup();
        let cells = vec![read.join(" or "), placement.join(" or ")];
        rows.insert(format!("protocol/{name}"), cells);
    }
    for name in names::<RefusalReason>() {
        let reason = attempt_value(&name);
        let mut cells: Vec<String> = COLUMNS
            .iter()
            .map(|(_, places)| {
                let mut seen: Vec<String> = places.iter().map(|at| outcome(*at, reason)).collect();
                seen.dedup();
                seen.join(" or ")
            })
            .collect();
        cells.push(if holds_the_host(reason) { "yes" } else { "no" }.to_owned());
        rows.insert(format!("attempt/{name}"), cells);
    }
    rows
}

/// The cells of a table's line, `None` for prose and rules.
fn cells(line: &str) -> Option<Vec<String>> {
    let inner = line.trim().strip_prefix('|')?.strip_suffix('|')?;
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_owned()).collect();
    (!cells.iter().all(|c| c.starts_with(":-"))).then_some(cells)
}

/// The rows `table` writes, as [`walked`] gives them; a heading that is not the walk's, a row
/// before any heading and a reason written twice are differences too.
fn written(table: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let attempt_heading: Vec<&str> = std::iter::once("attempt's reason")
        .chain(COLUMNS.iter().map(|(heading, _)| *heading))
        .chain([HOLD])
        .collect();
    let mut rows = BTreeMap::new();
    let mut section = None;
    for line in table.lines() {
        let Some(row) = cells(line) else { continue };
        if row == ["protocol's reason", "read as", "a placement"] {
            section = Some("protocol");
        } else if row == attempt_heading {
            section = Some("attempt");
        } else {
            let section = section.ok_or_else(|| format!("no heading before {line}"))?;
            let (reason, rest) = row.split_first().ok_or("an empty row")?;
            if rows
                .insert(format!("{section}/{reason}"), rest.to_vec())
                .is_some()
            {
                return Err(format!("{section}/{reason} is written twice"));
            }
        }
    }
    Ok(rows)
}

/// Every row on which `table` and `walked` differ, one line each.
fn differences(table: &str, walked: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let written = match written(table) {
        Ok(rows) => rows,
        Err(wrong) => return vec![wrong],
    };
    let mut out = Vec::new();
    for (reason, does) in walked {
        match written.get(reason) {
            None => out.push(format!("{reason} has no row; the code does {does:?}")),
            Some(says) if says != does => {
                out.push(format!(
                    "{reason}: the table says {says:?}, the code does {does:?}"
                ));
            }
            Some(_) => {}
        }
    }
    out.extend(
        written
            .keys()
            .filter(|reason| !walked.contains_key(*reason))
            .map(|reason| format!("{reason} is no reason")),
    );
    out
}

#[test]
fn should_do_what_the_table_says_when_each_reason_is_walked_through_the_code() {
    // given
    let does = walked();

    // when
    let differences = differences(TABLE, &does);

    // then: a deliberate change of what follows from a refusal changes its row in the same commit
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn should_name_the_row_when_a_cell_is_wrong_or_a_row_is_missing_or_unknown() {
    // given
    let does = walked();
    let rows: Vec<(usize, Vec<String>)> = TABLE
        .lines()
        .enumerate()
        .filter_map(|(n, line)| cells(line).map(|c| (n, c)))
        .filter(|(_, c)| c.first().is_some_and(|r| !r.contains(' ')))
        .collect();
    let with_line = |n: usize, new: Option<String>| {
        let lines = TABLE.lines().map(str::to_owned).enumerate();
        lines
            .filter_map(|(at, line)| if at == n { new.clone() } else { Some(line) })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let line = |cells: &[String]| format!("| {} |", cells.join(" | "));

    // when: each cell of each row changed, each row left out, and a reason that does not exist
    let mut changed = Vec::new();
    let mut left_out = Vec::new();
    for (n, row) in &rows {
        for cell in 1..row.len() {
            let mut wrong = row.clone();
            wrong[cell].push_str(" not");
            changed.push((row[0].clone(), with_line(*n, Some(line(&wrong)))));
        }
        left_out.push((row[0].clone(), with_line(*n, None)));
    }
    let (last, row) = &rows[rows.len() - 1];
    let mut invented = row.clone();
    invented[0] = "invented".to_owned();
    let unknown = with_line(*last, Some(format!("{}\n{}", line(row), line(&invented))));

    // then: one difference each, which names the reason
    assert_eq!(rows.len(), does.len());
    for (reason, table) in changed.iter().chain(&left_out) {
        let found = differences(table, &does);
        assert_eq!(found.len(), 1, "{reason}: {found:?}");
        assert!(found[0].contains(reason.as_str()), "{reason}: {found:?}");
    }
    assert_eq!(
        differences(&unknown, &does),
        ["attempt/invented is no reason"]
    );
}
