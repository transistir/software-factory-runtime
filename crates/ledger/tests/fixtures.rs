//! Acceptance tests of the M0-01 ledger spike.
//!
//! - `LG1`-`LG16`: the fixtures of the part 11 table, each asserting its "Then".
//! - The other tests cover what one fixture cannot: the other answers a destination
//!   can give, who may approve a resend, what raw SQL cannot do, the crash points a
//!   process can die at, and the guards (one writer, the event envelope).
//!
//! What each fixture covers and leaves out is listed in `docs/m0-ledger-spike.md`.

use std::fs;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{RwLock, RwLockReadGuard};

use ledger::fake::{FakeDestination, SendBehaviour};
use ledger::{
    Actor, AppendOutcome, Bindings, Check, DecisionContext, Destination, EVENT_SCHEMA_VERSION,
    EffectIntent, Event, EventFilter, IntentKind, IntentState, Ledger, LedgerError, NewEvent,
    NewIntent, OwnerApproval, Preconditions, Recheck, RecoveryReport, SCHEMA_VERSION, SendReport,
    Sent, Verdict, event_kind,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

// ---------------------------------------------------------------- helpers

const POLICY: &str = "2026.12.01";

/// The owner these ledgers are opened with: the one person whose approval can resend
/// a reconciled intent.
const OWNER: &str = "owner";

/// Held for writing while a test starts a child process, and for reading while a test
/// opens a ledger again.
///
/// The tests run as threads of one process. Between the fork and the exec, a child has a
/// copy of every file this process has open, the writer locks of other tests included, so
/// a lock that its test has just dropped is still taken. `spawn` returns after the exec,
/// which closes the copies; until then no test opens a ledger again.
static SPAWNING: RwLock<()> = RwLock::new(());

fn no_spawn() -> RwLockReadGuard<'static, ()> {
    SPAWNING.read().unwrap()
}

/// Open a ledger again after its last writer let go of it.
fn open(db: &Path) -> Result<Ledger, LedgerError> {
    let _no_spawn = no_spawn();
    Ledger::open(db)
}

/// The same, with the owner.
fn open_as_owner(db: &Path) -> Result<Ledger, LedgerError> {
    let _no_spawn = no_spawn();
    Ledger::open_with_owner(db, OWNER)
}

/// A fresh ledger on disk, as the control plane opens it: with its owner.
fn ledger() -> (TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init_with_owner(&dir.path().join("ledger.db"), OWNER).unwrap();
    (dir, ledger)
}

/// A fresh ledger opened without an owner, the way a tool that never resends opens one.
fn ledger_without_owner() -> (TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    (dir, ledger)
}

/// A commit id: 40 hex characters, distinct per `n`.
fn commit(n: u8) -> String {
    format!("{n:040x}")
}

fn bindings() -> Bindings {
    Bindings {
        candidate_commit: commit(1),
        base_commit: commit(2),
        spec_hash: format!("{}1", "a".repeat(63)),
        policy_version: POLICY.to_owned(),
        grant: "grant-7".to_owned(),
    }
}

/// An effect for issue 42, task 7, decided by rule `M1`. `main_is_at` is the
/// precondition "main is still at this commit".
fn intent(kind: IntentKind, operation_id: &str, main_is_at: Option<&str>) -> NewIntent {
    NewIntent {
        operation_id: operation_id.to_owned(),
        kind,
        bindings: bindings(),
        preconditions: Preconditions {
            main_is_at: main_is_at.map(str::to_owned),
        },
        retry_of: None,
        issue: Some("42".to_owned()),
        task: Some("task-7".to_owned()),
        actor: Actor::rule("M1"),
    }
}

fn passed(_: &EffectIntent) -> Recheck {
    Recheck::Passed {
        rule: "permit".to_owned(),
    }
}

/// The owner's approval, naming the message it came from.
fn approval() -> OwnerApproval {
    OwnerApproval {
        who: OWNER.to_owned(),
        reference: "telegram:1287".to_owned(),
    }
}

fn kinds(ledger: &Ledger) -> Vec<String> {
    ledger
        .events(EventFilter::all())
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

/// The kinds of the events about intents, with `ledger.migrated` left out.
fn intent_kinds(ledger: &Ledger) -> Vec<String> {
    kinds(ledger)
        .into_iter()
        .filter(|kind| kind.starts_with("intent."))
        .collect()
}

/// The questions put to the owner, oldest first.
fn requests(ledger: &Ledger) -> Vec<Event> {
    ledger
        .events(EventFilter::kind(event_kind::HUMAN_DECISION_REQUESTED))
        .unwrap()
}

/// The intent an event is about.
fn about(event: &Event) -> Uuid {
    Uuid::parse_str(event.payload["effect_id"].as_str().unwrap()).unwrap()
}

/// A push whose answer was lost: planned, then sent once with `destination`'s first
/// behaviour. It is `unknown` when this returns.
fn lost_push_with(
    ledger: &mut Ledger,
    operation_id: &str,
    destination: FakeDestination,
) -> (EffectIntent, FakeDestination) {
    let push = ledger
        .plan_intent(intent(IntentKind::CandidatePush, operation_id, None))
        .unwrap();
    assert!(matches!(
        ledger.send(push.effect_id, &destination, passed),
        Err(LedgerError::OutcomeUnknown { .. })
    ));
    assert_eq!(
        ledger.intent(push.effect_id).unwrap().state,
        IntentState::Unknown
    );
    (push, destination)
}

/// A push whose call never reached its destination and whose answer was lost:
/// `unknown`, and the destination does not have it.
fn lost_push(ledger: &mut Ledger, operation_id: &str) -> (EffectIntent, FakeDestination) {
    lost_push_with(
        ledger,
        operation_id,
        FakeDestination::new().script([SendBehaviour::NeverArrive]),
    )
}

/// Ask `destination` about `push`, which it does not have: the push comes back
/// `reconciled`, with the owner asked.
fn not_found(
    ledger: &mut Ledger,
    push: &EffectIntent,
    destination: &FakeDestination,
) -> EffectIntent {
    let reconciled = ledger.reconcile(push.effect_id, destination).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled, "{reconciled:?}");
    reconciled
}

fn event(kind: &str) -> NewEvent {
    NewEvent::new(kind, Actor::system("test"), json!({ "note": "fixture" }))
}

/// The one element of `items`.
fn one<T: std::fmt::Debug>(items: Vec<T>, what: &str) -> T {
    assert_eq!(items.len(), 1, "exactly one {what}");
    items.into_iter().next().unwrap()
}

// --------------------------------------------------- crash: the child side
//
// A crash test runs its own test function in a child process (`--exact <test name>`),
// which walks a scenario up to the crash point and reports it. The parent then kills
// the child with SIGKILL, the way the OOM killer or `kill -9` ends a process: no
// destructors, no rollback, no clean close. (Not `abort()`: a core dump would be
// handed to the system's crash handler on every run.) The parent reopens the ledger.
// The destination is remote and survives the crash, so the child reports what it
// holds and the parent rebuilds it from that.

const CHILD_STAGE: &str = "LEDGER_CRASH_STAGE";
const CHILD_DB: &str = "LEDGER_CRASH_DB";
const READY_TO_DIE: &str = "LEDGER_CRASH_READY ";
/// How long the parent waits for the child to reach its crash point.
const CHILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// In the child: the point to die at, and the ledger to work on.
fn child_stage() -> Option<(String, PathBuf)> {
    let stage = std::env::var(CHILD_STAGE).ok()?;
    Some((stage, PathBuf::from(std::env::var(CHILD_DB).unwrap())))
}

/// The crash point. Report the destination's state and wait here to be killed: the
/// ledger is left exactly as a crash leaves it.
fn crash_now(destination: &FakeDestination) -> ! {
    let state = json!({
        "applied": destination.applied(),
        "send_calls": destination.send_calls(),
    });
    println!("{READY_TO_DIE}{state}");
    std::io::stdout().flush().ok();
    loop {
        std::thread::park();
    }
}

/// Run the child of test `test` up to `stage`, kill it there, and return the
/// destination it left behind. The parent counts its own sends from zero.
fn crash(test: &str, stage: &str, db: &Path) -> FakeDestination {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let spawning = SPAWNING.write().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_STAGE, stage)
        .env(CHILD_DB, db)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the crashing child");
    drop(spawning);

    // The report arrives on a thread, so the parent can stop waiting.
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let waiting = std::thread::spawn(move || {
        let report = stdout
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix(READY_TO_DIE).map(str::to_owned));
        tx.send(report).ok();
    });
    let report = match rx.recv_timeout(CHILD_TIMEOUT) {
        Ok(report) => report,
        Err(_) => {
            child.kill().unwrap();
            child.wait().unwrap();
            waiting.join().unwrap();
            panic!("{test}: the child did not reach its crash point ({stage}) in time");
        }
    };

    // The process dies here: nothing it had open is rolled back or closed.
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(
        status.signal(),
        Some(9),
        "{test}: the child must die by SIGKILL"
    );
    let report = report.unwrap_or_else(|| {
        panic!("{test}: the child exited before reaching its crash point ({stage})")
    });

    let report: Value = serde_json::from_str(&report).unwrap();
    let applied: Vec<(String, String)> = report["applied"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            (
                pair[0].as_str().unwrap().to_owned(),
                pair[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    FakeDestination::with_applied(applied)
}

/// By raw SQL, the way the library writes: a new commit with one `kind` event in it
/// about `effect_id`. Returns the commit's sequence.
fn raw_commit(raw: &rusqlite::Connection, effect_id: Uuid, kind: &str) -> i64 {
    const AT: &str = "2026-12-13T00:00:00Z";
    raw.execute(
        "INSERT INTO commits (sequence, committed_at)
         VALUES ((SELECT COALESCE(MAX(sequence), 0) + 1 FROM commits), ?1)",
        [AT],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO events (sequence, ordinal, event_id, schema_version, kind, occurred_at,
                             issue, task, actor_kind, actor_id, policy_version, payload)
         VALUES ((SELECT MAX(sequence) FROM commits), 0, ?1, ?2, ?3, ?4,
                 NULL, NULL, 'system', 'another process', '', ?5)",
        rusqlite::params![
            Uuid::new_v4().to_string(),
            EVENT_SCHEMA_VERSION,
            kind,
            AT,
            json!({ "effect_id": effect_id }).to_string(),
        ],
    )
    .unwrap();
    raw.query_row("SELECT MAX(sequence) FROM commits", [], |row| row.get(0))
        .unwrap()
}

/// Move an intent to state `to` by raw SQL on a commit that holds its event: the
/// write the schema's trigger accepts. Leave out the commit, the event or the new
/// `updated_seq`, and the state cannot change
/// (`raw_sql_cannot_change_an_intents_state_without_an_event`).
fn raw_move(raw: &rusqlite::Connection, effect_id: Uuid, to: &str) {
    raw_commit(raw, effect_id, &format!("intent.{to}"));
    let changed = raw
        .execute(
            "UPDATE effect_intents
             SET state = ?2, updated_seq = (SELECT MAX(sequence) FROM commits)
             WHERE effect_id = ?1",
            rusqlite::params![effect_id.to_string(), to],
        )
        .unwrap();
    assert_eq!(changed, 1, "the intent {effect_id} moved to {to}");
}

// ------------------------------------------------------------------- LG1

const LG1_OPERATION: &str = "push:luandro/guia-la:fix-42";

/// LG1. Crash after push intent, before outcome: outcome reconciled from GitHub; no
/// second push. The child is the control plane that dies; the fake is GitHub.
#[test]
fn lg1_crash_after_push_intent_before_outcome() {
    if let Some((stage, db)) = child_stage() {
        lg1_crash_scenario(&stage, &db);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let destination = crash(
        "lg1_crash_after_push_intent_before_outcome",
        "after_apply",
        &db,
    );

    // GitHub applied exactly one push, and the control plane died before recording it.
    assert_eq!(destination.applied().len(), 1);
    let mut ledger = open(&db).unwrap();
    let planned = ledger.intents().unwrap();
    assert_eq!(planned.len(), 1, "exactly one push intent was planned");
    let push = planned[0].clone();
    assert_eq!(push.state, IntentState::Sent);

    // Restart: the outcome is reconciled from the destination before anything is retried.
    let recovery = ledger.recover(&destination).unwrap();
    let after = ledger.intent(push.effect_id).unwrap();
    // `sent` with no outcome became `unknown`, then the destination settled it.
    let unknown = one(recovery.marked_unknown, "intent marked unknown");
    assert_eq!(unknown.effect_id, push.effect_id);
    assert_eq!(unknown.state, IntentState::Unknown);
    assert_eq!(recovery.done, std::slice::from_ref(&after));
    assert!(recovery.held_again.is_empty() && recovery.reconciled.is_empty());

    // Outcome reconciled from GitHub ...
    assert_eq!(after.state, IntentState::Done);
    assert_eq!(after.destination_ref.as_deref(), Some("ref-1"));
    // ... and no second push: recovery sent nothing, and the operation is not planned again.
    assert_eq!(destination.send_calls(), 0);
    assert_eq!(
        destination.applied(),
        [(after.idempotency_key.clone(), "ref-1".to_owned())]
    );
    assert!(matches!(
        ledger.plan_intent(intent(IntentKind::CandidatePush, LG1_OPERATION, None)),
        Err(LedgerError::OperationAlreadyPlanned {
            state: IntentState::Done,
            ..
        })
    ));
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
            "intent.done",
        ]
    );
}

/// The child: plan the push, send it, and die before the outcome is recorded.
fn lg1_crash_scenario(stage: &str, db: &Path) -> ! {
    assert_eq!(stage, "after_apply");
    let destination = FakeDestination::new();
    let (mut ledger, _) = Ledger::init(db).unwrap();
    let planned = ledger
        .plan_intent(intent(IntentKind::CandidatePush, LG1_OPERATION, None))
        .unwrap();
    let authorized = ledger.authorize(planned.effect_id, passed).unwrap();
    let sent = ledger.mark_sent(authorized.effect_id).unwrap();
    destination.send(&sent);
    crash_now(&destination);
}

// ------------------------------------------------------------------- LG2

/// LG2. A person changes a priority label: recorded as an input event; state files
/// re-exported.
///
/// This test covers the first half only. The re-export of state files (the Kanban and
/// the factory map, M1-06) is not built in the spike, so what is asserted here is
/// that the ledger holds the change as an input event and gives it to any reader,
/// which is what an exporter would read.
#[test]
fn lg2_label_change_by_a_person_is_recorded_as_an_input_event() {
    let (dir, mut ledger) = ledger();
    let before = ledger.last_sequence().unwrap();

    // The control plane observes that a person changed the priority label of issue 42.
    let mut change = NewEvent::new(
        "input.label_changed",
        Actor::person("luandro"),
        json!({ "label": "priority", "from": "P2", "to": "P1" }),
    );
    change.issue = Some("42".to_owned());
    let appended = ledger.append(vec![change]).unwrap();
    let [AppendOutcome::Stored(change)] = appended.as_slice() else {
        panic!("a new event is stored");
    };

    assert_eq!(change.kind, "input.label_changed");
    assert_eq!(change.actor, Actor::person("luandro"));
    assert_eq!(change.issue.as_deref(), Some("42"));
    assert_eq!(change.sequence, before + 1);
    assert_eq!(change.payload["from"], "P2");
    assert_eq!(change.payload["to"], "P1");

    // A reader that rebuilds issue 42 from the ledger sees the change, also after a
    // restart, from a read-only handle.
    drop(ledger);
    let ledger = Ledger::open_readonly(&dir.path().join("ledger.db")).unwrap();
    let inputs = ledger.events(EventFilter::issue("42")).unwrap();
    assert_eq!(inputs, std::slice::from_ref(change));
}

// ------------------------------------------------------------------- LG3

/// LG3. Stale worker writes after its fence changed: refused.
#[test]
fn lg3_stale_worker_write_after_its_fence_changed_is_refused() {
    let (_dir, mut ledger) = ledger();
    let old_fence = "fence-0000-0000-0000-0001";
    let new_fence = "fence-0000-0000-0000-0002";
    let observation = |note: &str| {
        NewEvent::new(
            "attempt.observation",
            Actor::model("gpt-5.4"),
            json!({ "note": note }),
        )
    };

    // Task 7 is given to a worker; its observations are recorded through the control plane.
    ledger
        .transact(|tx| tx.set_fence("task-7", old_fence, Actor::system("dispatcher")))
        .unwrap();
    let first = ledger
        .transact(|tx| tx.append_fenced("task-7", old_fence, observation("first")))
        .unwrap();
    assert!(matches!(first, AppendOutcome::Stored(_)));

    // The fence changes: the task has a new owner (a restart, or the lease was lost).
    ledger
        .transact(|tx| tx.set_fence("task-7", new_fence, Actor::system("dispatcher")))
        .unwrap();

    // The stale owner writes again: refused, and nothing is stored.
    let events_before = ledger.last_sequence().unwrap();
    let error = ledger
        .transact(|tx| tx.append_fenced("task-7", old_fence, observation("stale")))
        .unwrap_err();
    assert!(
        matches!(
            error,
            LedgerError::StaleFence { ref task } if task == "task-7"
        ),
        "{error}"
    );
    assert_eq!(error.code(), "STALE_FENCE");
    assert!(!error.is_retryable());
    assert_eq!(ledger.last_sequence().unwrap(), events_before);
    assert!(
        ledger
            .events(EventFilter::all())
            .unwrap()
            .iter()
            .all(|event| event.payload["note"] != "stale")
    );

    // The new owner's write is recorded.
    let fresh = ledger
        .transact(|tx| tx.append_fenced("task-7", new_fence, observation("fresh")))
        .unwrap();
    assert!(matches!(fresh, AppendOutcome::Stored(_)));

    // A write for a task that never had a fence is refused too.
    assert!(matches!(
        ledger.transact(|tx| tx.append_fenced("task-99", new_fence, observation("no fence"))),
        Err(LedgerError::FenceNotFound { .. })
    ));

    assert_eq!(
        kinds(&ledger),
        [
            "ledger.migrated",
            "ledger.migrated",
            "task.fence_changed",
            "attempt.observation",
            "task.fence_changed",
            "attempt.observation",
        ]
    );
}

// ------------------------------------------------------------------- LG4

/// A stand-in for `next_action` (M0-02): pure, it reads nothing but its inputs.
fn next_action(inputs: &Value) -> Verdict {
    let obligations = inputs["obligations"].as_array().map_or(0, Vec::len);
    let (rule_id, action) = if obligations >= 2 {
        ("B2", "senior_review")
    } else {
        ("B1", "cheapest_qualified")
    };
    Verdict {
        rule_id: rule_id.to_owned(),
        action: action.to_owned(),
        reason: format!("{obligations} obligations"),
    }
}

/// LG4. Replay a decision from its snapshot hash: same action and rule id.
///
/// The ledger half of the fixture: a decision stores its inputs' hash, the inputs and
/// the verdict, and a replay from the hash alone gives the same answer. The decision
/// function itself and the replay tooling are M0-02 and are not built here.
#[test]
fn lg4_replaying_a_decision_from_its_snapshot_hash_gives_the_same_action_and_rule() {
    let (dir, mut ledger) = ledger();
    let context = DecisionContext {
        issue: Some("42".to_owned()),
        task: Some("task-7".to_owned()),
        actor: Actor::rule("B"),
        policy_version: POLICY.to_owned(),
    };
    let inputs = json!({
        "issue": "42",
        "size": "M",
        "obligations": ["tests", "security"],
        "policy_version": POLICY,
    });
    let decision = ledger
        .decide(&inputs, next_action, context.clone())
        .unwrap();
    assert_eq!(decision.rule_id, "B2");
    assert_eq!(decision.action, "senior_review");
    assert_eq!(decision.snapshot_hash.len(), 64);
    assert_eq!(
        ledger.decision(&decision.snapshot_hash).unwrap(),
        Some(decision.clone())
    );

    // Replay after a restart, from the hash alone, on a read-only handle.
    drop(ledger);
    let ledger = Ledger::open_readonly(&dir.path().join("ledger.db")).unwrap();
    let replayed = ledger.replay(&decision.snapshot_hash, next_action).unwrap();
    assert_eq!(replayed.action, decision.action);
    assert_eq!(replayed.rule_id, decision.rule_id);
    assert_eq!(replayed, decision);

    // The same inputs are the same snapshot: deciding again finds the same decision.
    let mut ledger = open(&dir.path().join("ledger.db")).unwrap();
    let again = ledger
        .decide(&inputs, next_action, context.clone())
        .unwrap();
    assert_eq!(again.snapshot_hash, decision.snapshot_hash);
    assert_eq!(again.action, "senior_review");
    assert_eq!(again.rule_id, "B2");

    // Other inputs are another snapshot, with their own answer.
    let other = ledger
        .decide(
            &json!({ "issue": "42", "size": "M", "obligations": ["tests"], "policy_version": POLICY }),
            next_action,
            context,
        )
        .unwrap();
    assert_ne!(other.snapshot_hash, decision.snapshot_hash);
    assert_eq!(other.rule_id, "B1");
    assert_eq!(other.action, "cheapest_qualified");

    // A rule that would now decide differently does not replay silently.
    let changed = ledger
        .replay(&decision.snapshot_hash, |_| Verdict {
            rule_id: "B9".to_owned(),
            action: "ask_owner".to_owned(),
            reason: String::new(),
        })
        .unwrap_err();
    assert!(
        matches!(
            &changed,
            LedgerError::ReplayMismatch { stored, replayed, .. }
                if stored == "B2 -> senior_review" && replayed == "B9 -> ask_owner"
        ),
        "{changed}"
    );
    assert_eq!(changed.code(), "REPLAY_MISMATCH");
}

// ------------------------------------------------------------------- LG5

/// LG5. Model output contains a token-like string: never stored in the ledger.
#[test]
fn lg5_model_output_with_a_token_like_string_is_never_stored() {
    let (dir, mut ledger) = ledger();
    // Invented for this test: the shape of a GitHub token, not a real one.
    let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T";
    let before = ledger.last_sequence().unwrap();

    let output = format!("Clone failed at first; run with GITHUB_TOKEN={token} to reproduce.");
    let mut model_event = NewEvent::new(
        "model.output",
        Actor::model("gpt-5.4"),
        json!({ "output": output }),
    );
    model_event.issue = Some("42".to_owned());
    // Another event in the same transaction: the refusal keeps that one too.
    let innocent = event("attempt.observation");
    let error = ledger.append(vec![innocent, model_event]).unwrap_err();

    assert!(
        matches!(
            &error,
            LedgerError::SecretDetected { field, shape, .. }
                if field == "payload.output" && *shape == "github-token"
        ),
        "{error}"
    );
    assert_eq!(error.code(), "SECRET_DETECTED");
    assert!(!error.is_retryable());
    // The error never carries the value.
    assert!(!error.to_string().contains(token));

    // Nothing reached the ledger: no event, no sequence ...
    assert_eq!(ledger.last_sequence().unwrap(), before);
    assert_eq!(kinds(&ledger), ["ledger.migrated", "ledger.migrated"]);
    // ... and not one byte of any database file, the write-ahead log included.
    drop(ledger);
    let mut files: Vec<PathBuf> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    assert!(files.iter().any(|path| path.ends_with("ledger.db")));
    for path in &files {
        let bytes = fs::read(path).unwrap();
        assert!(
            !bytes
                .windows(token.len())
                .any(|window| window == token.as_bytes()),
            "{} holds the token",
            path.display()
        );
    }
}

/// Every file under `dir`, sorted, with its bytes: the ledger and whatever SQLite
/// keeps beside it.
fn files(dir: &TempDir) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    files.sort();
    files
}

