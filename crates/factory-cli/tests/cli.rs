//! The `factory ledger` verbs, run as a user runs them.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn factory(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_factory"))
        .args(args)
        .output()
        .expect("run factory")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn run(db: &Path, args: &[&str]) -> Output {
    let db = db.to_str().unwrap();
    let mut all = vec!["ledger", args[0], db];
    all.extend_from_slice(&args[1..]);
    factory(&all)
}

#[test]
fn init_events_and_intents_on_a_fresh_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    assert!(!db.exists());

    let init = run(&db, &["init"]);
    assert!(init.status.success(), "{}", text(&init.stderr));
    let out = text(&init.stdout);
    assert!(out.contains(&format!("created {}", db.display())), "{out}");
    assert!(out.contains("schema 2, 2 events"), "{out}");

    let events = run(&db, &["events"]);
    assert!(events.status.success(), "{}", text(&events.stderr));
    let out = text(&events.stdout);
    assert!(
        out.contains("ledger.migrated") && out.contains("2 events"),
        "{out}"
    );

    let filtered = run(&db, &["events", "--kind", "nothing.of.this.kind"]);
    assert!(filtered.status.success());
    assert_eq!(text(&filtered.stdout), "0 events\n");

    let json = run(&db, &["events", "--json"]);
    assert!(json.status.success());
    let json = text(&json.stdout);
    let lines: Vec<&str> = json.lines().collect();
    assert_eq!(lines.len(), 2);
    let event: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(event["kind"], "ledger.migrated");
    assert_eq!(event["sequence"], 1);
    assert_eq!(event["ordinal"], 0);
    assert_eq!(event["schema_version"], 1);
    assert_eq!(event["event_id"].as_str().unwrap().len(), 36);

    let intents = run(&db, &["intents"]);
    assert!(intents.status.success());
    assert!(text(&intents.stdout).contains("0 intents"));
    let json = run(&db, &["intents", "--json"]);
    assert_eq!(text(&json.stdout), "");

    // `init` on an existing ledger opens it; nothing is created twice.
    let again = run(&db, &["init"]);
    assert!(again.status.success());
    assert!(text(&again.stdout).contains(&format!("opened {}", db.display())));
    assert!(text(&again.stdout).contains("schema 2, 2 events"));
}

#[test]
fn demo_walks_a_push_through_a_lost_answer_to_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");

    let demo = run(&db, &["demo"]);
    assert!(demo.status.success(), "{}", text(&demo.stderr));
    let out = text(&demo.stdout);
    for expected in [
        "1. The push is written as an intent before anything is called.",
        "2. The recheck passes, `sent` is committed, the call is made.",
        "EFFECT_OUTCOME_UNKNOWN",
        "The intent is unknown. It is not failed, and it is not safe to retry.",
        "The fork ref is unchanged",
        "The intent is reconciled.",
        "OWNER ASKED",
        "RETRY_BLOCKED",
        "APPROVAL_REQUIRED",
        "GitHub was called 1 time(s) in total.",
    ] {
        assert!(
            out.contains(expected),
            "the demo does not say {expected:?}:\n{out}"
        );
    }
    // One story, the one of LG8: the push never arrived, so the fork ref is unchanged.
    // The demo never says that GitHub applied it.
    assert!(
        !out.contains("GitHub applies") && !out.contains("GitHub answers: not found"),
        "the demo tells two stories:\n{out}"
    );

    let intents = run(&db, &["intents", "--json"]);
    assert!(intents.status.success());
    let intents = text(&intents.stdout);
    let lines: Vec<&str> = intents.lines().collect();
    assert_eq!(lines.len(), 1, "one push intent");
    let intent: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(intent["state"], "reconciled");
    assert_eq!(intent["kind"], "candidate_push");
    assert_eq!(intent["idempotency_key"], "push:luandro/guia-la:fix-42#1");
    assert_eq!(intent["times_sent"], 1);

    // Asking the owner is a record of its own: the question is an event, and what it
    // says is what the demo printed.
    let asked = run(
        &db,
        &["events", "--kind", "human_decision.requested", "--json"],
    );
    assert!(asked.status.success(), "{}", text(&asked.stderr));
    let asked = text(&asked.stdout);
    let lines: Vec<&str> = asked.lines().collect();
    assert_eq!(lines.len(), 1, "one question put to the owner:\n{asked}");
    let request: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(request["kind"], "human_decision.requested");
    assert_eq!(request["payload"]["asks"], "resend");
    assert_eq!(request["payload"]["because"], "not_found");
    assert_eq!(
        request["payload"]["operation_id"],
        "push:luandro/guia-la:fix-42"
    );
    assert_eq!(request["payload"]["effect_id"], intent["effect_id"]);
    let question = request["payload"]["question"].as_str().unwrap();
    assert!(question.ends_with("Send it again?"), "{question}");
    assert!(
        out.contains(&format!("OWNER ASKED: {question}")),
        "the demo prints the question on record:\n{out}"
    );
    // The intent's own event says what the destination answered, and carries no
    // "owner asked" flag.
    let reconciled = run(&db, &["events", "--kind", "intent.reconciled"]);
    assert!(reconciled.status.success());
    let reconciled = text(&reconciled.stdout);
    assert!(
        reconciled.contains("\"answer\":\"not_found\""),
        "{reconciled}"
    );
    assert!(!reconciled.contains("owner_asked"), "{reconciled}");
    let sent = run(&db, &["events", "--kind", "intent.sent"]);
    assert!(text(&sent.stdout).contains("1 events"));

    // Running it again does not plan a second push.
    let again = run(&db, &["demo"]);
    assert!(again.status.success(), "{}", text(&again.stderr));
    assert!(text(&again.stdout).contains("already ran"));
    let intents = run(&db, &["intents", "--json"]);
    assert_eq!(text(&intents.stdout).lines().count(), 1);
}

#[test]
fn a_ledger_with_a_newer_schema_is_refused_with_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let db: PathBuf = dir.path().join("ledger.db");
    assert!(run(&db, &["init"]).status.success());

    let newer = rusqlite::Connection::open(&db).unwrap();
    newer.pragma_update(None, "user_version", 3).unwrap();
    drop(newer);

    let refused = run(&db, &["events"]);
    assert_eq!(refused.status.code(), Some(1));
    let err = text(&refused.stderr);
    assert!(err.contains("SCHEMA_TOO_NEW"), "{err}");
    assert!(err.contains("ledger schema 3 is newer"), "{err}");
    assert_eq!(text(&refused.stdout), "");
}
