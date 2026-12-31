//! Part 12 fixtures for the walking skeleton: PO1 and PO2, plus the shipped
//! `policy/factory.toml` and its one build rule.

use ledger::{Actor, DecisionContext, Ledger, Verdict};
use policy::{Automation, Builder, Policy, PolicyError, PolicyStore, Retention, RetentionExpired};
use serde_json::json;

const SHIPPED: &str = include_str!("../../../policy/factory.toml");
const REPO: &str = "luandro/guia-la";

fn with_version(text: &str, version: u32) -> String {
    let shipped = Policy::parse(text).unwrap().version;
    let line = format!("version = {shipped}\n");
    assert!(text.contains(&line));
    text.replacen(&line, &format!("version = {version}\n"), 1)
}

#[test]
fn shipped_policy_loads_and_sends_the_labelled_issue_to_build() {
    let policy = Policy::parse(SHIPPED).expect("shipped policy is valid");
    assert_eq!(policy.version_label(), policy.version.to_string());
    let labelled = json!({"issue": {"repo": "luandro/guia-la", "labels": ["factory:skeleton"]}});
    let row = policy.decide("build", &labelled).expect("SK1 matches");
    assert_eq!(row.id, "SK1");
    assert_eq!(row.then, json!({"action": "build"}));
    let other_repo = json!({"issue": {"repo": "someone/else", "labels": ["factory:skeleton"]}});
    assert!(policy.decide("build", &other_repo).is_none());
    assert!(
        policy
            .decide(
                "build",
                &json!({"issue": {"repo": "luandro/guia-la", "labels": []}})
            )
            .is_none()
    );
}

/// PO1: a PR sets maintenance to manual; after merge, the next maintenance merge asks
/// a person, even where the owner had granted autopilot.
#[test]
fn po1_maintenance_set_to_manual_asks_a_person() {
    let mut store = PolicyStore::default();
    store.offer(SHIPPED).unwrap();
    let before = store.current().unwrap();
    assert_eq!(
        before.ceiling("luandro/guia-la", "maintenance"),
        Automation::Autopilot
    );
    assert!(!before.merge_asks_person("luandro/guia-la", "maintenance", true));

    let merged = with_version(SHIPPED, 1000)
        .replace("maintenance = \"autopilot\"", "maintenance = \"manual\"");
    assert_eq!(store.offer(&merged), Ok(1000));
    let after = store.current().unwrap();
    assert_eq!(
        after.ceiling("luandro/guia-la", "maintenance"),
        Automation::Manual
    );
    assert!(after.merge_asks_person("luandro/guia-la", "maintenance", true));
}

/// PO2: a version with a router row lacking a fixture is refused, and the old version
/// stays loaded.
#[test]
fn po2_row_without_fixture_is_refused_and_old_version_stays() {
    let mut store = PolicyStore::default();
    let shipped = store.offer(SHIPPED).unwrap();

    let no_fixture_key = with_version(SHIPPED, 1000).replace("fixtures = [\"SK-01\"]\n", "");
    let empty_fixtures =
        with_version(SHIPPED, 1000).replace("fixtures = [\"SK-01\"]", "fixtures = []");
    let blank_fixture =
        with_version(SHIPPED, 1000).replace("fixtures = [\"SK-01\"]", "fixtures = [\" \"]");
    for bad in [no_fixture_key, empty_fixtures, blank_fixture] {
        let refused = store.offer(&bad).unwrap_err();
        assert!(
            matches!(refused, PolicyError::Schema(_) | PolicyError::Rules(_)),
            "{refused}"
        );
        assert_eq!(
            store.current().unwrap().version,
            shipped,
            "old version stays"
        );
    }
}

/// The merge answer the policy gives: an autopilot ceiling with the owner's grant
/// merges without asking; a manual ceiling asks a person.
fn merge_verdict(policy: &Policy, owner_granted: bool) -> Verdict {
    let asks = policy.merge_asks_person(REPO, "maintenance", owner_granted);
    Verdict {
        rule_id: "PO4".to_owned(),
        action: if asks {
            "ask_person".to_owned()
        } else {
            "merge".to_owned()
        },
        reason: format!(
            "maintenance ceiling is {:?}; owner grant = {owner_granted}",
            policy.ceiling(REPO, "maintenance")
        ),
    }
}