/// The names of those files, in the same order.
fn names(files: &[(PathBuf, Vec<u8>)]) -> Vec<String> {
    files
        .iter()
        .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// `after` holds exactly the files of `before`, and not a byte of them differs. A
/// failure says which file changed and where; it does not print the files.
fn assert_nothing_written(before: &[(PathBuf, Vec<u8>)], after: &[(PathBuf, Vec<u8>)]) {
    assert_eq!(names(after), names(before), "the same files, and no others");
    for ((path, was), (_, now)) in before.iter().zip(after) {
        assert_eq!(
            was.len(),
            now.len(),
            "{}: {} bytes before, {} after",
            path.display(),
            was.len(),
            now.len()
        );
        if let Some(at) = was
            .iter()
            .zip(now)
            .position(|(before, after)| before != after)
        {
            panic!(
                "{}: byte {at} was {:#04x} and is {:#04x}",
                path.display(),
                was[at],
                now[at]
            );
        }
    }
}

// ------------------------------------------------------------------- LG6

/// LG6. Binary meets a ledger with a newer schema: refused; nothing written.
///
/// "Nothing written" is proved on bytes, not on behaviour. The ledger is taken out of
/// WAL mode first, so it is one file with no write-ahead log whose bytes an open
/// could legitimately change, and the writer's lock file is removed: a lock taken
/// before the schema check would bring it back. Then every file and every byte is
/// compared before and after the refusals.
#[test]
fn lg6_newer_schema_is_refused_and_nothing_is_written() {
    let (dir, mut ledger) = ledger();
    ledger.append(vec![event("before.upgrade")]).unwrap();
    drop(ledger);
    let db = dir.path().join("ledger.db");

    // A newer binary upgraded this ledger: its schema is one version ahead.
    let newer = rusqlite::Connection::open(&db).unwrap();
    newer
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    // Out of WAL mode, so that no `-wal` or `-shm` file is left to be checkpointed.
    let was: String = newer
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    newer.pragma_update(None, "journal_mode", "DELETE").unwrap();
    let now: String = newer
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(
        (was.as_str(), now.as_str()),
        ("wal", "delete"),
        "the ledger leaves WAL mode"
    );
    let version: u32 = newer
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    drop(newer);
    assert_eq!(version, SCHEMA_VERSION + 1);
    // No writer holds the ledger, and the lock file of the last one is gone.
    fs::remove_file(dir.path().join("ledger.db.writer.lock")).unwrap();
    let before = files(&dir);
    assert_eq!(names(&before), ["ledger.db"], "one file: the ledger itself");

    for opening in ["open", "open_readonly", "init"] {
        let error = match opening {
            "open" => open(&db).map(|_| ()),
            "open_readonly" => Ledger::open_readonly(&db).map(|_| ()),
            _ => {
                let _no_spawn = no_spawn();
                Ledger::init(&db).map(|_| ())
            }
        }
        .unwrap_err();
        assert!(
            matches!(
                &error,
                LedgerError::SchemaTooNew { db, binary }
                    if *db == SCHEMA_VERSION + 1 && *binary == SCHEMA_VERSION
            ),
            "{opening}: {error}"
        );
        assert_eq!(error.code(), "SCHEMA_TOO_NEW");
        assert!(!error.is_retryable());
    }

    // Nothing written: not a byte of the ledger, and no file added or removed. In
    // particular no lock file, which an open that took the lock before it checked the
    // schema would have left behind.
    assert_nothing_written(&before, &files(&dir));

    // The refusal is about the schema only: on a version it knows, the same binary opens it.
    let compatible = rusqlite::Connection::open(&db).unwrap();
    compatible
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .unwrap();
    drop(compatible);
    let ledger = open(&db).unwrap();
    assert_eq!(
        kinds(&ledger),
        ["ledger.migrated", "ledger.migrated", "before.upgrade"]
    );
}

// ------------------------------------------------------------------- LG7

/// LG7. Merge intent's recheck finds main moved: intent held; never sent on restart
/// without a fresh recheck.
#[test]
fn lg7_merge_recheck_finds_main_moved_holds_the_intent() {
    let (dir, mut ledger) = ledger();
    let db = dir.path().join("ledger.db");
    let destination = FakeDestination::with_main_head(&commit(2));
    let merge = ledger
        .plan_intent(intent(
            IntentKind::Merge,
            "merge:luandro/guia-la:pr-9",
            Some(&commit(2)),
        ))
        .unwrap();
    let recheck = |intent: &EffectIntent| destination.recheck("M1", intent);

    // Main moved between the decision and the call: the recheck finds it.
    destination.move_main(&commit(3));
    let SendReport::Held(held) = ledger.send(merge.effect_id, &destination, recheck).unwrap()
    else {
        panic!("the intent is held, not sent");
    };
    assert_eq!(held.state, IntentState::Held);
    assert_eq!(destination.send_calls(), 0);
    assert!(destination.applied().is_empty());
    let held_event = one(
        ledger.events(EventFilter::kind("intent.held")).unwrap(),
        "intent.held event",
    );
    assert_eq!(held_event.actor, Actor::rule("M1"));
    assert!(
        held_event.payload["reason"]
            .as_str()
            .unwrap()
            .contains("main moved")
    );

    // Restart. A held intent is never resent: it waits for a fresh recheck.
    drop(ledger);
    let mut ledger = open(&db).unwrap();
    let recovery = ledger.recover(&destination).unwrap();
    assert_eq!(recovery, RecoveryReport::default());
    assert_eq!(
        ledger.intent(merge.effect_id).unwrap().state,
        IntentState::Held
    );
    assert_eq!(destination.send_calls(), 0);

    // It cannot be sent by skipping the recheck ...
    let before = ledger.last_sequence().unwrap();
    let error = ledger.mark_sent(merge.effect_id).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::InvalidTransition {
                from: IntentState::Held,
                to: IntentState::Sent,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(
        ledger.last_sequence().unwrap(),
        before,
        "a refused write stores nothing"
    );
    // ... and while main has moved, every fresh recheck holds it again.
    let SendReport::Held(_) = ledger.send(merge.effect_id, &destination, recheck).unwrap() else {
        panic!("still held while main has moved");
    };
    assert_eq!(destination.send_calls(), 0);

    // Once main is back where the intent expects it, the fresh recheck passes and the
    // merge is sent exactly once.
    destination.move_main(&commit(2));
    let SendReport::Done(done) = ledger.send(merge.effect_id, &destination, recheck).unwrap()
    else {
        panic!("sent once the recheck passes");
    };
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(destination.send_calls(), 1);
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));
}

// ------------------------------------------------------------------- LG8

const LG8_OPERATION: &str = "push:luandro/guia-la:fix-8";

