//! Part 12 fixtures for the walking skeleton: PO1 and PO2, plus the shipped
//! `policy/factory.toml` and its one build rule.

use policy::{Automation, Builder, Policy, PolicyError, PolicyStore};
use serde_json::json;

const SHIPPED: &str = include_str!("../../../policy/factory.toml");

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