/// PO4: a stricter version (maintenance becomes manual) offered mid-task is what the
/// next merge decision uses, while the decision recorded under v1 still names v1.
#[test]
fn po4_next_merge_uses_v2_but_recorded_decision_keeps_v1() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    let mut store = PolicyStore::default();

    // v1: the shipped maintenance ceiling is autopilot.
    let v1 = with_version(SHIPPED, 1);
    assert_eq!(store.offer(&v1), Ok(1));
    let policy_v1 = store.current().unwrap();
    assert_eq!(policy_v1.version_label(), "1");
    assert!(!policy_v1.merge_asks_person(REPO, "maintenance", true));

    let inputs_v1 = json!({
        "decision": "maintenance_merge",
        "repo": REPO,
        "owner_granted": true,
        "policy_version": "1",
    });
    let context_v1 = DecisionContext {
        issue: Some("guia-la#1".to_owned()),
        task: Some("task-po4".to_owned()),
        actor: Actor::rule("PO4"),
        policy_version: policy_v1.version_label(),
    };
    let recorded_v1 = ledger
        .decide(&inputs_v1, |_| merge_verdict(&policy_v1, true), context_v1)
        .unwrap();
    assert_eq!(recorded_v1.action, "merge");
    let event_v1 = ledger.event(recorded_v1.event_id).unwrap().unwrap();
    assert_eq!(event_v1.policy_version, "1");

    // v2: the merged policy sets maintenance to manual.
    let v2 =
        with_version(SHIPPED, 2).replace("maintenance = \"autopilot\"", "maintenance = \"manual\"");
    assert_eq!(store.offer(&v2), Ok(2));
    let policy_v2 = store.current().unwrap();
    assert_eq!(policy_v2.version_label(), "2");
    assert!(policy_v2.merge_asks_person(REPO, "maintenance", true));

    // The next merge decision, on the same task, answers from v2.
    let inputs_v2 = json!({
        "decision": "maintenance_merge",
        "repo": REPO,
        "owner_granted": true,
        "policy_version": "2",
    });
    let context_v2 = DecisionContext {
        issue: Some("guia-la#1".to_owned()),
        task: Some("task-po4".to_owned()),
        actor: Actor::rule("PO4"),
        policy_version: policy_v2.version_label(),
    };
    let recorded_v2 = ledger
        .decide(&inputs_v2, |_| merge_verdict(&policy_v2, true), context_v2)
        .unwrap();
    assert_eq!(recorded_v2.action, "ask_person");
    let event_v2 = ledger.event(recorded_v2.event_id).unwrap().unwrap();
    assert_eq!(event_v2.policy_version, "2");
    assert_ne!(recorded_v1.snapshot_hash, recorded_v2.snapshot_hash);

    // History is not rewritten: the recorded v1 decision and its event still name v1.
    let still_v1 = ledger.event(recorded_v1.event_id).unwrap().unwrap();
    assert_eq!(still_v1.policy_version, "1");
    assert_eq!(still_v1.payload["action"], json!("merge"));
    assert_eq!(
        ledger
            .decision(&recorded_v1.snapshot_hash)
            .unwrap()
            .unwrap()
            .action,
        "merge"
    );
}

/// The strong builder is a second entry beside the default one, never in its place, and a
/// policy without one has none to offer.
#[test]
fn the_strong_builder_is_a_second_entry() {
    let policy = Policy::parse(SHIPPED).unwrap();
    let default = policy.builder(Builder::Default).unwrap();
    assert_eq!(
        (default.route.as_str(), default.model.as_str()),
        ("openrouter", "z-ai/glm-5.3:free")
    );
    let strong = policy.builder(Builder::Strong).unwrap();
    assert_eq!(
        (strong.route.as_str(), strong.model.as_str()),
        ("opencode-go", "deepseek-v4.1-flash")
    );

    let start = SHIPPED.find("[strong_build]").unwrap();
    let end = start + SHIPPED[start..].find("\n\n").unwrap();
    let without = format!("{}{}", &SHIPPED[..start], &SHIPPED[end..]);
    let policy = Policy::parse(&without).unwrap();
    assert!(policy.builder(Builder::Strong).is_none());
    assert!(policy.builder(Builder::Default).is_some());
}

#[test]
fn the_retention_date_belongs_to_the_strong_builder_and_must_be_a_real_day() {
    let policy = Policy::parse(SHIPPED).unwrap();
    assert_eq!(
        policy
            .strong_build
            .unwrap()
            .zero_retention_through
            .unwrap()
            .to_string(),
        "2026-12-31"
    );
    assert!(policy.build.unwrap().zero_retention_through.is_none());
    for invalid in ["2026-02-29", "2026-12-31T00:00:00Z", "2026-1-01"] {
        assert!(Policy::parse(&SHIPPED.replace("2026-12-31", invalid)).is_err());
    }
    let default = SHIPPED.replace(
        "[build]",
        "[build]\nzero_retention_through = \"2026-12-31\"",
    );
    assert!(Policy::parse(&default).is_err());
}