/// LG8. Push outcome unknown; reconciliation finds the fork ref unchanged: intent
/// reconciled; the owner is asked; on approval resent through a fresh recheck, same
/// intent and key (part 11, "Retries of an effect").
#[test]
fn lg8_push_not_found_is_reconciled_and_resent_once_the_owner_approves() {
    let (_dir, mut ledger) = ledger();
    // The call is lost before it reaches GitHub: the fork ref is unchanged, and the
    // caller has no answer.
    let github = FakeDestination::new().script([SendBehaviour::NeverArrive]);
    let push = ledger
        .plan_intent(intent(IntentKind::CandidatePush, LG8_OPERATION, None))
        .unwrap();
    assert!(matches!(
        ledger.send(push.effect_id, &github, passed),
        Err(LedgerError::OutcomeUnknown { .. })
    ));
    assert_eq!(
        ledger.intent(push.effect_id).unwrap().state,
        IntentState::Unknown
    );

    // Reconciliation finds the fork ref unchanged: reconciled, which is neither
    // failed nor done.
    let reconciled = ledger.reconcile(push.effect_id, &github).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);
    assert!(
        reconciled.state.is_unresolved() && !reconciled.state.is_settled(),
        "{reconciled:?}"
    );
    assert_eq!(
        github.send_calls(),
        1,
        "reconciliation reads; it never sends"
    );

    // The owner is asked. That is a record: the question, the intent and the
    // operation, in the same commit as the move to `reconciled`.
    let asked = one(requests(&ledger), "question put to the owner");
    assert_eq!(asked.sequence, reconciled.updated_seq);
    assert_eq!(
        asked.ordinal, 1,
        "after the intent.reconciled event it belongs to"
    );
    assert_eq!(asked.actor, Actor::system("reconcile"));
    assert_eq!(
        (asked.issue.as_deref(), asked.task.as_deref()),
        (Some("42"), Some("task-7"))
    );
    assert_eq!(asked.payload["effect_id"], json!(push.effect_id));
    assert_eq!(asked.payload["operation_id"], LG8_OPERATION);
    assert_eq!(asked.payload["attempt"], 1);
    assert_eq!(asked.payload["kind"], "candidate_push");
    assert_eq!(asked.payload["asks"], "resend");
    assert_eq!(asked.payload["because"], "not_found");
    assert!(asked.payload.get("reason").is_none());
    let question = asked.payload["question"].as_str().unwrap();
    assert!(
        question.contains(LG8_OPERATION) && question.ends_with("Send it again?"),
        "{question}"
    );
    // The intent's own event carries no "owner asked" flag: the question is the record.
    let settled = one(
        ledger
            .events(EventFilter::kind("intent.reconciled"))
            .unwrap(),
        "intent.reconciled event",
    );
    assert_eq!(settled.payload["answer"], "not_found");
    assert!(settled.payload.get("owner_asked").is_none(), "{settled:?}");

    // Nothing moves without the owner: not a new attempt of the operation ...
    let retry = NewIntent {
        retry_of: Some(push.effect_id),
        ..intent(IntentKind::CandidatePush, LG8_OPERATION, None)
    };
    assert!(matches!(
        ledger.plan_intent(retry),
        Err(LedgerError::RetryBlocked {
            state: IntentState::Reconciled,
            ..
        })
    ));
    // ... and not a resend.
    let none = OwnerApproval {
        who: String::new(),
        reference: String::new(),
    };
    assert!(matches!(
        ledger.resend_reconciled(push.effect_id, &github, none, passed),
        Err(LedgerError::ApprovalRequired { .. })
    ));
    assert_eq!(github.send_calls(), 1);

    // The owner approves. The destination is read first; not found runs a fresh
    // recheck, and it is the recheck that authorizes the resend.
    let rechecks = std::cell::Cell::new(0u32);
    let fresh = |intent: &EffectIntent| {
        rechecks.set(rechecks.get() + 1);
        passed(intent)
    };
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, approval(), fresh)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(rechecks.get(), 1, "one fresh recheck, for the resend");
    assert_eq!(github.send_calls(), 1, "an approval alone sends nothing");

    // `sent` is committed, consuming the resend approval in the same transaction,
    // then the call: the same intent, with the same key.
    let sent = ledger.mark_sent(push.effect_id).unwrap();
    assert_eq!(sent.idempotency_key, push.idempotency_key);
    assert_eq!(sent.resend_approval, None);
    let done = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(done.effect_id, push.effect_id, "the same intent");
    assert_eq!(done.idempotency_key, push.idempotency_key);
    assert_eq!(done.idempotency_key, format!("{LG8_OPERATION}#1"));
    assert_eq!(done.times_sent, 2);
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.resend_approval, None);
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));

    // Sent once per approval: the push that never arrived is at the fork exactly once.
    assert_eq!(github.send_calls(), 2);
    assert_eq!(
        github.applied(),
        [(done.idempotency_key.clone(), "ref-1".to_owned())]
    );

    // The question is closed, and the log shows the approval on the resend.
    assert!(ledger.open_owner_requests().unwrap().is_empty());
    let sent: Vec<Event> = ledger.events(EventFilter::kind("intent.sent")).unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].payload.get("resend"), None);
    assert_eq!(sent[1].payload["resend"], true);
    assert_eq!(sent[1].payload["owner_approval"]["who"], OWNER);
    assert_eq!(
        sent[1].payload["owner_approval"]["reference"],
        "telegram:1287"
    );
    // The approval was consumed by `mark_sent`: later events do not carry it.
    let done_event = one(
        ledger.events(EventFilter::kind("intent.done")).unwrap(),
        "intent.done event",
    );
    assert!(done_event.payload.get("owner_approval").is_none());
    assert!(done_event.payload.get("resend").is_none());
    assert_eq!(
        kinds(&ledger),
        [
            "ledger.migrated",
            "ledger.migrated",
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
            "intent.reconciled",
            "human_decision.requested",
            "intent.authorized",
            "intent.sent",
            "intent.done",
        ]
    );
}

// ------------------------------------------------------------------ LG13

/// LG13. A lost reply is `unknown`: never `failed`, never done, and never safe to
/// retry. Only reading the destination settles it.
#[test]
fn lg13_lost_reply_is_unknown_never_failed_and_blocks_a_retry() {
    const OPERATION: &str = "push:luandro/guia-la:lost-reply";
    let (_dir, mut ledger) = ledger();
    // The destination applies the push, then the answer is lost.
    let destination = FakeDestination::new().script([SendBehaviour::LoseReply]);
    let push = ledger
        .plan_intent(intent(IntentKind::CandidatePush, OPERATION, None))
        .unwrap();

    let error = ledger
        .send(push.effect_id, &destination, passed)
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::OutcomeUnknown { effect_id, .. } if *effect_id == push.effect_id
        ),
        "{error}"
    );
    assert_eq!(error.code(), "EFFECT_OUTCOME_UNKNOWN");
    assert!(!error.is_retryable());

    let unknown = ledger.intent(push.effect_id).unwrap();
    assert_eq!(unknown.state, IntentState::Unknown);
    assert!(
        !unknown.state.is_settled(),
        "unknown is not failed, and not done"
    );
    assert_eq!(unknown.destination_ref, None, "the answer never arrived");
    // The effect did happen. The ledger does not know, and does not guess.
    assert_eq!(destination.applied().len(), 1);

    // Unknown is not failed: only reconciliation with the destination settles it.
    for guess in [
        Sent::DefiniteFailure("assumed lost".to_owned()),
        Sent::Applied {
            destination_ref: None,
        },
    ] {
        let error = ledger.record_outcome(push.effect_id, guess).unwrap_err();
        assert!(
            matches!(
                &error,
                LedgerError::UnexpectedState {
                    expected: IntentState::Sent,
                    found: IntentState::Unknown,
                    ..
                }
            ),
            "{error}"
        );
    }
    // Unknown is not safe to retry: a second attempt of the operation is refused.
    let retry = NewIntent {
        retry_of: Some(push.effect_id),
        ..intent(IntentKind::CandidatePush, OPERATION, None)
    };
    let error = ledger.plan_intent(retry).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Unknown,
                blocked_by,
                ..
            } if *blocked_by == push.effect_id
        ),
        "{error}"
    );
    assert_eq!(error.code(), "RETRY_BLOCKED");
    assert_eq!(ledger.intents().unwrap().len(), 1);
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
        ]
    );
    // Nobody is asked yet: the destination has not been read.
    assert!(requests(&ledger).is_empty());
}

/// The owner approved a resend, the destination read did not find the effect, and the
/// fresh recheck failed: the intent stays `reconciled` (not `held`), the approval is
/// voided, and the owner is asked again. Only a passing recheck after a fresh approval
/// authorizes the send.
#[test]
fn a_resend_whose_fresh_recheck_fails_stays_reconciled_voids_approval_and_asks_again() {
    let (_dir, mut ledger) = ledger();
    let (push, github) = lost_push(&mut ledger, "push:luandro/guia-la:recheck-fails");
    not_found(&mut ledger, &push, &github);
    let main_moved = |_: &EffectIntent| Recheck::Failed {
        rule: "M1".to_owned(),
        reason: "main moved".to_owned(),
    };
    let still_reconciled = ledger
        .resend_reconciled(push.effect_id, &github, approval(), main_moved)
        .unwrap();
    assert_eq!(still_reconciled.state, IntentState::Reconciled);
    assert_eq!(still_reconciled.resend_approval, None);
    assert!(still_reconciled.needs_owner_to_resend());
    assert_eq!(github.send_calls(), 1);
    let held_events = ledger.events(EventFilter::kind("intent.held")).unwrap();
    assert!(held_events.is_empty());

    let reconciled_events = ledger
        .events(EventFilter::kind("intent.reconciled"))
        .unwrap();
    assert_eq!(reconciled_events.len(), 2);
    let failed_recheck = &reconciled_events[1];
    assert_eq!(failed_recheck.actor, Actor::rule("M1"));
    assert_eq!(failed_recheck.payload["recheck"], "failed");
    assert_eq!(failed_recheck.payload["reason"], "main moved");
    assert_eq!(failed_recheck.payload["approval_voided"], true);
    assert!(failed_recheck.payload.get("owner_approval").is_none());

    // The owner is asked again in the same commit; the previous question is closed.
    assert_eq!(requests(&ledger).len(), 2);
    let asked_again = one(
        ledger.open_owner_requests().unwrap(),
        "new question put to the owner",
    );
    assert_eq!(about(&asked_again), push.effect_id);
    assert_eq!(asked_again.sequence, still_reconciled.updated_seq);
    assert_eq!(asked_again.payload["asks"], "resend");
    assert_eq!(asked_again.payload["because"], "recheck_failed");
    assert_eq!(asked_again.payload["reason"], "main moved");

    // Cannot send directly from `reconciled` without a new approval.
    assert!(matches!(
        ledger.send(push.effect_id, &github, passed),
        Err(LedgerError::UnexpectedState {
            expected: IntentState::Held,
            found: IntentState::Reconciled,
            ..
        })
    ));
    assert!(matches!(
        ledger.mark_sent(push.effect_id),
        Err(LedgerError::InvalidTransition {
            from: IntentState::Reconciled,
            to: IntentState::Sent,
            ..
        })
    ));
    assert_eq!(github.send_calls(), 1);

    // Once the owner approves again and the fresh recheck passes, it is authorized
    // and resent once as the same intent with the same key.
    let second = OwnerApproval {
        who: OWNER.to_owned(),
        reference: "telegram:1299".to_owned(),
    };
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, second.clone(), passed)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(authorized.resend_approval, Some(second));
    assert!(ledger.open_owner_requests().unwrap().is_empty());

    let sent = ledger.mark_sent(push.effect_id).unwrap();
    assert_eq!(sent.resend_approval, None);
    let done = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.resend_approval, None);
    assert_eq!(done.times_sent, 2);
    assert_eq!(done.idempotency_key, push.idempotency_key);
    assert_eq!(github.send_calls(), 2);
}

/// Marking a resend `sent` consumes the resend approval in that transaction: if the
/// second send also loses its reply, none of the later events carry the old approval,
/// and another resend needs a fresh approval.
#[test]
fn mark_sent_consumes_resend_approval_so_later_events_do_not_carry_it() {
    let (_dir, mut ledger) = ledger();
    let (push, github) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:consumed-approval",
        FakeDestination::new().script([SendBehaviour::NeverArrive, SendBehaviour::NeverArrive]),
    );
    not_found(&mut ledger, &push, &github);

    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, approval(), passed)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(authorized.resend_approval, Some(approval()));

    // `mark_sent` records the approval on `intent.sent` and clears it on the intent.
    let sent = ledger.mark_sent(push.effect_id).unwrap();
    assert_eq!(sent.state, IntentState::Sent);
    assert_eq!(sent.resend_approval, None);

    // The resend loses its reply too, then is reconciled again.
    let unknown = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(unknown.state, IntentState::Unknown);
    assert_eq!(unknown.resend_approval, None);
    let reconciled = ledger.reconcile(push.effect_id, &github).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);
    assert_eq!(reconciled.resend_approval, None);
    assert!(reconciled.needs_owner_to_resend());

    // Only the resend's `intent.sent` carried the approval; later events do not.
    let sent_events = ledger.events(EventFilter::kind("intent.sent")).unwrap();
    assert_eq!(sent_events.len(), 2);
    assert_eq!(sent_events[1].payload["owner_approval"], json!(approval()));
    let unknown_events = ledger.events(EventFilter::kind("intent.unknown")).unwrap();
    assert_eq!(unknown_events.len(), 2);
    assert!(unknown_events[1].payload.get("owner_approval").is_none());
    assert!(unknown_events[1].payload.get("resend").is_none());
    let reconciled_events = ledger
        .events(EventFilter::kind("intent.reconciled"))
        .unwrap();
    assert_eq!(reconciled_events.len(), 2);
    assert!(reconciled_events[1].payload.get("owner_approval").is_none());
    assert!(reconciled_events[1].payload.get("resend").is_none());
}

/// On restart, an `authorized` resend goes back to `reconciled` with its approval
/// voided and the owner asked again; `held` is only for intents never sent.
#[test]
fn recover_moves_authorized_resend_back_to_reconciled_and_voids_approval() {
    let (_dir, mut ledger) = ledger();
    // 1. A never-sent intent authorized before restart.
    let never_sent = ledger
        .plan_intent(intent(
            IntentKind::Merge,
            "merge:luandro/guia-la:pr-1",
            None,
        ))
        .unwrap();
    let never_sent = ledger.authorize(never_sent.effect_id, passed).unwrap();
    assert_eq!(never_sent.state, IntentState::Authorized);

    // 2. A resend authorized before restart.
    let (resend, github) = lost_push(&mut ledger, "push:luandro/guia-la:authorized-resend");
    not_found(&mut ledger, &resend, &github);
    let resend = ledger
        .resend_reconciled(resend.effect_id, &github, approval(), passed)
        .unwrap();
    assert_eq!(resend.state, IntentState::Authorized);
    assert_eq!(resend.resend_approval, Some(approval()));
    assert!(ledger.open_owner_requests().unwrap().is_empty());

    // Restart recovery separates the two.
    let recovery = ledger.recover(&github).unwrap();
    let held = one(recovery.held_again, "never-sent intent held again");
    assert_eq!(held.effect_id, never_sent.effect_id);
    assert_eq!(held.state, IntentState::Held);

    let back = one(recovery.reconciled, "authorized resend reconciled again");
    assert_eq!(back.effect_id, resend.effect_id);
    assert_eq!(back.state, IntentState::Reconciled);
    assert_eq!(back.resend_approval, None);
    assert!(back.needs_owner_to_resend());
    assert_eq!(github.send_calls(), 1);

    // The owner is asked again, and the recovery event does not carry the old approval.
    let asked = one(
        ledger.open_owner_requests().unwrap(),
        "question after restart voided approval",
    );
    assert_eq!(about(&asked), resend.effect_id);
    assert_eq!(asked.sequence, back.updated_seq);
    assert_eq!(asked.payload["asks"], "resend");
    assert_eq!(asked.payload["because"], "restart");

    let reconciled_events = ledger
        .events(EventFilter::kind("intent.reconciled"))
        .unwrap();
    assert_eq!(reconciled_events.len(), 2);
    assert_eq!(reconciled_events[1].payload["approval_voided"], true);
    assert!(reconciled_events[1].payload.get("owner_approval").is_none());
}

/// GitHub takes no idempotency key, and the ledger never resends on its own. So the
/// ledger sends once per approval, and no more. It also cannot send less: when the
/// destination answers "not found" about an effect that did land, an approved resend
/// applies the effect a second time. That is the owner's call to make, which is why
/// the ledger asks.
#[test]
fn a_resend_after_a_not_found_that_actually_landed_applies_the_effect_twice() {
    let (_dir, mut ledger) = ledger();
    // The destination applies the push, loses the answer, and cannot find the push
    // when it is asked.
    let (push, github) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:landed-but-not-found",
        FakeDestination::new()
            .script([SendBehaviour::LoseReply])
            .blind(),
    );
    assert_eq!(github.applied().len(), 1, "the push did land");
    let reconciled = ledger.reconcile(push.effect_id, &github).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);
    assert_eq!(
        github.send_calls(),
        1,
        "the ledger did not resend on its own"
    );

    // One approval: one more send.
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, approval(), passed)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    let sent = ledger.mark_sent(push.effect_id).unwrap();
    let done = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.times_sent, 2);
    assert_eq!(github.send_calls(), 2, "the ledger sends once per approval");
    // The destination does not deduplicate, so the push is applied twice.
    assert_eq!(
        github.applied(),
        [
            (push.idempotency_key.clone(), "ref-1".to_owned()),
            (push.idempotency_key.clone(), "ref-2".to_owned())
        ],
        "a resend after a not found that had landed double-applies"
    );
    assert_eq!(done.destination_ref.as_deref(), Some("ref-2"));
}

/// The fake stands where GitHub is, so by default it does not deduplicate. A
/// destination that does take an idempotency key applies a resend once.
#[test]
fn a_destination_that_takes_an_idempotency_key_applies_a_resend_once() {
    let (_dir, mut ledger) = ledger();
    let (push, github) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:idempotent",
        FakeDestination::new()
            .script([SendBehaviour::LoseReply])
            .blind()
            .dedupe(),
    );
    let reconciled = ledger.reconcile(push.effect_id, &github).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, approval(), passed)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    let sent = ledger.mark_sent(push.effect_id).unwrap();
    let done = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(
        github.send_calls(),
        2,
        "the ledger still sends once per approval"
    );
    assert_eq!(
        github.applied(),
        [(push.idempotency_key.clone(), "ref-1".to_owned())]
    );
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));
}

