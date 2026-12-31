//! Part 17 fixtures for the walking skeleton: EX4 and EX5.

use ledger::fake::FakeDestination;
use ledger::{Actor, Bindings, EventFilter, IntentKind, IntentState, Ledger, NewEvent, SendReport};
use policy::Policy;
use policy::profile::Profile;
use runtime::permit::{self, Denied, Live, Proposal};
use serde_json::json;

const POLICY: &str = include_str!("../../../policy/factory.toml");
const PROFILE: &str = include_str!("../../../targets/guia-la/profile.toml");

fn commit(n: u8) -> String {
    format!("{n:040x}")
}

fn proposal(kind: IntentKind, changed: &[&str], grant: &str) -> Proposal {
    Proposal {
        repo: "luandro/guia-la".into(),
        issue: "guia-la#1".into(),
        task: "task-1".into(),
        kind,
        operation_id: format!("{}:guia-la:factory/1:{}", kind.as_str(), commit(1)),
        decided_by: "SK1".into(),
        bindings: Bindings {
            candidate_commit: commit(1),
            base_commit: commit(2),
            spec_hash: "spec-a".into(),
            policy_version: "1".into(),
            grant: grant.into(),
        },
        changed_paths: changed.iter().map(|p| p.to_string()).collect(),
    }
}

fn live() -> Live {
    Live {
        current_decision: Some("SK1".into()),
        candidate_commit: commit(1),
        base_commit: commit(2),
        spec_hash: "spec-a".into(),
        policy_version: "1".into(),
        quota_ok: true,
        fence_ok: true,
        eligible: true,
    }
}

fn setup() -> (tempfile::TempDir, Ledger, Policy) {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    (dir, ledger, Policy::parse(POLICY).unwrap())
}

#[test]
fn clean_push_gets_a_permit_and_is_sent() {
    let (_dir, mut ledger, policy) = setup();
    let p = proposal(IntentKind::CandidatePush, &["apps/app/src/x.ts"], "");
    let intent = permit::issue(&mut ledger, &policy, &p, &live()).unwrap();
    assert_eq!(intent.state, IntentState::Held);
    let fork = FakeDestination::new();
    let report = ledger
        .send(intent.effect_id, &fork, |i| permit::recheck(i, &live()))
        .unwrap();
    assert!(matches!(report, SendReport::Done(_)));
    assert_eq!(fork.send_calls(), 1);
    assert_eq!(
        ledger
            .events(EventFilter::kind(permit::PERMIT_ISSUED))
            .unwrap()
            .len(),
        1
    );
}

/// EX4: the spec hash changes between the permit and the push; the push is denied at
/// the recheck and the fork is never called.
#[test]
fn ex4_spec_hash_change_denies_the_push_at_recheck() {
    let (_dir, mut ledger, policy) = setup();
    let p = proposal(IntentKind::CandidatePush, &["apps/app/src/x.ts"], "");
    let intent = permit::issue(&mut ledger, &policy, &p, &live()).unwrap();
    let changed = Live {
        spec_hash: "spec-b".into(),
        ..live()
    };
    let fork = FakeDestination::new();
    let report = ledger
        .send(intent.effect_id, &fork, |i| permit::recheck(i, &changed))
        .unwrap();
    assert!(matches!(report, SendReport::Held(_)));
    assert_eq!(fork.send_calls(), 0);

    // The gate itself refuses a stale binding, a decision that is no longer current,
    // and a held fence.
    for bad in [
        changed,
        Live {
            current_decision: Some("SK2".into()),
            ..live()
        },
        Live {
            fence_ok: false,
            ..live()
        },
        Live {
            eligible: false,
            ..live()
        },
    ] {
        assert!(matches!(
            permit::issue(&mut ledger, &policy, &p, &bad),
            Err(Denied::Gate(_))
        ));
    }
}

