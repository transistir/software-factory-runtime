//! Part 17 eligibility fixtures for the walking skeleton: EX3, EX11 to EX17, EX19 to EX21.

use ledger::{Actor, Ledger, NewEvent};
use policy::Policy;
use policy::profile::Profile;
use runtime::eligibility::{self, Failure, Observed, Workflow};
use serde_json::json;

const POLICY: &str = include_str!("../../../policy/factory.toml");
const PROFILE: &str = include_str!("../../../targets/guia-la/profile.toml");
const REPO: &str = "luandro/guia-la";

struct World {
    _dir: tempfile::TempDir,
    ledger: Ledger,
    policy: Policy,
    profile: Profile,
    observed: Observed,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    World {
        _dir: dir,
        ledger,
        policy: Policy::parse(POLICY).unwrap(),
        profile: Profile::parse(PROFILE).unwrap(),
        observed: Observed {
            workflows: vec![Workflow {
                path: ".github/workflows/ci.yml".into(),
                triggers: vec!["pull_request".into(), "push".into()],
                runs_pr_code: true,
            }],
            default_token_read_only: true,
            secret_environments_need_reviewer: true,
            connected_systems: vec!["github-actions".into(), "dependabot".into()],
            builds_fork_with_secrets: vec![],
        },
    }
}

impl World {
    fn record(&mut self, kind: &str, payload: serde_json::Value) {
        self.ledger
            .append(vec![NewEvent::new(kind, Actor::person("luandro"), payload)])
            .unwrap();
    }

    fn confirm_all(&mut self) {
        self.record(
            eligibility::FORK_SETTINGS_CONFIRMED,
            json!({ "repo": REPO }),
        );
        self.record(
            eligibility::CONNECTED_SYSTEMS_CONFIRMED,
            json!({ "repo": REPO, "systems": eligibility::system_names(&self.profile) }),
        );
    }

    fn check(&mut self) -> Vec<Failure> {
        eligibility::check(
            &mut self.ledger,
            &self.policy,
            &self.profile,
            &self.observed,
        )
        .unwrap()
    }
}

fn checks(failures: &[Failure]) -> Vec<&str> {
    failures.iter().map(|f| f.check).collect()
}

/// EX17: confirmed and every other check passes: eligible.
#[test]
fn ex17_confirmed_and_clean_is_eligible() {
    let mut w = world();
    w.confirm_all();
    assert_eq!(w.check(), vec![]);
    let recorded = w
        .ledger
        .events(ledger::EventFilter::kind(eligibility::ELIGIBILITY_CHECKED))
        .unwrap();
    assert_eq!(recorded[0].payload["eligible"], json!(true));
}

#[test]
fn fork_and_system_confirmations_survive_a_new_policy_version() {
    let mut w = world();
    let policy = w.policy.version_label();
    let confirmations = [
        (
            eligibility::FORK_SETTINGS_CONFIRMED,
            json!({ "repo": REPO }),
        ),
        (
            eligibility::CONNECTED_SYSTEMS_CONFIRMED,
            json!({ "repo": REPO, "systems": eligibility::system_names(&w.profile) }),
        ),
    ];
    for (kind, payload) in confirmations {
        let mut event = NewEvent::new(kind, Actor::person("luandro"), payload);
        event.policy_version = policy.clone();
        w.ledger.append(vec![event]).unwrap();
    }
    w.policy.version += 1;
    assert_eq!(w.check(), vec![]);
}

/// EX3: a pull_request_target workflow running PR code makes the repository ineligible.
#[test]
fn ex3_pull_request_target_running_pr_code() {
    let mut w = world();
    w.confirm_all();
    w.observed.workflows.push(Workflow {
        path: ".github/workflows/preview.yml".into(),
        triggers: vec!["pull_request_target".into()],
        runs_pr_code: true,
    });
    let failures = w.check();
    assert_eq!(checks(&failures), ["workflows"]);
    assert!(failures[0].fix.contains("preview.yml"));
}

/// EX11 and EX19: a drift review finds Actions enabled on the fork; ineligible
/// in spite of the confirmation, and eligible again only from the owner's new confirmation.
#[test]
fn ex11_ex19_actions_enabled_until_confirmed_again() {
    let mut w = world();
    w.confirm_all();
    w.record(
        eligibility::FORK_SETTINGS_FAILED,
        json!({ "repo": REPO, "finding": "actions_enabled" }),
    );
    let failures = w.check();
    assert_eq!(checks(&failures), ["fork_settings"]);
    assert!(failures[0].fix.contains("disable GitHub Actions"));
    w.record(
        eligibility::FORK_SETTINGS_CONFIRMED,
        json!({ "repo": REPO }),
    );
    assert_eq!(w.check(), vec![]);
}