/// Only the owner's approval resends a reconciled intent. The owner is whoever the
/// ledger was opened with; with no owner configured, nobody's approval is accepted.
/// A refused approval writes nothing.
#[test]
fn only_the_owner_can_approve_a_resend() {
    // Opened without an owner: an approval is refused, whoever it names.
    let (dir, mut ledger) = ledger_without_owner();
    let (push, github) = lost_push(&mut ledger, "push:luandro/guia-la:no-owner");
    not_found(&mut ledger, &push, &github);
    let before = ledger.last_sequence().unwrap();
    let error = ledger
        .resend_reconciled(push.effect_id, &github, approval(), passed)
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::OwnerNotConfigured { effect_id } if *effect_id == push.effect_id
        ),
        "{error}"
    );
    assert_eq!(error.code(), "OWNER_NOT_CONFIGURED");
    assert_eq!(
        ledger.last_sequence().unwrap(),
        before,
        "a refused approval writes nothing"
    );
    drop(ledger);

    // Opened with its owner: `OWNER`. Anybody else is refused.
    let mut ledger = open_as_owner(&dir.path().join("ledger.db")).unwrap();
    let settled = ledger.intent(push.effect_id).unwrap();
    assert_eq!(settled.state, IntentState::Reconciled);
    let mut refused = |who: &str, reference: &str| {
        let before = ledger.last_sequence().unwrap();
        let error = ledger
            .resend_reconciled(
                push.effect_id,
                &github,
                OwnerApproval {
                    who: who.to_owned(),
                    reference: reference.to_owned(),
                },
                passed,
            )
            .unwrap_err();
        assert_eq!(
            ledger.intent(push.effect_id).unwrap(),
            settled,
            "a refused approval leaves the intent as it was"
        );
        assert_eq!(ledger.last_sequence().unwrap(), before);
        error
    };

    // Somebody else, and the owner's id spelled another way: it matches exactly.
    for approver in ["somebody-else", "Owner", "owner "] {
        let error = refused(approver, "telegram:1287");
        assert!(
            matches!(
                &error,
                LedgerError::ApproverNotOwner { effect_id, approver: found }
                    if *effect_id == push.effect_id && found == approver
            ),
            "{error}"
        );
        assert_eq!(error.code(), "APPROVER_NOT_OWNER", "{error}");
        assert!(!error.is_retryable());
    }
    // A token-like approver is left out of the message, which is a safe detail.
    let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T";
    let error = refused(token, "telegram:1287");
    assert_eq!(error.code(), "APPROVER_NOT_OWNER");
    assert!(!format!("{error} {error:?}").contains(token), "{error}");
    assert!(error.to_string().contains("omitted"), "{error}");

    // The owner, but an approval that names nobody or not where it came from, is no
    // approval.
    for (who, reference) in [(OWNER, ""), ("", "telegram:1287")] {
        let error = refused(who, reference);
        assert!(
            matches!(&error, LedgerError::ApprovalRequired { effect_id } if *effect_id == push.effect_id),
            "{error}"
        );
        assert_eq!(error.code(), "APPROVAL_REQUIRED");
    }
    // Nothing was sent, and the question still stands.
    assert_eq!(github.send_calls(), 1);
    assert_eq!(ledger.open_owner_requests().unwrap().len(), 1);

    // The owner's own approval is accepted, and closes the question.
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, approval(), passed)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(authorized.resend_approval, Some(approval()));
    assert!(ledger.open_owner_requests().unwrap().is_empty());
}

// ------------------------------------------------------------------- LG9

/// A comment on issue 42 for task T7 (LG9, LG10).
const COMMENT_OPERATION: &str = "comment:luandro/guia-la:issue-42:attempt-7-report";

/// The comment on issue 42 for task T7.
fn new_comment() -> NewIntent {
    NewIntent {
        task: Some("T7".to_owned()),
        ..intent(IntentKind::Comment, COMMENT_OPERATION, None)
    }
}

/// LG9. The comment on issue 42 for task T7 fails with a definite error (GitHub
/// answers 422): intent failed; a retry is a new intent linked to it, keyed by that
/// operation and attempt 2.
#[test]
fn lg9_comment_refused_with_422_fails_and_a_retry_is_a_new_linked_intent() {
    let (_dir, mut ledger) = ledger();
    // GitHub answers 422: a definite failure. The comment was not applied.
    let github = FakeDestination::new().script([SendBehaviour::Reject(
        "422 Unprocessable Entity: issue is locked".to_owned(),
    )]);
    let first = ledger.plan_intent(new_comment()).unwrap();
    assert_eq!(first.kind, IntentKind::Comment);
    assert_eq!(
        (first.issue.as_deref(), first.task.as_deref()),
        (Some("42"), Some("T7"))
    );
    assert_eq!((first.attempt, first.retry_of), (1, None));
    assert_eq!(first.idempotency_key, format!("{COMMENT_OPERATION}#1"));

    let SendReport::Failed(failed) = ledger.send(first.effect_id, &github, passed).unwrap() else {
        panic!("the destination answered 422");
    };
    assert_eq!(failed.state, IntentState::Failed);
    assert!(
        failed.state.is_settled(),
        "a definite failure ends the intent"
    );
    assert!(github.applied().is_empty(), "the comment was not applied");
    let refused = one(
        ledger.events(EventFilter::kind("intent.failed")).unwrap(),
        "intent.failed event",
    );
    assert_eq!(refused.payload["answer"], "refused");
    assert_eq!(
        refused.payload["reason"],
        "422 Unprocessable Entity: issue is locked"
    );
    // Nothing to ask: the destination said what happened.
    assert!(requests(&ledger).is_empty());

    // The retry is a new intent, linked to the failed one by `retry_of` and keyed by
    // the same operation and attempt 2. Both are written with the intent itself.
    let retry = ledger
        .plan_intent(NewIntent {
            retry_of: Some(first.effect_id),
            ..new_comment()
        })
        .unwrap();
    assert_ne!(retry.effect_id, first.effect_id, "a new intent");
    assert_eq!(
        retry.retry_of,
        Some(first.effect_id),
        "linked to the failed one"
    );
    assert_eq!(retry.operation_id, COMMENT_OPERATION, "that operation");
    assert_eq!(retry.attempt, 2);
    assert_eq!(
        retry.idempotency_key,
        format!("{COMMENT_OPERATION}#2"),
        "keyed by the operation and attempt 2"
    );
    assert_ne!(retry.idempotency_key, first.idempotency_key);
    assert_eq!(retry.state, IntentState::Held);
    let created = ledger
        .events(EventFilter::kind("intent.created"))
        .unwrap()
        .into_iter()
        .find(|event| event.payload["effect_id"] == json!(retry.effect_id))
        .expect("the retry's own event");
    assert_eq!(
        created.sequence, retry.created_seq,
        "written with the intent"
    );
    assert_eq!(created.payload["retry_of"], json!(first.effect_id));
    assert_eq!(created.payload["idempotency_key"], retry.idempotency_key);
    assert_eq!(created.payload["attempt"], 2);
    // The failed intent is ended: it is still `failed`, and it does not move again.
    assert_eq!(
        ledger.intent(first.effect_id).unwrap().state,
        IntentState::Failed
    );
    assert_eq!(
        ledger.attempts(COMMENT_OPERATION).unwrap().len(),
        2,
        "attempt 1 and attempt 2"
    );

    // The second attempt goes through under its own key.
    let SendReport::Done(done) = ledger.send(retry.effect_id, &github, passed).unwrap() else {
        panic!("the second attempt is applied");
    };
    assert_eq!(done.idempotency_key, format!("{COMMENT_OPERATION}#2"));
    assert_eq!((done.attempt, done.retry_of), (2, Some(first.effect_id)));
    assert_eq!(
        github.applied(),
        [(format!("{COMMENT_OPERATION}#2"), "ref-1".to_owned())]
    );
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.failed",
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.done",
        ]
    );
}

/// A new attempt comes only after a definite failure, and it is the latest attempt
/// that failed. Every other case is refused and writes nothing.
#[test]
fn a_new_attempt_comes_only_after_a_definite_failure() {
    const OPERATION: &str = "push:luandro/guia-la:retry";
    let (dir, mut ledger) = ledger();
    let push = |operation_id: &'static str, retry_of| NewIntent {
        retry_of,
        ..intent(IntentKind::CandidatePush, operation_id, None)
    };

    // First attempt: the destination definitely refused it.
    let github =
        FakeDestination::new().script([SendBehaviour::Reject("422 branch protection".to_owned())]);
    let first = ledger.plan_intent(push(OPERATION, None)).unwrap();
    let SendReport::Failed(failed) = ledger.send(first.effect_id, &github, passed).unwrap() else {
        panic!("the destination refused the push");
    };
    assert_eq!(failed.state, IntentState::Failed);

    // The retry decision and the new intent are one transaction, for a caller that
    // decides and plans together.
    let (decision, second) = ledger
        .transact(|tx| {
            let decision = tx.append(event("maestro.retry"))?;
            let second = tx.plan_intent(push(OPERATION, Some(first.effect_id)))?;
            Ok::<_, LedgerError>((decision, second))
        })
        .unwrap();
    let AppendOutcome::Stored(decision) = decision else {
        panic!("the decision is stored");
    };
    assert_eq!(second.created_seq, decision.sequence, "same transaction");
    assert_eq!(second.idempotency_key, format!("{OPERATION}#2"));

    // `(operation_id, attempt)` is unique in the database itself, and the library
    // names that violation.
    drop(ledger);
    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    let error = raw
        .execute(
            "INSERT INTO effect_intents (effect_id, operation_id, attempt, actor_kind, actor_id, kind,
                 idempotency_key, bindings, preconditions, state, created_seq, updated_seq)
             VALUES (?1, ?2, 2, 'rule', 'M1', 'candidate_push', 'other-key',
                     '{}', '{}', 'held', 1, 1)",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), OPERATION],
        )
        .unwrap_err();
    let error = LedgerError::from(error);
    assert!(
        matches!(
            &error,
            LedgerError::IdempotencyConflict { constraint } if *constraint == "operation_id, attempt"
        ),
        "{error}"
    );
    assert_eq!(error.code(), "IDEMPOTENCY_CONFLICT");
    drop(raw);
    let mut ledger = open(&dir.path().join("ledger.db")).unwrap();
    assert_eq!(ledger.attempts(OPERATION).unwrap().len(), 2);

    // The second attempt goes through under its own key.
    let SendReport::Done(done) = ledger.send(second.effect_id, &github, passed).unwrap() else {
        panic!("the second attempt is applied");
    };
    assert_eq!(done.idempotency_key, format!("{OPERATION}#2"));
    assert_eq!(
        github.applied(),
        [(format!("{OPERATION}#2"), "ref-1".to_owned())]
    );

    // A settled operation is not retried.
    let error = ledger
        .plan_intent(push(OPERATION, Some(second.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Done,
                ..
            }
        ),
        "{error}"
    );

    // An older attempt is not retried while a newer one exists.
    let error = ledger
        .plan_intent(push(OPERATION, Some(first.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                blocked_by,
                state: IntentState::Done,
                ..
            } if *blocked_by == second.effect_id
        ),
        "{error}"
    );

    // An attempt still in flight is not "definitely failed".
    const INFLIGHT: &str = "push:luandro/guia-la:in-flight";
    let inflight = ledger.plan_intent(push(INFLIGHT, None)).unwrap();
    let error = ledger
        .plan_intent(push(INFLIGHT, Some(inflight.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Held,
                ..
            }
        ),
        "{error}"
    );

    // An unknown attempt blocks the retry, and so does a fresh plan of the operation.
    const UNKNOWN: &str = "push:luandro/guia-la:still-unknown";
    let (unknown, losing) = lost_push_with(
        &mut ledger,
        UNKNOWN,
        FakeDestination::new().script([SendBehaviour::LoseReply]),
    );
    assert_eq!(
        ledger.intent(unknown.effect_id).unwrap().state,
        IntentState::Unknown
    );
    let error = ledger
        .plan_intent(push(UNKNOWN, Some(unknown.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Unknown,
                ..
            }
        ),
        "{error}"
    );
    let error = ledger.plan_intent(push(UNKNOWN, None)).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::OperationAlreadyPlanned {
                state: IntentState::Unknown,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(ledger.attempts(UNKNOWN).unwrap().len(), 1);

    // So does a reconciled one (LG11).
    let reconciled = ledger
        .reconcile(unknown.effect_id, &losing.blind())
        .unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);
    let error = ledger
        .plan_intent(push(UNKNOWN, Some(unknown.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Reconciled,
                ..
            }
        ),
        "{error}"
    );

    // `retry_of` must name an attempt of the same operation.
    let error = ledger
        .plan_intent(push(
            "push:luandro/guia-la:another-operation",
            Some(first.effect_id),
        ))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::IntentNotFound { effect_id } if *effect_id == first.effect_id
        ),
        "{error}"
    );

    // None of the refusals wrote an intent.
    assert_eq!(ledger.intents().unwrap().len(), 4);
}

// ------------------------------------------------------------------ LG10

/// LG10. Comment outcome unknown; reconciliation finds the comment on the issue:
/// intent done; nothing resent.
#[test]
fn lg10_comment_found_on_the_issue_is_done_and_nothing_is_resent() {
    let (_dir, mut ledger) = ledger();
    // GitHub stores the comment, and the answer is lost on the way back.
    let github = FakeDestination::new().script([SendBehaviour::LoseReply]);
    let comment = ledger.plan_intent(new_comment()).unwrap();
    assert_eq!(
        (
            comment.kind,
            comment.issue.as_deref(),
            comment.task.as_deref()
        ),
        (IntentKind::Comment, Some("42"), Some("T7"))
    );
    assert!(matches!(
        ledger.send(comment.effect_id, &github, passed),
        Err(LedgerError::OutcomeUnknown { .. })
    ));
    assert_eq!(
        ledger.intent(comment.effect_id).unwrap().state,
        IntentState::Unknown
    );
    assert_eq!(github.applied().len(), 1, "the comment is on the issue");

    // Reconciliation finds the comment on the issue.
    let done = ledger.reconcile(comment.effect_id, &github).unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(
        done.destination_ref.as_deref(),
        Some("ref-1"),
        "the destination's own id for the comment"
    );
    assert_eq!(done.times_sent, 1);
    // Nothing resent: not by the reconciliation ...
    assert_eq!(github.send_calls(), 1);
    assert_eq!(github.applied().len(), 1, "one comment on the issue");
    // ... and there is nothing to ask the owner.
    assert!(requests(&ledger).is_empty());
    assert!(ledger.open_owner_requests().unwrap().is_empty());
    // No new attempt either: the operation is done.
    assert!(matches!(
        ledger.plan_intent(NewIntent {
            retry_of: Some(comment.effect_id),
            ..new_comment()
        }),
        Err(LedgerError::RetryBlocked {
            state: IntentState::Done,
            ..
        })
    ));
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
            "intent.done",
        ]
    );

    // After a restart the same: recovery sends nothing.
    let recovery = ledger.recover(&github).unwrap();
    assert_eq!(recovery, RecoveryReport::default());
    assert_eq!(github.send_calls(), 1, "nothing resent");
    assert_eq!(github.applied().len(), 1);
}

// ------------------------------------------------------------------ LG11

const LG11_OPERATION: &str = "push:luandro/guia-la:fix-11";

/// LG11. Attempt 1 of an operation is reconciled and waiting for the owner; a retry
/// of the same operation is requested: refused; no attempt 2 while attempt 1 is open.
#[test]
fn lg11_retry_is_refused_while_attempt_1_is_reconciled_and_waiting_for_the_owner() {
    let (dir, mut ledger) = ledger();
    // Attempt 1: the outcome is unknown, and the destination does not have it.
    let (first, github) = lost_push(&mut ledger, LG11_OPERATION);
    assert_eq!((first.attempt, first.retry_of), (1, None));
    let reconciled = not_found(&mut ledger, &first, &github);
    assert!(reconciled.needs_owner_to_resend());
    // Waiting for the owner: the question is on record, and it is still open.
    let asked = one(requests(&ledger), "question put to the owner");
    assert_eq!(about(&asked), first.effect_id);
    assert_eq!(
        ledger.open_owner_requests().unwrap(),
        std::slice::from_ref(&asked)
    );

    // A retry of the same operation is requested: refused, as a retry of attempt 1 ...
    let retry = NewIntent {
        retry_of: Some(first.effect_id),
        ..intent(IntentKind::CandidatePush, LG11_OPERATION, None)
    };
    let error = ledger.plan_intent(retry.clone()).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                operation_id,
                blocked_by,
                state,
            } if operation_id == LG11_OPERATION
                && *blocked_by == first.effect_id
                && *state == IntentState::Reconciled
        ),
        "{error}"
    );
    assert_eq!(error.code(), "RETRY_BLOCKED");
    assert!(!error.is_retryable());
    // ... and as a fresh plan of the operation.
    let error = ledger
        .plan_intent(intent(IntentKind::CandidatePush, LG11_OPERATION, None))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::OperationAlreadyPlanned {
                state: IntentState::Reconciled,
                ..
            }
        ),
        "{error}"
    );

    // No attempt 2: nothing was written, and nothing was sent.
    assert_eq!(ledger.attempts(LG11_OPERATION).unwrap().len(), 1);
    assert_eq!(ledger.intents().unwrap().len(), 1);
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
            "intent.reconciled",
        ]
    );
    assert_eq!(github.send_calls(), 1);

    // The same after a restart: recovery leaves it waiting, and still sends nothing.
    drop(ledger);
    let mut ledger = open_as_owner(&dir.path().join("ledger.db")).unwrap();
    let recovery = ledger.recover(&github).unwrap();
    assert_eq!(recovery, RecoveryReport::default());
    assert_eq!(
        ledger.open_owner_requests().unwrap(),
        std::slice::from_ref(&asked)
    );
    assert!(matches!(
        ledger.plan_intent(retry),
        Err(LedgerError::RetryBlocked {
            state: IntentState::Reconciled,
            ..
        })
    ));
    assert_eq!(github.send_calls(), 1);
}