/// EX5: a candidate edits .github/workflows; it is held until a protected-change grant,
/// then goes to the fork only, and the grant is used once.
#[test]
fn ex5_protected_change_held_until_grant_then_fork_only() {
    let (_dir, mut ledger, policy) = setup();
    let edits = [".github/workflows/ci.yml"];
    let push = proposal(IntentKind::CandidatePush, &edits, "grant-1");
    let denied = permit::issue(&mut ledger, &policy, &push, &live()).unwrap_err();
    assert!(
        denied
            .to_string()
            .contains("held until a protected-change grant"),
        "{denied}"
    );

    let mut grant = NewEvent::new(
        permit::GRANT_RECORDED,
        Actor::person("luandro"),
        json!({ "grant": "grant-1", "scope": permit::PROTECTED_CHANGE, "candidate_commit": commit(1) }),
    );
    grant.policy_version = "1".into();
    ledger.append(vec![grant]).unwrap();

    let merge = proposal(IntentKind::Merge, &edits, "grant-1");
    let refused = permit::issue(&mut ledger, &policy, &merge, &live()).unwrap_err();
    assert!(refused.to_string().contains("fork only"), "{refused}");

    permit::issue(&mut ledger, &policy, &push, &live()).expect("granted push to the fork");
    let again = Proposal {
        operation_id: "pr_create:again".into(),
        ..proposal(IntentKind::PrCreate, &edits, "grant-1")
    };
    let used = permit::issue(&mut ledger, &policy, &again, &live()).unwrap_err();
    assert!(
        used.to_string().contains("held until"),
        "single-use grant: {used}"
    );
}

/// EX13: a candidate edits `vercel.json`, the configuration of a preview service the
/// profile lists. It follows the same protected-change flow as EX5: held until a grant,
/// a merge is fork-only, and the grant opens the fork push once.
#[test]
fn ex13_listed_preview_service_config_held_until_grant_then_fork_only() {
    // The profile lists Vercel as a connected preview service with vercel.json config.
    let profile = Profile::parse(&format!(
        "{PROFILE}\n[[systems]]\nname = \"vercel\"\nruns_on = [\"push\", \"pull_request\"]\n\
         config = [\"vercel.json\"]\n"
    ))
    .unwrap();
    assert!(
        profile
            .systems
            .iter()
            .any(|s| s.name == "vercel" && s.config.iter().any(|c| c == "vercel.json")),
        "the preview service and its config are listed"
    );

    // The policy protects that config file, as EX15 requires of every listed system.
    let policy = Policy::parse(&POLICY.replace(
        "\"apps/app/eas.json\",",
        "\"apps/app/eas.json\", \"vercel.json\",",
    ))
    .unwrap();
    let edits = ["vercel.json"];
    let changed = vec!["vercel.json".to_owned()];
    assert_eq!(
        policy.protected_hits("luandro/guia-la", &changed),
        ["vercel.json"]
    );

    let dir = tempfile::tempdir().unwrap();
    let (mut ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();

    let push = proposal(IntentKind::CandidatePush, &edits, "grant-vercel");
    let denied = permit::issue(&mut ledger, &policy, &push, &live()).unwrap_err();
    assert!(
        denied
            .to_string()
            .contains("held until a protected-change grant"),
        "{denied}"
    );

    let mut grant = NewEvent::new(
        permit::GRANT_RECORDED,
        Actor::person("luandro"),
        json!({ "grant": "grant-vercel", "scope": permit::PROTECTED_CHANGE, "candidate_commit": commit(1) }),
    );
    grant.policy_version = "1".into();
    ledger.append(vec![grant]).unwrap();

    // Even with the grant, a protected change is never merged through this gate.
    let merge = proposal(IntentKind::Merge, &edits, "grant-vercel");
    let refused = permit::issue(&mut ledger, &policy, &merge, &live()).unwrap_err();
    assert!(refused.to_string().contains("fork only"), "{refused}");

    permit::issue(&mut ledger, &policy, &push, &live()).expect("granted push to the fork");

    // The grant is single-use: the PR create that follows the push is held again.
    let pr = Proposal {
        operation_id: "pr_create:vercel".into(),
        ..proposal(IntentKind::PrCreate, &edits, "grant-vercel")
    };
    let used = permit::issue(&mut ledger, &policy, &pr, &live()).unwrap_err();
    assert!(
        used.to_string().contains("held until"),
        "single-use grant: {used}"
    );
}