/// The stand-in takes over the day after the agreement ends, never before and never when no
/// day is named, and only the paid route may have one.
#[test]
fn the_strong_builder_has_a_stand_in_from_the_day_after_its_agreement() {
    let strong = Policy::parse(SHIPPED).unwrap().strong_build.unwrap();
    let last_day = strong.zero_retention_through.unwrap();
    let next_day = last_day.next_day().unwrap();

    let before = strong.on(last_day);
    assert_eq!(before.model, "deepseek-v4.1-flash");
    assert_eq!(before.retention(), Retention::Through(Some(last_day)));

    let after = strong.on(next_day);
    assert_eq!(
        (after.route.as_str(), after.model.as_str()),
        ("opencode-go", "glm-5.4")
    );
    assert_eq!(after.retention(), Retention::Listed);
    assert!(RetentionExpired::check(&after.route, after.retention(), next_day).is_ok());
    assert!(after.stand_in().is_none());

    let mut undated = strong.clone();
    undated.zero_retention_through = None;
    let undated = undated.on(next_day);
    assert_eq!(undated.model, "deepseek-v4.1-flash");
    assert_eq!(
        RetentionExpired::check(&undated.route, undated.retention(), next_day),
        Err(RetentionExpired::Missing)
    );
    let mut alone = strong;
    alone.fallback = None;
    let alone = alone.on(next_day);
    assert_eq!(
        RetentionExpired::check(&alone.route, alone.retention(), next_day),
        Err(RetentionExpired::Expired(last_day))
    );

    let line = "fallback = { model = \"glm-5.4\" }\n";
    assert!(SHIPPED.contains(line));
    let plain = SHIPPED.replace(line, "");
    for bad in [
        plain.replace("[build]\n", &format!("[build]\n{line}")),
        SHIPPED.replace("route = \"opencode-go\"", "route = \"openrouter\""),
        SHIPPED.replace(
            "{ model = \"glm-5.4\" }",
            "{ model = \"glm-5.4\", listed = true }",
        ),
        SHIPPED.replace(line, &format!("{line}listed = true\n")),
    ] {
        assert!(Policy::parse(&bad).is_err());
    }
}

/// The source belongs to the default builder on a provider with free models. Without it the
/// policy names one fixed model, as before.
#[test]
fn only_the_default_builder_has_a_source() {
    let policy = Policy::parse(SHIPPED).unwrap();
    let source = policy.build.as_ref().unwrap().source.clone().unwrap();
    assert_eq!(source.name, "free-models");
    assert_eq!(
        (
            source.max_age_minutes,
            source.max_candidates,
            source.min_coding
        ),
        (120, 3, 25)
    );
    assert!(policy.strong_build.unwrap().source.is_none());

    let start = SHIPPED.find("[build.source]\n").unwrap();
    let end = start + SHIPPED[start..].find("\n\n").unwrap();
    let with = |table: &str| format!("{}{table}{}", &SHIPPED[..start], &SHIPPED[end..]);
    let parse = |table: &str| Policy::parse(&with(table));
    assert!(parse("").unwrap().build.unwrap().source.is_none());
    let defaults = parse("[build.source]\nname = \"free-models\"").unwrap();
    assert_eq!(defaults.build.unwrap().source, Some(source));
    for bad in [
        "[build.source]",
        "[build.source]\nname = \"other\"",
        "[build.source]\nname = \"free-models\"\nmax_candidates = 0",
        "[build.source]\nname = \"free-models\"\nmin_coding = -1",
        "[build.source]\nname = \"free-models\"\nurl = \"x\"",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    let strong = with("").replace(
        "[strong_build]",
        "[strong_build]\nsource = { name = \"free-models\" }",
    );
    assert!(Policy::parse(&strong).is_err());
    let paid = SHIPPED.replacen("route = \"openrouter\"", "route = \"opencode-go\"", 1);
    assert!(Policy::parse(&paid).is_err());
}

#[test]
fn refuses_what_the_schema_or_rules_forbid() {
    let cases = [
        // A manual type may never get an autopilot ceiling.
        SHIPPED.replace("feature = \"manual\"", "feature = \"autopilot\""),
        // An unknown dial is a typo, not a new feature.
        SHIPPED.replace("autopilot_diff_limit = 150", "autopilot_diff_limt = 150"),
        // A router the spec does not name.
        SHIPPED.replace("[[routers.build]]", "[[routers.deploy]]"),
        // A condition that does not parse.
        SHIPPED.replace("issue.labels contains", "issue.labels contains contains"),
        // A duplicate row id.
        format!(
            "{SHIPPED}\n[[routers.build]]\nid = \"SK1\"\nwhen = \"true\"\nthen = {{}}\nfixtures = [\"SK-01\"]\n"
        ),
    ];
    for bad in cases {
        assert!(Policy::parse(&bad).is_err(), "should refuse:\n{bad}");
    }
}

#[test]
fn refuses_a_version_that_is_not_newer() {
    let mut store = PolicyStore::default();
    store.offer(&with_version(SHIPPED, 3)).unwrap();
    assert_eq!(
        store.offer(&with_version(SHIPPED, 3)),
        Err(PolicyError::NotNewer {
            offered: 3,
            loaded: 3
        })
    );
    assert_eq!(store.current().unwrap().version, 3);
}

#[test]
fn unlisted_repository_or_type_is_manual() {
    let policy = Policy::parse(SHIPPED).unwrap();
    assert_eq!(
        policy.ceiling("someone/else", "maintenance"),
        Automation::Manual
    );
    assert_eq!(
        policy.ceiling("luandro/guia-la", "something_new"),
        Automation::Manual
    );
}