// ------------------------------------------- reconciliation and the owner

/// What reconciliation does with each answer a destination can give. LG8, LG10 and
/// the fixtures above are one case each; this is the table.
#[test]
fn reconciliation_leaves_the_intent_where_the_spec_says_for_each_answer() {
    let (_dir, mut ledger) = ledger();
    // Four pushes whose answers were lost. Each destination holds the push it applied.
    let mut lost = Vec::new();
    for n in 1..=4 {
        let destination = FakeDestination::new().script([SendBehaviour::LoseReply]);
        let push = ledger
            .plan_intent(intent(
                IntentKind::CandidatePush,
                &format!("push:luandro/guia-la:answer-{n}"),
                None,
            ))
            .unwrap();
        assert!(matches!(
            ledger.send(push.effect_id, &destination, passed),
            Err(LedgerError::OutcomeUnknown { .. })
        ));
        lost.push((push, destination));
    }
    let [(found, github), (missing, _), (vague, _), (unreadable, _)] = lost.as_slice() else {
        panic!("four lost pushes");
    };

    // Found: done, with the destination's own reference.
    let done = ledger.reconcile(found.effect_id, github).unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));
    assert_eq!(done.times_sent, 1);

    // Not found (the destination holds the effect but cannot see it): reconciled.
    let blind = FakeDestination::new().blind();
    let reconciled = ledger.reconcile(missing.effect_id, &blind).unwrap();
    assert_eq!(reconciled.state, IntentState::Reconciled);

    // The read cannot tell: reconciled as well. It is not reported as "not found".
    let incomplete = FakeDestination::new().inconclusive();
    let cannot_tell = ledger.reconcile(vague.effect_id, &incomplete).unwrap();
    assert_eq!(cannot_tell.state, IntentState::Reconciled);

    // Unreadable: still unknown. The destination was not read, so nothing was learned.
    let down = FakeDestination::new().unreadable();
    let still_unknown = ledger.reconcile(unreadable.effect_id, &down).unwrap();
    assert_eq!(still_unknown.state, IntentState::Unknown);

    // The record says which of them it was.
    let settled = ledger
        .events(EventFilter::kind("intent.reconciled"))
        .unwrap();
    let answers: Vec<(Uuid, &str, Option<&str>)> = settled
        .iter()
        .map(|event| {
            (
                about(event),
                event.payload["answer"].as_str().unwrap(),
                event.payload.get("reason").and_then(Value::as_str),
            )
        })
        .collect();
    assert_eq!(
        answers,
        [
            (missing.effect_id, "not_found", None),
            (
                vague.effect_id,
                "inconclusive",
                Some("the listing of what the destination holds was cut off after its first page"),
            ),
        ]
    );
    assert_eq!(
        ledger
            .events(EventFilter::kind("intent.unknown"))
            .unwrap()
            .len(),
        4,
        "one intent.unknown event per lost push, each written by its send"
    );

    // The owner is asked in every case that is not `done`.
    let asked = requests(&ledger);
    let asked: Vec<(Uuid, &str, &str)> = asked
        .iter()
        .map(|event| {
            (
                about(event),
                event.payload["because"].as_str().unwrap(),
                event.payload["asks"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        asked,
        [
            (missing.effect_id, "not_found", "resend"),
            (vague.effect_id, "inconclusive", "resend"),
            (unreadable.effect_id, "unreadable", "check"),
        ]
    );

    // Reconciliation asks; it never sends.
    assert_eq!(github.send_calls(), 1);
    // A settled intent, or one already reconciled, is not reconciled again.
    for (push, state) in [
        (found, IntentState::Done),
        (missing, IntentState::Reconciled),
    ] {
        let error = ledger.reconcile(push.effect_id, &down).unwrap_err();
        assert!(
            matches!(
                &error,
                LedgerError::UnexpectedState {
                    expected: IntentState::Unknown,
                    found,
                    ..
                } if *found == state
            ),
            "{error}"
        );
    }
    // Recovery leaves them where they are, reports the unreadable one, and still
    // sends nothing.
    let recovery = ledger.recover(&down).unwrap();
    assert_eq!(recovery.unreadable, std::slice::from_ref(&still_unknown));
    assert!(recovery.done.is_empty());
    assert!(recovery.reconciled.is_empty());
    assert!(recovery.not_reconciled.is_empty());
    assert!(recovery.held_again.is_empty() && recovery.marked_unknown.is_empty());
    assert_eq!(github.send_calls(), 1);
}

// ------------------------------------------------------------------ LG12

/// LG12. A destination that cannot be read leaves the intent `unknown`: nothing was
/// learned, so it is not "not found". The owner is asked once, however many times
/// recovery runs, until the destination can be read again.
#[test]
fn lg12_unreadable_destination_leaves_the_intent_unknown_and_asks_the_owner_once() {
    let (dir, mut ledger) = ledger();
    // The push landed, and the answer was lost.
    let (push, github) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:github-down",
        FakeDestination::new().script([SendBehaviour::LoseReply]),
    );
    assert_eq!(github.applied().len(), 1, "the push is at the destination");
    let lost = ledger.intent(push.effect_id).unwrap();
    assert_eq!(lost.state, IntentState::Unknown);

    // GitHub is down: it cannot be read. The intent does not move.
    let down = FakeDestination::new().unreadable();
    let unknown = ledger.reconcile(push.effect_id, &down).unwrap();
    assert_eq!(unknown, lost, "nothing about the intent changed");
    assert!(unknown.state.is_unresolved() && !unknown.state.is_settled());
    assert_eq!(unknown.destination_ref, None);

    // The owner is asked: a record of what happened and what is wanted of them ...
    let asked = one(requests(&ledger), "question put to the owner");
    assert_eq!(about(&asked), push.effect_id);
    assert_eq!(
        asked.payload["asks"], "check",
        "there is nothing to approve while the intent is unknown"
    );
    assert_eq!(asked.payload["because"], "unreadable");
    assert_eq!(asked.payload["reason"], "503 Service Unavailable");
    let question = asked.payload["question"].as_str().unwrap();
    assert!(
        question.contains("could not be read") && question.ends_with("Check the destination."),
        "{question}"
    );
    // ... and it is not a state. The only `intent.unknown` event is the send's.
    let unknown_events = ledger.events(EventFilter::kind("intent.unknown")).unwrap();
    assert_eq!(unknown_events.len(), 1);
    assert_eq!(unknown_events[0].actor, Actor::system("effects"));
    assert_eq!(
        intent_kinds(&ledger),
        [
            "intent.created",
            "intent.authorized",
            "intent.sent",
            "intent.unknown",
        ]
    );

    // Asked once. Recovery asks the destination again; while it still cannot be read,
    // the question stands and is not put a second time.
    let recovery = ledger.recover(&down).unwrap();
    assert_eq!(recovery.unreadable, std::slice::from_ref(&unknown));
    assert!(recovery.done.is_empty() && recovery.reconciled.is_empty());
    assert!(
        recovery.marked_unknown.is_empty()
            && recovery.held_again.is_empty()
            && recovery.not_reconciled.is_empty()
    );
    assert_eq!(requests(&ledger).len(), 1);
    assert_eq!(
        ledger.open_owner_requests().unwrap(),
        std::slice::from_ref(&asked)
    );

    // The same after a restart.
    drop(ledger);
    let mut ledger = open_as_owner(&dir.path().join("ledger.db")).unwrap();
    let recovery = ledger.recover(&down).unwrap();
    assert_eq!(recovery.unreadable.len(), 1);
    assert!(recovery.done.is_empty() && recovery.reconciled.is_empty());
    assert_eq!(requests(&ledger).len(), 1);
    assert_eq!(
        ledger.open_owner_requests().unwrap(),
        std::slice::from_ref(&asked)
    );

    // Unknown is not reconciled, and not failed: no new attempt ...
    let retry = NewIntent {
        retry_of: Some(push.effect_id),
        ..intent(
            IntentKind::CandidatePush,
            "push:luandro/guia-la:github-down",
            None,
        )
    };
    assert!(matches!(
        ledger.plan_intent(retry),
        Err(LedgerError::RetryBlocked {
            state: IntentState::Unknown,
            ..
        })
    ));
    // ... and nothing to approve: the destination has not said the push is missing.
    assert!(matches!(
        ledger.resend_reconciled(push.effect_id, &down, approval(), passed),
        Err(LedgerError::UnexpectedState {
            expected: IntentState::Reconciled,
            found: IntentState::Unknown,
            ..
        })
    ));
    assert_eq!(github.send_calls(), 1);

    // Once GitHub can be read again, its answer settles the push and the question is
    // closed.
    let recovery = ledger.recover(&github).unwrap();
    let done = one(recovery.done, "intent the destination has");
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));
    assert!(recovery.unreadable.is_empty() && recovery.reconciled.is_empty());
    assert!(ledger.open_owner_requests().unwrap().is_empty());
    assert_eq!(github.send_calls(), 1, "still nothing resent");
}

// ------------------------------------------------------------------ LG14

/// LG14. The owner declines an `unknown` or `reconciled` intent (for example after
/// checking by hand): it moves to final `cancelled`, clears any kept resend approval,
/// closes open questions, and stops recovery reads.
#[test]
fn lg14_owner_decline_cancels() {
    let (_dir, mut ledger) = ledger();
    let (push, github) = lost_push(&mut ledger, "push:luandro/guia-la:decline-reconciled");
    not_found(&mut ledger, &push, &github);
    assert_eq!(ledger.open_owner_requests().unwrap().len(), 1);

    // Only the configured owner can decline, with a non-empty reference.
    let before = ledger.last_sequence().unwrap();
    let error = ledger
        .decline(push.effect_id, "somebody-else", "telegram:1300", "skip")
        .unwrap_err();
    assert_eq!(error.code(), "APPROVER_NOT_OWNER");
    let error = ledger
        .decline(push.effect_id, OWNER, "", "skip")
        .unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    assert_eq!(ledger.last_sequence().unwrap(), before);

    // Owner declines the reconciled intent.
    let cancelled = ledger
        .decline(push.effect_id, OWNER, "telegram:1301", "checked by hand")
        .unwrap();
    assert_eq!(cancelled.state, IntentState::Cancelled);
    assert!(cancelled.state.is_settled());
    assert!(!cancelled.state.is_unresolved());
    assert_eq!(cancelled.resend_approval, None);
    assert!(ledger.open_owner_requests().unwrap().is_empty());

    let event = one(
        ledger
            .events(EventFilter::kind("intent.cancelled"))
            .unwrap(),
        "intent.cancelled event",
    );
    assert_eq!(event.sequence, cancelled.updated_seq);
    assert_eq!(event.actor, Actor::person(OWNER));
    assert_eq!(event.payload["from"], "reconciled");
    assert_eq!(event.payload["state"], "cancelled");
    assert_eq!(event.payload["via"], "owner_decline");
    assert_eq!(event.payload["reference"], "telegram:1301");
    assert_eq!(event.payload["reason"], "checked by hand");
    assert!(event.payload.get("owner_approval").is_none());

    // `cancelled` is final: nothing moves it and recovery reads stop.
    assert!(matches!(
        ledger.reconcile(push.effect_id, &github),
        Err(LedgerError::UnexpectedState {
            expected: IntentState::Unknown,
            found: IntentState::Cancelled,
            ..
        })
    ));
    assert!(matches!(
        ledger.resend_reconciled(push.effect_id, &github, approval(), passed),
        Err(LedgerError::UnexpectedState {
            expected: IntentState::Reconciled,
            found: IntentState::Cancelled,
            ..
        })
    ));
    assert!(matches!(
        ledger.mark_sent(push.effect_id),
        Err(LedgerError::InvalidTransition {
            from: IntentState::Cancelled,
            to: IntentState::Sent,
            ..
        })
    ));
    assert!(matches!(
        ledger.decline(push.effect_id, OWNER, "telegram:1302", "again"),
        Err(LedgerError::InvalidTransition {
            from: IntentState::Cancelled,
            to: IntentState::Cancelled,
            ..
        })
    ));
    assert_eq!(ledger.recover(&github).unwrap(), RecoveryReport::default());

    // Declining an `unknown` intent (e.g. while the destination is unreadable) also
    // moves it to `cancelled` and stops recovery reads.
    let (unknown_push, github2) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:decline-unknown",
        FakeDestination::new().script([SendBehaviour::LoseReply]),
    );
    let down = FakeDestination::new().unreadable();
    assert_eq!(
        ledger
            .reconcile(unknown_push.effect_id, &down)
            .unwrap()
            .state,
        IntentState::Unknown
    );
    assert_eq!(ledger.open_owner_requests().unwrap().len(), 1);
    let cancelled_unknown = ledger
        .decline(
            unknown_push.effect_id,
            OWNER,
            "telegram:1303",
            "already landed",
        )
        .unwrap();
    assert_eq!(cancelled_unknown.state, IntentState::Cancelled);
    assert!(ledger.open_owner_requests().unwrap().is_empty());
    assert_eq!(ledger.recover(&github2).unwrap(), RecoveryReport::default());
    assert_eq!(
        ledger.intent(unknown_push.effect_id).unwrap().state,
        IntentState::Cancelled
    );

    // Declining a reconciled intent that held a kept resend approval clears it.
    let (kept_push, kept_github) = lost_push(&mut ledger, "push:luandro/guia-la:decline-kept");
    not_found(&mut ledger, &kept_push, &kept_github);
    let kept = ledger
        .resend_reconciled(kept_push.effect_id, &down, approval(), passed)
        .unwrap();
    assert_eq!(kept.resend_approval, Some(approval()));
    let cancelled_kept = ledger
        .decline(kept_push.effect_id, OWNER, "telegram:1304", "cancelled")
        .unwrap();
    assert_eq!(cancelled_kept.state, IntentState::Cancelled);
    assert_eq!(cancelled_kept.resend_approval, None);

    // A ledger opened without an owner refuses declines.
    let (_dir2, mut no_owner) = ledger_without_owner();
    let (p2, g2) = lost_push(&mut no_owner, "push:luandro/guia-la:decline-no-owner");
    not_found(&mut no_owner, &p2, &g2);
    let error = no_owner
        .decline(p2.effect_id, OWNER, "telegram:1305", "no owner")
        .unwrap_err();
    assert_eq!(error.code(), "OWNER_NOT_CONFIGURED");

    // A later attempt after this sent-then-cancelled intent needs an explicit request
    // from the owner: a rule is refused, the owner is accepted.
    let retry = |actor: Actor| NewIntent {
        retry_of: Some(push.effect_id),
        actor,
        ..intent(IntentKind::CandidatePush, &push.operation_id, None)
    };
    let before = ledger.last_sequence().unwrap();
    let error = ledger.plan_intent(retry(Actor::rule("M1"))).unwrap_err();
    assert_eq!(error.code(), "APPROVER_NOT_OWNER");
    assert_eq!(ledger.last_sequence().unwrap(), before);
    let next = ledger.plan_intent(retry(Actor::person(OWNER))).unwrap();
    assert_eq!(next.attempt, push.attempt + 1);
    assert_eq!(next.retry_of, Some(push.effect_id));
}

// ------------------------------------------------------------------ LG15