/// EX12: a preview service builds pushes to the fork with secrets.
#[test]
fn ex12_service_building_the_fork_with_secrets() {
    let mut w = world();
    w.confirm_all();
    w.observed.builds_fork_with_secrets.push("preview-x".into());
    let failures = w.check();
    assert_eq!(checks(&failures), ["fork_builds"]);
    assert!(failures[0].fix.contains("preview-x"));
}

/// EX14: a drift review finds a webhook on the fork.
#[test]
fn ex14_webhook_on_the_fork() {
    let mut w = world();
    w.confirm_all();
    w.record(
        eligibility::FORK_SETTINGS_FAILED,
        json!({ "repo": REPO, "finding": "connected:ci-hook" }),
    );
    let failures = w.check();
    assert!(
        failures[0].fix.contains("remove ci-hook")
            && failures[0].fix.contains("list it in the profile")
    );
}

/// EX15: the profile lists a service whose config the policy does not protect.
#[test]
fn ex15_unprotected_service_config() {
    let mut w = world();
    w.profile = Profile::parse(&format!(
        "{PROFILE}\n[[systems]]\nname = \"netlify\"\nruns_on = [\"push\"]\nconfig = [\"netlify.toml\"]\n"
    ))
    .unwrap();
    w.confirm_all();
    w.observed.connected_systems.push("netlify".into());
    assert_eq!(checks(&w.check()), ["protected_paths"]);
}

/// EX16 and EX20: a confirmation holds until something relevant changes. Here the profile
/// lists another system, so the next push or PR waits for the owner to confirm again.
#[test]
fn ex16_ex20_a_changed_profile_asks_again() {
    let mut w = world();
    w.confirm_all();
    assert_eq!(w.check(), vec![]);
    w.profile.systems.push(policy::profile::System {
        name: "code-scanning".into(),
        runs_on: vec!["push".into()],
        config: vec![".github/**".into()],
    });
    assert_eq!(checks(&w.check()), ["connected_systems"]);
    w.confirm_all();
    assert_eq!(w.check(), vec![]);
}

/// EX21: a system connected to the repository but not in the profile, or no
/// confirmation of the list.
#[test]
fn ex21_unlisted_connected_system_or_no_list_confirmation() {
    let mut w = world();
    w.record(
        eligibility::FORK_SETTINGS_CONFIRMED,
        json!({ "repo": REPO }),
    );
    assert_eq!(checks(&w.check()), ["connected_systems"]);
    w.confirm_all();
    w.observed.connected_systems.push("vercel".into());
    let failures = w.check();
    assert_eq!(checks(&failures), ["connected_systems"]);
    assert!(failures[0].fix.contains("vercel"));
}

/// EX13: a candidate edits the config of a listed preview service: held until a
/// protected-change grant. The hold itself is tested as EX5 in tests/permit.rs.
#[test]
fn ex13_preview_service_config_is_protected() {
    let policy = Policy::parse(&POLICY.replace(
        "\"apps/app/eas.json\",",
        "\"apps/app/eas.json\", \"vercel.json\",",
    ))
    .unwrap();
    let changed = vec!["vercel.json".to_owned(), "src/a.ts".to_owned()];
    assert_eq!(policy.protected_hits(REPO, &changed), ["vercel.json"]);
}

/// What steers coding agents and hooks in the target is protected, at any depth.
#[test]
fn agent_instructions_are_protected() {
    let policy = Policy::parse(POLICY).unwrap();
    let changed: Vec<String> = [
        "CLAUDE.md",
        "packages/ui/AGENTS.md",
        ".claude/settings.json",
        ".mcp.json",
        "scripts/hooks/pre-push",
    ]
    .map(String::from)
    .to_vec();
    assert_eq!(policy.protected_hits(REPO, &changed), changed);
}

/// The check runs before every effect and on every idle turn; the ledger keeps what changed.
#[test]
fn a_check_is_recorded_when_it_differs_from_the_last_one() {
    let mut w = world();
    w.confirm_all();
    let recorded = |w: &World| {
        let all = ledger::EventFilter::kind(eligibility::ELIGIBILITY_CHECKED);
        let events = w.ledger.events(all).unwrap();
        events
            .iter()
            .map(|e| e.payload["eligible"].as_bool().unwrap())
            .collect::<Vec<_>>()
    };
    for _ in 0..3 {
        assert_eq!(w.check(), vec![]);
    }
    assert_eq!(recorded(&w), [true]);
    w.observed.default_token_read_only = false;
    assert_eq!(checks(&w.check()), ["token"]);
    assert_eq!(checks(&w.check()), ["token"]);
    assert_eq!(recorded(&w), [true, false]);
    w.observed.default_token_read_only = true;
    assert_eq!(w.check(), vec![]);
    assert_eq!(recorded(&w), [true, false, true]);
    w.policy.version += 1;
    assert_eq!(w.check(), vec![]);
    assert_eq!(recorded(&w), [true, false, true, true]);
}
