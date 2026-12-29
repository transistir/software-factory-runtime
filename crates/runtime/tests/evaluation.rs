//! Part 13 evaluation jobs for the walking skeleton: the builder's smoke run reserves
//! against the fixed evaluation allowance and never against an issue (MR30), and the
//! walk builds only with an entry whose newest smoke run passed.

use ledger::{EventFilter, Ledger};
use policy::Policy;
use runtime::evaluation::{self, Entry, EvaluationError};
use time::{Duration, OffsetDateTime};

const POLICY: &str = include_str!("../../../policy/factory.toml");

fn entry() -> Entry {
    Entry {
        harness: "opencode".into(),
        harness_version: "sha256:aa".into(),
        route: "openrouter".into(),
        model: "z-ai/glm-5.3:free".into(),
        role_version: "sha256:bb".into(),
        canonical_model: None,
    }
}

fn ledger() -> (tempfile::TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    (dir, ledger)
}

/// 2026-12-20 10:00 UTC.
fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1797760800).unwrap()
}

#[test]
fn mr30_smoke_before_any_quota_reading_reserves_against_the_evaluation_allowance() {
    let (_dir, mut ledger) = ledger();
    let policy = Policy::parse(POLICY).unwrap();
    assert_eq!(policy.evaluation.runs_per_day, 20);

    let r = evaluation::reserve(&mut ledger, &policy, "smoke", &entry(), now()).unwrap();
    assert_eq!((r.day.as_str(), r.used, r.allowance), ("2026-12-20", 1, 20));

    // The reservation is the factory's: no issue or task is charged.
    let events = ledger
        .events(EventFilter::kind(evaluation::EVALUATION_RESERVED))
        .unwrap();
    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!((e.issue.as_deref(), e.task.as_deref()), (None, None));
    assert_eq!(e.payload["job"], "smoke");
    assert_eq!(e.payload["reservation"], r.id.to_string());
}

#[test]
fn the_allowance_runs_out_for_the_day_and_comes_back_the_next() {
    let (_dir, mut ledger) = ledger();
    let policy = Policy::parse(&POLICY.replace("runs_per_day = 20", "runs_per_day = 2")).unwrap();
    for _ in 0..2 {
        evaluation::reserve(&mut ledger, &policy, "smoke", &entry(), now()).unwrap();
    }
    let refused = evaluation::reserve(&mut ledger, &policy, "smoke", &entry(), now());
    assert!(
        matches!(refused, Err(EvaluationError::AllowanceUsed { ref day, allowance: 2 }) if day == "2026-12-20"),
        "{refused:?}"
    );
    // A refusal reserves nothing.
    assert_eq!(evaluation::reserved_on(&ledger, "2026-12-20").unwrap(), 2);
    let tomorrow = evaluation::reserve(
        &mut ledger,
        &policy,
        "smoke",
        &entry(),
        now() + Duration::days(1),
    );
    assert_eq!(tomorrow.unwrap().used, 1);
}

#[test]
fn only_the_exact_entry_with_a_passing_newest_smoke_may_build() {
    let (_dir, mut ledger) = ledger();
    let policy = Policy::parse(POLICY).unwrap();
    let e = entry();
    assert!(!evaluation::smoke_passed(&ledger, &e).unwrap());

    let r = evaluation::reserve(&mut ledger, &policy, "smoke", &e, now()).unwrap();
    evaluation::record_smoke(&mut ledger, &policy, &e, &r, true, "passed").unwrap();
    assert!(evaluation::smoke_passed(&ledger, &e).unwrap());

    // A new role version, model or harness binary is a new entry: it needs its own run.
    for changed in [
        Entry {
            role_version: "sha256:cc".into(),
            ..e.clone()
        },
        Entry {
            model: "other/model".into(),
            ..e.clone()
        },
        Entry {
            harness_version: "sha256:dd".into(),
            ..e.clone()
        },
        // The same id pointing at another build of the model.
        Entry {
            canonical_model: Some("vendor/model-1214".into()),
            ..e.clone()
        },
    ] {
        assert!(
            !evaluation::smoke_passed(&ledger, &changed).unwrap(),
            "{changed:?}"
        );
    }

    // The newest run decides: a later failure takes the entry out.
    let r = evaluation::reserve(&mut ledger, &policy, "smoke", &e, now()).unwrap();
    evaluation::record_smoke(&mut ledger, &policy, &e, &r, false, "timed out").unwrap();
    assert!(!evaluation::smoke_passed(&ledger, &e).unwrap());
}

/// An entry whose route names no canonical model keeps the shape it had before there was
/// one, so its earlier smoke runs still count.
#[test]
fn an_entry_without_a_canonical_model_does_not_mention_one() {
    let e = entry();
    assert!(e.to_json().get("canonical_model").is_none());
    let known = Entry {
        canonical_model: Some("vendor/model-1214".into()),
        ..e
    };
    assert_eq!(known.to_json()["canonical_model"], "vendor/model-1214");
}