/// LG15. `retry_of` must name the latest attempt of the operation, which must be
/// `failed` or `cancelled`, and a new attempt is refused if any attempt of the
/// operation is `done` or not final.
#[test]
fn lg15_retry_of_must_name_latest_attempt() {
    const OP: &str = "comment:luandro/guia-la:issue-15";
    let (dir, mut ledger) = ledger();
    let comment = |op: &str, retry_of| NewIntent {
        retry_of,
        ..intent(IntentKind::Comment, op, None)
    };
    let reject = FakeDestination::new().script([
        SendBehaviour::Reject("422 locked".to_owned()),
        SendBehaviour::Reject("422 locked".to_owned()),
    ]);

    // Attempt 1 fails, attempt 2 fails.
    let a1 = ledger.plan_intent(comment(OP, None)).unwrap();
    let SendReport::Failed(_) = ledger.send(a1.effect_id, &reject, passed).unwrap() else {
        panic!("attempt 1 refused");
    };
    let a2 = ledger.plan_intent(comment(OP, Some(a1.effect_id))).unwrap();
    assert_eq!(a2.attempt, 2);
    let SendReport::Failed(_) = ledger.send(a2.effect_id, &reject, passed).unwrap() else {
        panic!("attempt 2 refused");
    };

    // Retrying attempt 1 while attempt 2 is the latest is refused.
    let before = ledger.last_sequence().unwrap();
    let error = ledger
        .plan_intent(comment(OP, Some(a1.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                blocked_by,
                state: IntentState::Failed,
                ..
            } if *blocked_by == a2.effect_id
        ),
        "{error}"
    );
    assert_eq!(error.code(), "RETRY_BLOCKED");
    assert_eq!(ledger.last_sequence().unwrap(), before);

    // Retrying attempt 2 (the latest failed attempt) succeeds as attempt 3.
    let a3 = ledger.plan_intent(comment(OP, Some(a2.effect_id))).unwrap();
    assert_eq!(a3.attempt, 3);
    assert_eq!(a3.retry_of, Some(a2.effect_id));
    assert_eq!(a3.idempotency_key, format!("{OP}#3"));

    // Attempt 3 loses its reply, is reconciled, and is declined by the owner -> cancelled.
    let never = FakeDestination::new().script([SendBehaviour::NeverArrive]);
    assert!(matches!(
        ledger.send(a3.effect_id, &never, passed),
        Err(LedgerError::OutcomeUnknown { .. })
    ));
    assert_eq!(
        ledger.reconcile(a3.effect_id, &never).unwrap().state,
        IntentState::Reconciled
    );
    let a3_cancelled = ledger
        .decline(a3.effect_id, OWNER, "telegram:1401", "re-run cleanly")
        .unwrap();
    assert_eq!(a3_cancelled.state, IntentState::Cancelled);

    // Naming attempt 2 while attempt 3 is the latest is refused ...
    let error = ledger
        .plan_intent(comment(OP, Some(a2.effect_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                blocked_by,
                state: IntentState::Cancelled,
                ..
            } if *blocked_by == a3.effect_id
        ),
        "{error}"
    );

    // ... while naming attempt 3 (the latest, cancelled after it was sent) succeeds
    // as attempt 4 only when the owner asks for it (LG14).
    let error = ledger
        .plan_intent(comment(OP, Some(a3.effect_id)))
        .unwrap_err();
    assert_eq!(error.code(), "APPROVER_NOT_OWNER");
    let a4 = ledger
        .plan_intent(NewIntent {
            actor: Actor::person(OWNER),
            ..comment(OP, Some(a3.effect_id))
        })
        .unwrap();
    assert_eq!(a4.attempt, 4);
    assert_eq!(a4.retry_of, Some(a3.effect_id));
    assert_eq!(a4.idempotency_key, format!("{OP}#4"));

    // Once attempt 4 is `done`, no further attempt can start.
    let SendReport::Done(_) = ledger
        .send(a4.effect_id, &FakeDestination::new(), passed)
        .unwrap()
    else {
        panic!("attempt 4 applied");
    };
    for stale in [a1.effect_id, a3.effect_id, a4.effect_id] {
        let error = ledger.plan_intent(comment(OP, Some(stale))).unwrap_err();
        assert!(
            matches!(
                &error,
                LedgerError::RetryBlocked {
                    blocked_by,
                    state: IntentState::Done,
                    ..
                } if *blocked_by == a4.effect_id
            ),
            "{error}"
        );
    }

    // Even if an earlier attempt is `done` and a later row is `failed`, any `done`
    // attempt of the operation blocks a new attempt.
    const EARLIER_DONE: &str = "comment:luandro/guia-la:earlier-done";
    let d1 = ledger.plan_intent(comment(EARLIER_DONE, None)).unwrap();
    let SendReport::Done(_) = ledger
        .send(d1.effect_id, &FakeDestination::new(), passed)
        .unwrap()
    else {
        panic!("d1 applied");
    };
    let d2_id = Uuid::new_v4();
    let bindings_json = serde_json::to_string(&bindings()).unwrap();
    let preconditions_json = serde_json::to_string(&Preconditions::none()).unwrap();
    drop(ledger);
    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    raw.execute(
        "INSERT INTO effect_intents (effect_id, operation_id, attempt, retry_of, actor_kind,
             actor_id, kind, idempotency_key, bindings, preconditions, state, created_seq,
             updated_seq)
         VALUES (?1, ?2, 2, ?3, 'rule', 'M1', 'comment', ?4, ?5, ?6, 'failed', ?7, ?7)",
        rusqlite::params![
            d2_id.to_string(),
            EARLIER_DONE,
            d1.effect_id.to_string(),
            format!("{EARLIER_DONE}#2"),
            bindings_json,
            preconditions_json,
            d1.created_seq,
        ],
    )
    .unwrap();
    drop(raw);

    let mut ledger = open_as_owner(&dir.path().join("ledger.db")).unwrap();
    let error = ledger
        .plan_intent(comment(EARLIER_DONE, Some(d2_id)))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                blocked_by,
                state: IntentState::Done,
                ..
            } if *blocked_by == d1.effect_id
        ),
        "{error}"
    );
}

// ------------------------------------------------------------------ LG16

/// LG16. When the owner approves a resend and the destination cannot be read, the
/// intent stays `reconciled` with the approval kept, an event is recorded, and neither
/// the recheck nor the send runs. Once the destination can be read again, `Found`
/// settles it to `done` without resending, and `NotFound` runs the recheck.
#[test]
fn lg16_unreadable_destination_keeps_approved_resend_reconciled() {
    let (dir, mut ledger) = ledger();
    let (push, github) = lost_push(&mut ledger, "push:luandro/guia-la:resend-unreadable");
    not_found(&mut ledger, &push, &github);
    let down = FakeDestination::new().unreadable();

    // Destination is unreadable when the owner approves: stays `reconciled`, keeps
    // the approval, records an event, skips recheck, and sends nothing.
    let rechecks = std::cell::Cell::new(0u32);
    let counting = |intent: &EffectIntent| {
        rechecks.set(rechecks.get() + 1);
        passed(intent)
    };
    let kept = ledger
        .resend_reconciled(push.effect_id, &down, approval(), counting)
        .unwrap();
    assert_eq!(kept.state, IntentState::Reconciled);
    assert_eq!(kept.resend_approval, Some(approval()));
    assert!(!kept.needs_owner_to_resend());
    assert_eq!(rechecks.get(), 0);
    assert_eq!(github.send_calls(), 1);
    assert!(ledger.open_owner_requests().unwrap().is_empty());
    assert_eq!(requests(&ledger).len(), 1);

    let reconciled_events = ledger
        .events(EventFilter::kind("intent.reconciled"))
        .unwrap();
    assert_eq!(reconciled_events.len(), 2);
    let unreadable_event = &reconciled_events[1];
    assert_eq!(unreadable_event.sequence, kept.updated_seq);
    assert_eq!(unreadable_event.payload["from"], "reconciled");
    assert_eq!(unreadable_event.payload["state"], "reconciled");
    assert_eq!(unreadable_event.payload["answer"], "unreadable");
    assert_eq!(
        unreadable_event.payload["reason"],
        "503 Service Unavailable"
    );
    assert_eq!(unreadable_event.payload["resend"], true);
    assert_eq!(
        unreadable_event.payload["owner_approval"],
        json!(approval())
    );

    // Across a restart, recovery leaves the approved reconciled intent as-is.
    drop(ledger);
    let mut ledger = open_as_owner(&dir.path().join("ledger.db")).unwrap();
    assert_eq!(ledger.recover(&down).unwrap(), RecoveryReport::default());
    let after_restart = ledger.intent(push.effect_id).unwrap();
    assert_eq!(after_restart.state, IntentState::Reconciled);
    assert_eq!(after_restart.resend_approval, Some(approval()));

    // Once the destination is readable and does not have the push, the kept approval
    // proceeds through the fresh recheck to `authorized`, then `sent` -> `done`.
    let kept_approval = after_restart.resend_approval.unwrap();
    let authorized = ledger
        .resend_reconciled(push.effect_id, &github, kept_approval, counting)
        .unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(rechecks.get(), 1);
    let sent = ledger.mark_sent(push.effect_id).unwrap();
    assert_eq!(sent.resend_approval, None);
    let done = ledger
        .record_outcome(push.effect_id, github.send(&sent))
        .unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.times_sent, 2);
    assert_eq!(github.send_calls(), 2);

    // If the pre-resend read instead finds the effect already at the destination,
    // `resend_reconciled` moves straight to `done` without running recheck or sending.
    let (landed, github_has_it) = lost_push_with(
        &mut ledger,
        "push:luandro/guia-la:resend-found-on-read",
        FakeDestination::new().script([SendBehaviour::LoseReply]),
    );
    let blind = FakeDestination::new().blind();
    not_found(&mut ledger, &landed, &blind);
    let kept_landed = ledger
        .resend_reconciled(landed.effect_id, &down, approval(), counting)
        .unwrap();
    assert_eq!(kept_landed.state, IntentState::Reconciled);
    assert_eq!(kept_landed.resend_approval, Some(approval()));
    assert_eq!(rechecks.get(), 1);

    let settled = ledger
        .resend_reconciled(
            landed.effect_id,
            &github_has_it,
            kept_landed.resend_approval.unwrap(),
            counting,
        )
        .unwrap();
    assert_eq!(settled.state, IntentState::Done);
    assert_eq!(settled.destination_ref.as_deref(), Some("ref-1"));
    assert_eq!(settled.resend_approval, None);
    assert_eq!(settled.times_sent, 1);
    assert_eq!(rechecks.get(), 1);
    assert_eq!(github_has_it.send_calls(), 1);
    let done_events = ledger.events(EventFilter::kind("intent.done")).unwrap();
    let settled_event = done_events
        .iter()
        .find(|event| about(event) == landed.effect_id)
        .unwrap();
    assert!(settled_event.payload.get("owner_approval").is_none());
    assert!(settled_event.payload.get("resend").is_none());
}

// ----------------------------------------------------------- crash tests
//
// LG1 above is the crash fixture. These walk the other points a process can die at.

const CRASH_OPERATION: &str = "push:luandro/guia-la:crash";

/// Plan, authorize and mark `sent`, each in its own committed transaction. Returns
/// the intent as it was when `stop` was reached.
fn up_to(ledger: &mut Ledger, destination: &FakeDestination, stop: &str) -> EffectIntent {
    let planned = ledger
        .plan_intent(intent(IntentKind::CandidatePush, CRASH_OPERATION, None))
        .unwrap();
    if stop == "planned" {
        return planned;
    }
    let authorized = ledger.authorize(planned.effect_id, passed).unwrap();
    if stop == "authorized" {
        return authorized;
    }
    let sent = ledger.mark_sent(authorized.effect_id).unwrap();
    if stop == "sent" {
        return sent;
    }
    destination.send(&sent);
    sent
}

/// The child of the three crash tests that stop at `planned`, `authorized` or `sent`.
fn stop_at(db: &Path, stop: &str) -> ! {
    let (mut ledger, _) = Ledger::init(db).unwrap();
    let destination = FakeDestination::new();
    up_to(&mut ledger, &destination, stop);
    crash_now(&destination);
}

/// Crash after the intent is written. On restart it is `held` and unsent, and
/// planning the same operation again does not create a second intent.
#[test]
fn crash_after_planning_an_intent_leaves_it_held_and_unsent() {
    const TEST: &str = "crash_after_planning_an_intent_leaves_it_held_and_unsent";
    if let Some((stage, db)) = child_stage() {
        stop_at(&db, &stage);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let destination = crash(TEST, "planned", &db);
    assert!(destination.applied().is_empty());

    let mut ledger = open(&db).unwrap();
    let push = one(ledger.intents().unwrap(), "planned intent");
    assert_eq!(push.state, IntentState::Held);
    let recovery = ledger.recover(&destination).unwrap();
    assert_eq!(recovery, RecoveryReport::default());
    assert_eq!(destination.send_calls(), 0);

    // The dispatcher runs its planning step again after the restart.
    let error = ledger
        .plan_intent(intent(IntentKind::CandidatePush, CRASH_OPERATION, None))
        .unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::OperationAlreadyPlanned {
                state: IntentState::Held,
                effect_id,
                ..
            } if *effect_id == push.effect_id
        ),
        "{error}"
    );
    assert_eq!(ledger.intents().unwrap().len(), 1);

    // The intent that already exists is the one that is sent, once.
    let SendReport::Done(done) = ledger.send(push.effect_id, &destination, passed).unwrap() else {
        panic!("sent after the restart");
    };
    assert_eq!(done.idempotency_key, push.idempotency_key);
    assert_eq!(destination.send_calls(), 1);
    assert_eq!(destination.applied().len(), 1);
}

/// Crash after the recheck passed, before `sent`. The authorization does not survive:
/// on restart the intent is `held`, and nothing sends it without a fresh recheck.
#[test]
fn crash_after_authorize_before_sent_needs_a_fresh_recheck() {
    const TEST: &str = "crash_after_authorize_before_sent_needs_a_fresh_recheck";
    if let Some((stage, db)) = child_stage() {
        stop_at(&db, &stage);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let destination = crash(TEST, "authorized", &db);
    let mut ledger = open(&db).unwrap();
    let push = one(ledger.intents().unwrap(), "planned intent");
    assert_eq!(push.state, IntentState::Authorized, "as the crash left it");

    let recovery = ledger.recover(&destination).unwrap();
    let held_again = one(recovery.held_again, "intent held again by recovery");
    assert_eq!(held_again.effect_id, push.effect_id);
    assert_eq!(held_again.state, IntentState::Held);
    assert!(recovery.marked_unknown.is_empty() && recovery.done.is_empty());
    let held = ledger.intent(push.effect_id).unwrap();
    assert_eq!(held.state, IntentState::Held);

    // Not without a recheck ...
    let error = ledger.mark_sent(push.effect_id).unwrap_err();
    assert!(matches!(
        &error,
        LedgerError::InvalidTransition {
            from: IntentState::Held,
            to: IntentState::Sent,
            ..
        }
    ));
    // ... and not while the fresh recheck fails.
    let failing = |_: &EffectIntent| Recheck::Failed {
        rule: "permit".to_owned(),
        reason: "authorization expired with the restart".to_owned(),
    };
    let SendReport::Held(_) = ledger.send(push.effect_id, &destination, failing).unwrap() else {
        panic!("held while the recheck fails");
    };
    assert_eq!(destination.send_calls(), 0);

    // A fresh recheck that passes sends it exactly once.
    let SendReport::Done(_) = ledger.send(push.effect_id, &destination, passed).unwrap() else {
        panic!("sent once the fresh recheck passes");
    };
    assert_eq!(destination.send_calls(), 1);
}

/// Crash after `sent` was committed, before the call reached the destination. Nobody
/// can know it never arrived: it is reconciled, the destination cannot find it, and
/// the owner is asked. It is never resent on its own.
#[test]
fn crash_after_sent_before_the_call_is_reconciled_never_resent() {
    const TEST: &str = "crash_after_sent_before_the_call_is_reconciled_never_resent";
    if let Some((stage, db)) = child_stage() {
        stop_at(&db, &stage);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let destination = crash(TEST, "sent", &db);
    let mut ledger = open(&db).unwrap();
    let push = one(ledger.intents().unwrap(), "planned intent");
    assert_eq!(push.state, IntentState::Sent);

    let recovery = ledger.recover(&destination).unwrap();
    assert_eq!(recovery.marked_unknown.len(), 1);
    let reconciled = one(recovery.reconciled, "reconciled intent");
    assert_eq!(reconciled.state, IntentState::Reconciled);
    assert_eq!(destination.send_calls(), 0);
    assert!(destination.applied().is_empty());
    // The owner is asked, and the question is on record.
    let asked = one(requests(&ledger), "question put to the owner");
    assert_eq!(about(&asked), push.effect_id);
    assert_eq!(asked.payload["because"], "not_found");

    // Not retried on its own: the operation has an attempt that is unresolved.
    let retry = NewIntent {
        retry_of: Some(push.effect_id),
        ..intent(IntentKind::CandidatePush, CRASH_OPERATION, None)
    };
    let error = ledger.plan_intent(retry).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::RetryBlocked {
                state: IntentState::Reconciled,
                ..
            }
        ),
        "{error}"
    );
    // It is the owner's call now.
    let error = ledger
        .send(push.effect_id, &destination, passed)
        .unwrap_err();
    assert!(matches!(
        &error,
        LedgerError::UnexpectedState {
            expected: IntentState::Held,
            found: IntentState::Reconciled,
            ..
        }
    ));
}

/// The child: the destination applied the push; the outcome's transaction changed the
/// intent's state on disk but died before committing. It writes what the library
/// writes, a commit with its event, so that the state change is one the schema allows.
fn die_inside_outcome_transaction(db: &Path) -> ! {
    let (mut ledger, _) = Ledger::init(db).unwrap();
    let destination = FakeDestination::new();
    let sent = up_to(&mut ledger, &destination, "applied");
    let raw = rusqlite::Connection::open(db).unwrap();
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    raw_move(&raw, sent.effect_id, "done");
    crash_now(&destination);
}

/// Crash inside the transaction that records the outcome. The uncommitted change is
/// gone on restart: the intent is still `sent`, so it is reconciled, not trusted.
#[test]
fn crash_inside_the_outcome_transaction_keeps_the_intent_sent() {
    const TEST: &str = "crash_inside_the_outcome_transaction_keeps_the_intent_sent";
    if let Some((_, db)) = child_stage() {
        die_inside_outcome_transaction(&db);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let destination = crash(TEST, "applied", &db);
    assert_eq!(destination.applied().len(), 1);

    let mut ledger = open(&db).unwrap();
    let push = one(ledger.intents().unwrap(), "planned intent");
    assert_eq!(
        push.state,
        IntentState::Sent,
        "the uncommitted `done` did not survive the crash"
    );

    let recovery = ledger.recover(&destination).unwrap();
    assert_eq!(recovery.marked_unknown.len(), 1);
    assert_eq!(recovery.done.len(), 1);
    let done = ledger.intent(push.effect_id).unwrap();
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.destination_ref.as_deref(), Some("ref-1"));
    assert_eq!(destination.send_calls(), 0, "no second push");
}

/// The child: die inside a transaction that has written more than SQLite's page cache
/// holds (about 2 MB by default), so it already spilled uncommitted pages into the
/// write-ahead log.
fn die_mid_transaction(db: &Path) -> ! {
    let (mut ledger, _) = Ledger::init(db).unwrap();
    ledger.append(vec![event("before.crash")]).unwrap();
    let outcome = ledger.transact(|tx| -> Result<(), LedgerError> {
        for chunk in 0..1500 {
            tx.append(NewEvent::new(
                "bulk.observation",
                Actor::model("gpt-5.4"),
                json!({ "chunk": chunk, "text": "x".repeat(2048) }),
            ))?;
        }
        crash_now(&FakeDestination::new());
    });
    unreachable!("the child dies inside the transaction: {outcome:?}");
}

/// Crash mid-transaction, with uncommitted pages already on disk. None of them count:
/// nothing is stored, no sequence is consumed, and the next commit continues where
/// the last one stopped.
#[test]
fn crash_mid_transaction_stores_nothing_and_wastes_no_sequence() {
    const TEST: &str = "crash_mid_transaction_stores_nothing_and_wastes_no_sequence";
    if let Some((_, db)) = child_stage() {
        die_mid_transaction(&db);
    }

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    crash(TEST, "mid_transaction", &db);

    // Proof that the dead transaction reached the disk: its pages are in the log.
    let wal = fs::metadata(dir.path().join("ledger.db-wal"))
        .unwrap()
        .len();
    assert!(
        wal > 1024 * 1024,
        "uncommitted frames must have reached the write-ahead log (it is {wal} bytes)"
    );

    let mut ledger = open(&db).unwrap();
    assert_eq!(
        kinds(&ledger),
        ["ledger.migrated", "ledger.migrated", "before.crash"]
    );
    assert_eq!(ledger.last_sequence().unwrap(), 3);

    let stored = ledger
        .append(vec![event("after.restart.1"), event("after.restart.2")])
        .unwrap();
    for (ordinal, outcome) in stored.iter().enumerate() {
        let AppendOutcome::Stored(event) = outcome else {
            panic!("stored");
        };
        assert_eq!(event.sequence, 4);
        assert_eq!(event.ordinal, ordinal as u32);
    }
    assert_eq!(ledger.last_sequence().unwrap(), 4);
}

/// Without a crash: a transaction that fails keeps nothing, and one that stores only
/// duplicates consumes no sequence.
#[test]
fn a_transaction_that_fails_keeps_nothing_and_no_sequence() {
    let (_dir, mut ledger) = ledger();
    let before = ledger.last_sequence().unwrap();

    let error = ledger
        .transact(|tx| -> Result<(), LedgerError> {
            tx.append(event("one"))?;
            tx.append(event("two"))?;
            tx.plan_intent(intent(IntentKind::CandidatePush, CRASH_OPERATION, None))?;
            Err(LedgerError::Empty { what: "test" })
        })
        .unwrap_err();
    assert_eq!(error.code(), "INVALID_INPUT");
    assert_eq!(ledger.last_sequence().unwrap(), before);
    assert_eq!(kinds(&ledger), ["ledger.migrated", "ledger.migrated"]);
    assert!(ledger.intents().unwrap().is_empty());

    // The same event delivered twice, in one transaction and again later.
    let id = uuid::Uuid::new_v4();
    let twice = NewEvent {
        event_id: Some(id),
        ..event("delivered.twice")
    };
    let outcomes = ledger.append(vec![twice.clone(), twice.clone()]).unwrap();
    assert!(matches!(
        &outcomes[..],
        [AppendOutcome::Stored(_), AppendOutcome::DuplicateIgnored]
    ));
    assert_eq!(ledger.last_sequence().unwrap(), before + 1);
    let again = ledger.append(vec![twice]).unwrap();
    assert!(matches!(&again[..], [AppendOutcome::DuplicateIgnored]));
    assert_eq!(ledger.last_sequence().unwrap(), before + 1);
    assert_eq!(
        ledger
            .events(EventFilter::kind("delivered.twice"))
            .unwrap()
            .len(),
        1
    );
}

// ---------------------------------------------------------------- guards

/// The append-only triggers: no UPDATE, no DELETE, and no `INSERT OR REPLACE` on an
/// occupied slot, for events and every other record. Duplicate event ids are ignored
/// here too, not only by the library.
#[test]
fn append_only_triggers_refuse_update_delete_and_overwrite() {
    let (dir, mut ledger) = ledger();
    let context = DecisionContext {
        issue: Some("42".to_owned()),
        task: None,
        actor: Actor::rule("B"),
        policy_version: POLICY.to_owned(),
    };
    ledger
        .decide(
            &json!({ "obligations": [] }),
            |_| Verdict {
                rule_id: "B1".to_owned(),
                action: "cheapest_qualified".to_owned(),
                reason: String::new(),
            },
            context,
        )
        .unwrap();
    ledger
        .plan_intent(intent(IntentKind::CandidatePush, CRASH_OPERATION, None))
        .unwrap();
    let events = ledger.events(EventFilter::all()).unwrap();
    let intents = ledger.intents().unwrap();
    drop(ledger);

    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    let refuses = |sql: &str, message: &str| {
        let Err(error) = raw.execute_batch(sql) else {
            panic!("not refused: {sql}");
        };
        assert!(error.to_string().contains(message), "{sql}: {error}");
    };

    // Events. The triggers are per row: a write that touches a row is refused ...
    refuses(
        "UPDATE events SET kind = 'rewritten'",
        "events are append-only",
    );
    refuses("DELETE FROM events", "events are append-only");
    refuses(
        "DELETE FROM events WHERE kind = 'intent.created'",
        "events are append-only",
    );
    // ... and one that matches no row changes nothing, so there is nothing to refuse.
    let changed = raw
        .execute("DELETE FROM events WHERE kind = 'no such kind'", [])
        .unwrap();
    assert_eq!(changed, 0);
    // `INSERT OR REPLACE` is refused whenever it lands on an occupied (sequence,
    // ordinal) slot, whichever other constraint the row collides with.
    refuses(
        "INSERT OR REPLACE INTO events
         SELECT sequence, ordinal, '00000000-0000-0000-0000-000000000000', schema_version,
                'rewritten', occurred_at, issue, task, actor_kind, actor_id, policy_version, payload
         FROM events WHERE kind = 'intent.created'",
        "events are append-only",
    );
    refuses(
        "INSERT OR REPLACE INTO events
         SELECT sequence, ordinal, event_id, schema_version,
                'rewritten', occurred_at, issue, task, actor_kind, actor_id, policy_version, payload
         FROM events WHERE kind = 'intent.created'",
        "events are append-only",
    );
    // A duplicate event id is ignored, as the envelope rule says: not stored twice,
    // and not a rewrite either, even through `INSERT OR REPLACE`.
    for sql in [
        "INSERT INTO events
         SELECT sequence + 1, ordinal, event_id, schema_version, kind, occurred_at,
                issue, task, actor_kind, actor_id, policy_version, payload
         FROM events WHERE kind = 'intent.created'",
        "INSERT OR REPLACE INTO events
         SELECT sequence + 1, ordinal, event_id, schema_version,
                'rewritten', occurred_at, issue, task, actor_kind, actor_id, policy_version, payload
         FROM events WHERE kind = 'intent.created'",
    ] {
        let changed = raw.execute(sql, []).unwrap();
        assert_eq!(changed, 0, "{sql}");
    }

    // The other records.
    refuses("DELETE FROM commits", "commits are append-only");
    refuses(
        "UPDATE commits SET committed_at = 'x'",
        "commits are append-only",
    );
    refuses("DELETE FROM snapshots", "snapshots are append-only");
    refuses(
        "UPDATE snapshots SET inputs = '{}'",
        "snapshots are append-only",
    );
    refuses("DELETE FROM decisions", "decisions are append-only");
    refuses(
        "UPDATE decisions SET action = 'x'",
        "decisions are append-only",
    );
    refuses(
        "DELETE FROM effect_intents",
        "effect_intents are append-only",
    );

    // An intent's inputs are immutable; a changed input needs a new intent.
    refuses(
        "UPDATE effect_intents SET bindings = '{}'",
        "intent inputs are immutable",
    );
    refuses(
        "UPDATE effect_intents SET idempotency_key = 'another-key'",
        "intent inputs are immutable",
    );
    refuses(
        "UPDATE effect_intents SET operation_id = 'another-operation'",
        "intent inputs are immutable",
    );
    // An intent's state does not change without an event behind it. The edge is a
    // legal one (`held -> authorized`), so only the missing event refuses it.
    refuses(
        "UPDATE effect_intents SET state = 'authorized'",
        "without an event",
    );
    drop(raw);

    let ledger = open(&dir.path().join("ledger.db")).unwrap();
    assert_eq!(ledger.events(EventFilter::all()).unwrap(), events);
    assert_eq!(ledger.intents().unwrap(), intents);
}

/// The intents table is a projection: every row is what the `intent.*` events about
/// it say, in order. A question put to the owner is about an intent too, but it is
/// not a state: it is never the last word on one.
#[test]
fn the_intents_table_is_what_the_event_log_says() {
    let (_dir, mut ledger) = ledger();
    let applied = ledger
        .plan_intent(intent(IntentKind::CandidatePush, "op:applied", None))
        .unwrap();
    let SendReport::Done(_) = ledger
        .send(applied.effect_id, &FakeDestination::new(), passed)
        .unwrap()
    else {
        panic!("applied");
    };
    // Reconciled, with the owner asked in the same commit.
    let losing = FakeDestination::new()
        .script([SendBehaviour::LoseReply])
        .blind();
    let asked = ledger
        .plan_intent(intent(IntentKind::Merge, "op:asked", None))
        .unwrap();
    assert!(ledger.send(asked.effect_id, &losing, passed).is_err());
    assert_eq!(
        ledger.reconcile(asked.effect_id, &losing).unwrap().state,
        IntentState::Reconciled
    );
    let retry = ledger
        .plan_intent(NewIntent {
            retry_of: Some(asked.effect_id),
            ..intent(IntentKind::Merge, "op:asked", None)
        })
        .unwrap_err();
    assert!(matches!(retry, LedgerError::RetryBlocked { .. }));
    // Left `unknown` by an unreadable destination: the owner is asked, and the only
    // event about it since the send is the question.
    let (unreadable, _) = lost_push(&mut ledger, "op:unreadable");
    assert_eq!(
        ledger
            .reconcile(unreadable.effect_id, &FakeDestination::new().unreadable())
            .unwrap()
            .state,
        IntentState::Unknown
    );

    let events = ledger.events(EventFilter::all()).unwrap();
    let intents = ledger.intents().unwrap();
    assert_eq!(intents.len(), 3);
    let asked = requests(&ledger);
    assert_eq!(asked.len(), 2, "the owner is asked about two of them");
    for intent in &intents {
        let own: Vec<&Event> = events
            .iter()
            .filter(|event| event.payload["effect_id"] == json!(intent.effect_id))
            .collect();
        assert!(!own.is_empty());
        let states: Vec<&Event> = own
            .iter()
            .copied()
            .filter(|event| event.kind.starts_with("intent."))
            .collect();
        let created = states[0];
        assert_eq!(created.kind, "intent.created");
        assert_eq!(created.sequence, intent.created_seq);
        for (field, value) in [
            ("operation_id", json!(intent.operation_id)),
            ("attempt", json!(intent.attempt)),
            ("retry_of", json!(intent.retry_of)),
            ("kind", json!(intent.kind)),
            ("idempotency_key", json!(intent.idempotency_key)),
            ("bindings", json!(intent.bindings)),
            ("preconditions", json!(intent.preconditions)),
        ] {
            assert_eq!(created.payload[field], value, "{}", intent.operation_id);
        }
        // The state is the last state event's; `held` is where an intent starts.
        let last = states.last().unwrap();
        let expected = if last.kind == "intent.created" {
            "held"
        } else {
            intent.state.event_kind()
        };
        assert_eq!(last.kind, expected);
        assert_eq!(last.sequence, intent.updated_seq);
        // Times sent, the destination's reference and the owner's approval are read
        // off the events too.
        assert_eq!(
            own.iter()
                .filter(|event| event.kind == "intent.sent")
                .count(),
            intent.times_sent as usize
        );
        let reference = own
            .iter()
            .filter_map(|event| event.payload["destination_ref"].as_str())
            .next_back();
        assert_eq!(reference, intent.destination_ref.as_deref());
    }

    // Every question on record is about an intent that is unresolved, and it was put
    // with the event that left it so, or after it.
    for question in &asked {
        let intent = intents
            .iter()
            .find(|intent| intent.effect_id == about(question))
            .unwrap();
        assert!(
            intent.state.is_unresolved(),
            "{} is {}",
            question.payload["operation_id"],
            intent.state
        );
        assert!(question.sequence >= intent.updated_seq);
    }
    // Both are still open: this is what a digest reads.
    assert_eq!(ledger.open_owner_requests().unwrap(), asked);
}

/// One writer at a time. Readers are never blocked and can never write.
#[test]
fn one_writer_at_a_time_and_readers_never_block() {
    let (dir, mut ledger) = ledger();
    let db = dir.path().join("ledger.db");

    let error = open(&db).unwrap_err();
    assert!(
        matches!(&error, LedgerError::WriterLocked { path } if *path == db),
        "{error}"
    );
    assert_eq!(error.code(), "WRITER_LOCKED");
    assert!(error.is_retryable());

    let mut reader = Ledger::open_readonly(&db).unwrap();
    ledger.append(vec![event("written.by.the.writer")]).unwrap();
    assert_eq!(
        kinds(&reader),
        [
            "ledger.migrated",
            "ledger.migrated",
            "written.by.the.writer"
        ]
    );
    let error = reader.append(vec![event("from.a.reader")]).unwrap_err();
    assert!(error.to_string().contains("readonly"), "{error}");
    assert_eq!(
        kinds(&reader),
        [
            "ledger.migrated",
            "ledger.migrated",
            "written.by.the.writer"
        ]
    );

    // The lock dies with its holder.
    drop(ledger);
    assert!(open(&db).is_ok());
}

/// Every event carries the envelope part 11 lists.
#[test]
fn every_event_carries_the_envelope_part_11_lists() {
    let (_dir, mut ledger) = ledger();
    let mut tagged = event("tagged");
    tagged.issue = Some("42".to_owned());
    tagged.task = Some("task-7".to_owned());
    tagged.policy_version = POLICY.to_owned();
    ledger
        .transact(|tx| -> Result<(), LedgerError> {
            tx.append(event("one"))?;
            tx.append(event("two"))?;
            tx.append(tagged)?;
            Ok(())
        })
        .unwrap();
    ledger.append(vec![event("three")]).unwrap();

    let events = ledger.events(EventFilter::all()).unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        [1, 2, 3, 3, 3, 4],
        "one sequence per committed transaction"
    );
    assert_eq!(
        events.iter().map(|event| event.ordinal).collect::<Vec<_>>(),
        [0, 0, 0, 1, 2, 0],
        "the place inside the transaction"
    );
    let mut ids = std::collections::HashSet::new();
    for event in &events {
        assert_eq!(event.schema_version, EVENT_SCHEMA_VERSION);
        assert!(ids.insert(event.event_id), "event ids are unique");
        assert!(!event.kind.is_empty());
        assert!(event.payload.is_object());
        assert!(!event.actor.id.is_empty());
        // `occurred_at` is RFC 3339 in UTC: 2026-12-13T02:47:00.123456789Z
        let at = event.occurred_at.as_str();
        assert!(
            at.len() >= 20
                && at.ends_with('Z')
                && at.as_bytes().get(4) == Some(&b'-')
                && at.as_bytes().get(10) == Some(&b'T')
                && at.as_bytes().get(13) == Some(&b':'),
            "{at}"
        );
    }
    let tagged = &events[4];
    assert_eq!(
        (tagged.issue.as_deref(), tagged.task.as_deref()),
        (Some("42"), Some("task-7"))
    );
    assert_eq!(tagged.policy_version, POLICY);

    // Lookups.
    assert_eq!(
        ledger.events(EventFilter::kind("two")).unwrap(),
        [events[3].clone()]
    );
    assert_eq!(
        ledger.events(EventFilter::issue("42")).unwrap(),
        std::slice::from_ref(tagged)
    );
    assert_eq!(
        ledger.event(events[5].event_id).unwrap(),
        Some(events[5].clone())
    );
    assert_eq!(ledger.schema_version().unwrap(), SCHEMA_VERSION);
}

/// An event with an unknown schema version is refused.
#[test]
fn an_event_with_an_unknown_schema_version_is_refused() {
    let (_dir, mut ledger) = ledger();
    let before = ledger.last_sequence().unwrap();
    let mut foreign = event("from.a.newer.binary");
    foreign.schema_version = EVENT_SCHEMA_VERSION + 1;
    let error = ledger.append(vec![event("fine"), foreign]).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::EventSchemaUnknown { found, known }
                if *found == EVENT_SCHEMA_VERSION + 1 && *known == EVENT_SCHEMA_VERSION
        ),
        "{error}"
    );
    assert_eq!(error.code(), "EVENT_SCHEMA_UNKNOWN");
    assert_eq!(ledger.last_sequence().unwrap(), before);
}

/// `sent` is on disk before the destination is called. The destination checks, from
/// another connection, what a different process would see.
#[test]
fn a_sent_intent_is_on_disk_before_the_destination_is_called() {
    let (dir, mut ledger) = ledger();
    let db = dir.path().join("ledger.db");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
    let destination = FakeDestination::new().on_send({
        let seen = seen.clone();
        move |intent: &EffectIntent| {
            let reader = Ledger::open_readonly(&db).unwrap();
            *seen.borrow_mut() = Some(reader.intent(intent.effect_id).unwrap().state);
        }
    });
    let push = ledger
        .plan_intent(intent(IntentKind::CandidatePush, "op:on-disk-first", None))
        .unwrap();
    let SendReport::Done(_) = ledger.send(push.effect_id, &destination, passed).unwrap() else {
        panic!("applied");
    };
    assert_eq!(
        (*seen.borrow()).map(|state| state == IntentState::Sent),
        Some(true)
    );
}

/// The state directory is private: directories 0700, files 0600.
#[test]
fn init_creates_private_directories_and_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state/ledger/ledger.db");
    let (mut ledger, _) = Ledger::init(&db).unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.path().join("state")), 0o700);
    assert_eq!(mode(&dir.path().join("state/ledger")), 0o700);
    assert_eq!(mode(&db), 0o600);
    assert_eq!(
        mode(&dir.path().join("state/ledger/ledger.db.writer.lock")),
        0o600
    );
    // SQLite gives the write-ahead log the database's permissions, once it exists.
    ledger.append(vec![event("first.write")]).unwrap();
    assert_eq!(mode(&dir.path().join("state/ledger/ledger.db-wal")), 0o600);
    drop(ledger);
}

/// A read-only handle cannot migrate, so it refuses a schema that is not current.
#[test]
fn a_read_only_handle_refuses_a_schema_it_would_have_to_migrate() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("empty.db");
    fs::write(&db, []).unwrap();

    let error = Ledger::open_readonly(&db).unwrap_err();
    assert!(
        matches!(
            &error,
            LedgerError::SchemaTooOld {
                db: 0,
                binary: SCHEMA_VERSION,
            }
        ),
        "{error}"
    );
    assert_eq!(error.code(), "SCHEMA_TOO_OLD");
    assert!(error.is_retryable());

    // Once a writer has migrated it, the same handle reads it.
    drop(Ledger::init(&db).unwrap());
    assert!(Ledger::open_readonly(&db).is_ok());
}

/// A destination that loses every answer, and says why with the text it was given.
struct LosesAnswer(String);

impl Destination for LosesAnswer {
    fn check(&self, _: &EffectIntent) -> Check {
        Check::Unreadable("503 Service Unavailable".to_owned())
    }

    fn send(&self, _: &EffectIntent) -> Sent {
        Sent::Unknown(self.0.clone())
    }
}

/// A destination's own id, or the reason it gives, can look token-like. It is never
/// stored, and never echoed in an error either. The outcome is still recorded: an
/// effect that is `done` must not stay `unknown` because its reference could not be
/// written.
#[test]
fn a_token_like_destination_reference_is_left_out_and_the_outcome_is_still_recorded() {
    let (dir, mut ledger) = ledger();
    let opaque = "Ab3dEf7hIj9lMn2pQr5tUv8xYz1cDe4gHj6kQr9t";
    let github = FakeDestination::new().script([
        SendBehaviour::ApplyAs(opaque.to_owned()),
        SendBehaviour::Reject(format!("bad credentials: {opaque}")),
    ]);

    let merged = ledger
        .plan_intent(intent(IntentKind::Merge, "op:token-like-reference", None))
        .unwrap();
    let SendReport::Done(done) = ledger.send(merged.effect_id, &github, passed).unwrap() else {
        panic!("applied");
    };
    assert_eq!(done.state, IntentState::Done);
    assert_eq!(done.destination_ref, None, "the reference is not stored");
    let event = one(
        ledger.events(EventFilter::kind("intent.done")).unwrap(),
        "intent.done event",
    );
    assert!(event.payload["destination_ref"].is_null());
    assert_eq!(event.payload["destination_ref_omitted"], true);

    let commented = ledger
        .plan_intent(intent(IntentKind::Comment, "op:token-like-reason", None))
        .unwrap();
    let SendReport::Failed(failed) = ledger.send(commented.effect_id, &github, passed).unwrap()
    else {
        panic!("refused by the destination");
    };
    assert_eq!(failed.state, IntentState::Failed);
    let event = one(
        ledger.events(EventFilter::kind("intent.failed")).unwrap(),
        "intent.failed event",
    );
    assert_eq!(event.payload["reason"], "[omitted: token-like text]");

    // The reason for a lost answer gets the same care. It is not stored, but it is
    // the error the caller shows and logs.
    let push = ledger
        .plan_intent(intent(
            IntentKind::CandidatePush,
            "op:token-like-unknown",
            None,
        ))
        .unwrap();
    let error = ledger
        .send(
            push.effect_id,
            &LosesAnswer(format!("502 from the proxy: {opaque}")),
            passed,
        )
        .unwrap_err();
    assert_eq!(error.code(), "EFFECT_OUTCOME_UNKNOWN", "{error}");
    assert!(!format!("{error} {error:?}").contains(opaque), "{error}");
    assert!(error.to_string().contains("omitted"), "{error}");
    let event = one(
        ledger.events(EventFilter::kind("intent.unknown")).unwrap(),
        "intent.unknown event",
    );
    assert_eq!(event.payload["reason"], "[omitted: token-like text]");

    // None of the strings is in any database file.
    drop(ledger);
    for (path, bytes) in files(&dir) {
        assert!(
            !bytes
                .windows(opaque.len())
                .any(|window| window == opaque.as_bytes()),
            "{} holds the token-like string",
            path.display()
        );
    }
}

/// A destination that changes the ledger while it is being asked, the way a bug or a
/// tampering writer would.
struct Tampering<'a> {
    db: PathBuf,
    tampered: uuid::Uuid,
    asked: &'a std::cell::Cell<u32>,
}

impl Destination for Tampering<'_> {
    fn check(&self, intent: &EffectIntent) -> ledger::Check {
        self.asked.set(self.asked.get() + 1);
        if intent.effect_id == self.tampered {
            // Another process already reconciled it: a legal transition (`unknown -> done`),
            // written with the commit and event the schema requires, so the current
            // `reconcile` sees it is no longer `unknown` when it commits.
            let other = rusqlite::Connection::open(&self.db).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            raw_move(&other, self.tampered, "done");
            other.execute_batch("COMMIT").unwrap();
        }
        ledger::Check::NotFound
    }

    fn send(&self, _: &EffectIntent) -> Sent {
        panic!("recovery never sends");
    }
}

/// One intent that cannot be reconciled does not stop recovery: it stays as it is
/// and is reported, and the others are still settled.
#[test]
fn recovery_goes_on_when_one_intent_cannot_be_reconciled() {
    let (dir, mut ledger) = ledger();
    let mut lost = Vec::new();
    for n in 1..=2 {
        let losing = FakeDestination::new().script([SendBehaviour::LoseReply]);
        let push = ledger
            .plan_intent(intent(
                IntentKind::CandidatePush,
                &format!("op:recovery-{n}"),
                None,
            ))
            .unwrap();
        assert!(ledger.send(push.effect_id, &losing, passed).is_err());
        lost.push(push);
    }

    let asked = std::cell::Cell::new(0);
    let destination = Tampering {
        db: dir.path().join("ledger.db"),
        tampered: lost[0].effect_id,
        asked: &asked,
    };
    let recovery = ledger.recover(&destination).unwrap();

    assert_eq!(asked.get(), 2, "the second push was asked about too");
    let failed = one(recovery.not_reconciled, "unreconciled intent");
    assert_eq!(failed.intent.effect_id, lost[0].effect_id);
    assert_eq!(failed.code, "INVALID_TRANSITION");
    let settled = one(recovery.reconciled, "reconciled intent");
    assert_eq!(settled.effect_id, lost[1].effect_id);
    assert_eq!(settled.state, IntentState::Reconciled);
    assert_eq!(
        ledger.intent(lost[1].effect_id).unwrap().state,
        IntentState::Reconciled
    );
}

/// The triggers on an intent's state match `IntentState::can_go` for every pair of
/// states, so neither the library nor raw SQL can move an intent onto an illegal
/// edge. Each legal edge is taken here by raw SQL, on a commit that holds an event,
/// which is the only write the schema accepts.
#[test]
fn the_transition_trigger_matches_the_library_for_every_pair_of_states() {
    let (dir, ledger) = ledger();
    drop(ledger);
    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();

    let mut edges = 0;
    for from in IntentState::ALL {
        for to in IntentState::ALL {
            if from == to {
                continue;
            }
            let id = Uuid::new_v4();
            raw.execute(
                "INSERT INTO effect_intents (effect_id, operation_id, attempt, actor_kind, actor_id,
                     kind, idempotency_key, bindings, preconditions, state, created_seq, updated_seq)
                 VALUES (?1, ?2, 1, 'rule', 'M1', 'candidate_push', ?2, '{}', '{}', ?3, 1, 1)",
                rusqlite::params![
                    id.to_string(),
                    format!("op:{from}:{to}"),
                    from.as_str()
                ],
            )
            .unwrap();
            // The commit and its event first, as the library writes them; then the state.
            let commit = raw_commit(&raw, id, to.event_kind());
            let result = raw
                .execute(
                    "UPDATE effect_intents SET state = ?2, updated_seq = ?3 WHERE effect_id = ?1",
                    rusqlite::params![id.to_string(), to.as_str(), commit],
                )
                .map_err(LedgerError::from);
            if from.can_go(to) {
                let changed = result
                    .unwrap_or_else(|error| panic!("{from} -> {to} should be allowed: {error}"));
                assert_eq!(changed, 1);
                let state: String = raw
                    .query_row(
                        "SELECT state FROM effect_intents WHERE effect_id = ?1",
                        [&id.to_string()],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(state, to.as_str(), "{from} -> {to}");
            } else {
                let error = result.expect_err(&format!("{from} -> {to} should be refused"));
                assert!(
                    matches!(
                        &error,
                        LedgerError::InvalidTransition {
                            effect_id,
                            from: got_from,
                            to: got_to,
                        } if *effect_id == id && *got_from == from && *got_to == to
                    ),
                    "{from} -> {to}: {error}"
                );
            }
            edges += 1;
        }
    }
    assert_eq!(edges, 56, "every ordered pair of distinct states");
}

/// Raw SQL cannot change an intent's state on its own. `updated_seq` must advance to
/// an existing commit, and that commit must hold an event: that is what ties every
/// state in the table to the event log.
#[test]
fn raw_sql_cannot_change_an_intents_state_without_an_event() {
    let (dir, mut ledger) = ledger();
    let planned = ledger
        .plan_intent(intent(
            IntentKind::CandidatePush,
            "op:state-needs-event",
            None,
        ))
        .unwrap();
    assert_eq!(
        ledger.intent(planned.effect_id).unwrap().state,
        IntentState::Held
    );
    drop(ledger);
    let db = dir.path().join("ledger.db");

    let raw = rusqlite::Connection::open(&db).unwrap();
    let id = planned.effect_id.to_string();
    let state = || -> String {
        raw.query_row(
            "SELECT state FROM effect_intents WHERE effect_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap()
    };
    // The edge is a legal one (`held -> authorized`), so only the event can refuse it.
    let refuses = |what: &str, sql: &str| {
        let error = LedgerError::from(raw.execute(sql, [&id]).unwrap_err());
        assert!(
            matches!(
                &error,
                LedgerError::UnrecordedStateChange { effect_id } if *effect_id == planned.effect_id
            ),
            "{what}: {error}"
        );
        assert_eq!(error.code(), "UNRECORDED_STATE_CHANGE", "{what}");
        assert_eq!(state(), "held", "{what}");
    };
    refuses(
        "updated_seq is left where it is",
        "UPDATE effect_intents SET state = 'authorized' WHERE effect_id = ?1",
    );
    refuses(
        "updated_seq is set to itself",
        "UPDATE effect_intents SET state = 'authorized', updated_seq = updated_seq WHERE effect_id = ?1",
    );
    refuses(
        "updated_seq goes backwards",
        "UPDATE effect_intents SET state = 'authorized', updated_seq = 1 WHERE effect_id = ?1",
    );
    refuses(
        "updated_seq names the commit the intent is already on, not a new one",
        "UPDATE effect_intents SET state = 'authorized',
                updated_seq = (SELECT MAX(sequence) FROM commits) WHERE effect_id = ?1",
    );
    refuses(
        "updated_seq names a commit that does not exist",
        "UPDATE effect_intents SET state = 'authorized', updated_seq = 99999 WHERE effect_id = ?1",
    );
    // A commit with no event in it does not count.
    raw.execute(
        "INSERT INTO commits (sequence, committed_at)
         VALUES ((SELECT COALESCE(MAX(sequence), 0) + 1 FROM commits), '2026-12-13T00:00:00Z')",
        [],
    )
    .unwrap();
    refuses(
        "updated_seq names a commit that holds no event",
        "UPDATE effect_intents SET state = 'authorized',
                updated_seq = (SELECT MAX(sequence) FROM commits) WHERE effect_id = ?1",
    );

    // With the commit and its event, the same change goes through, and the library
    // reads it back pointing at that commit.
    raw_move(&raw, planned.effect_id, "authorized");
    assert_eq!(state(), "authorized");
    drop(raw);
    let ledger = open(&db).unwrap();
    let authorized = ledger.intent(planned.effect_id).unwrap();
    assert_eq!(authorized.state, IntentState::Authorized);
    assert_eq!(authorized.updated_seq, ledger.last_sequence().unwrap());
}
