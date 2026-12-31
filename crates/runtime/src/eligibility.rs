//! Repository eligibility (spec part 17), walking skeleton slice of M0-06. Checked
//! before every push and every PR create or update. A failed check makes the
//! repository ineligible (blocked, not degraded) and says how to fix it.
//!
//! The check reads three things: what the factory observed in the target repository
//! ([`Observed`]; the GitHub reader that fills it comes with the full M0-06), the
//! owner's confirmations in the ledger, and the profile and policy.

use ledger::{Actor, Event, EventFilter, Ledger, LedgerError, NewEvent};
use policy::Policy;
use policy::profile::{Profile, onboard};
use serde_json::json;

/// The owner confirmed the factory fork's settings (Actions off, nothing connected).
pub const FORK_SETTINGS_CONFIRMED: &str = "fork_settings.confirmed";
/// A drift review found something wrong on the fork. Payload: `repo`, `finding`
/// (`actions_enabled` or `connected:<name>`).
pub const FORK_SETTINGS_FAILED: &str = "fork_settings.failed";
/// The owner confirmed the complete list of systems connected to the target repository.
pub const CONNECTED_SYSTEMS_CONFIRMED: &str = "connected_systems.confirmed";
pub const ELIGIBILITY_CHECKED: &str = "eligibility.checked";

/// A workflow in the target repository.
#[derive(Debug, Clone)]
pub struct Workflow {
    pub path: String,
    pub triggers: Vec<String>,
    /// It checks out or runs the PR's code (for example `pull_request_target` with the head ref).
    pub runs_pr_code: bool,
}

/// What the factory read from the target repository.
#[derive(Debug, Clone)]
pub struct Observed {
    pub workflows: Vec<Workflow>,
    pub default_token_read_only: bool,
    pub secret_environments_need_reviewer: bool,
    /// Systems found connected to the target repository (webhooks, apps, deploy keys).
    pub connected_systems: Vec<String>,
    /// Systems that build pushes to the factory fork with secrets.
    pub builds_fork_with_secrets: Vec<String>,
}

/// One failed check and what the person should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub check: &'static str,
    pub fix: String,
}

fn fail(check: &'static str, fix: impl Into<String>) -> Failure {
    Failure {
        check,
        fix: fix.into(),
    }
}

/// The profile's connected systems as a confirmation records them: sorted, each once.
pub fn system_names(profile: &Profile) -> Vec<String> {
    let mut names: Vec<String> = profile.systems.iter().map(|s| s.name.clone()).collect();
    names.sort();
    names.dedup();
    names
}

/// The repository's events of one kind, newest last.
fn of_repo(ledger: &Ledger, kind: &str, repo: &str) -> Result<Vec<Event>, LedgerError> {
    let events = ledger.events(EventFilter::kind(kind))?;
    Ok(events
        .into_iter()
        .filter(|e| e.payload["repo"] == json!(repo))
        .collect())
}

/// Runs every check and returns the failures. No failures means eligible. The result is
/// recorded as `eligibility.checked` when it differs from the repository's last one: nothing
/// reads that event as proof of a check, so whoever needs one calls this.
pub fn check(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    observed: &Observed,
) -> Result<Vec<Failure>, LedgerError> {
    let repo = profile.repo.as_str();
    let mut failures = Vec::new();

    // Fork settings: a confirmation, and no failed review after it. A confirmation does
    // not expire; the owner is asked again when something relevant changed.
    let confirmed = of_repo(ledger, FORK_SETTINGS_CONFIRMED, repo)?
        .last()
        .map(|e| e.sequence);
    let failed = of_repo(ledger, FORK_SETTINGS_FAILED, repo)?
        .into_iter()
        .last();
    match (confirmed, &failed) {
        (_, Some(f)) if confirmed.is_none_or(|seq| f.sequence > seq) => {
            let finding = f.payload["finding"].as_str().unwrap_or_default();
            failures.push(fail(
                "fork_settings",
                match finding.strip_prefix("connected:") {
                    Some(name) => format!(
                        "remove {name} from the factory fork; if it is a build service, connect it to the \
                         target repository and list it in the profile; then confirm the fork settings again"
                    ),
                    None => "disable GitHub Actions on the factory fork, then confirm the fork settings again".into(),
                },
            ));
        }
        (None, _) => failures.push(fail("fork_settings", "confirm the factory fork's settings")),
        _ => {}
    }

    // Connected systems: a confirmation of exactly the list the profile holds now, so a
    // changed profile asks the owner again, and every observed one in the profile.
    match of_repo(ledger, CONNECTED_SYSTEMS_CONFIRMED, repo)?.last() {
        None => failures.push(fail(
            "connected_systems",
            "confirm the systems connected to the repository",
        )),
        Some(e) if e.payload["systems"] != json!(system_names(profile)) => failures.push(fail(
            "connected_systems",
            "the profile's list of connected systems changed since you confirmed it; confirm it again",
        )),
        _ => {}
    }
    for name in &observed.connected_systems {
        if !profile.systems.iter().any(|s| &s.name == name) {
            failures.push(fail(
                "connected_systems",
                format!("{name} is connected to the repository but not in the profile; list it, then confirm the list again"),
            ));
        }
    }
    for name in &observed.builds_fork_with_secrets {
        failures.push(fail(
            "fork_builds",
            format!("{name} builds pushes to the factory fork with secrets; disconnect it from the fork or stop it building forks"),
        ));
    }

    // Workflows and token.
    for w in &observed.workflows {
        if w.runs_pr_code && w.triggers.iter().any(|t| t == "pull_request_target") {
            failures.push(fail(
                "workflows",
                format!("{} runs PR code on pull_request_target with secrets; remove the checkout of the PR head", w.path),
            ));
        }
    }
    if !observed.default_token_read_only {
        failures.push(fail("token", "set the default workflow token to read-only"));
    }
    if !observed.secret_environments_need_reviewer {
        failures.push(fail(
            "environments",
            "require a reviewer on every environment with secrets",
        ));
    }

    // Every system's configuration files are protected in the policy.
    if let Err(e) = onboard(policy, profile.clone()) {
        failures.push(fail(
            "protected_paths",
            format!("{e}; add it to the policy file's protected paths"),
        ));
    }

    let payload = json!({
        "repo": repo,
        "eligible": failures.is_empty(),
        "failures": failures.iter().map(|f| json!({ "check": f.check, "fix": f.fix })).collect::<Vec<_>>(),
    });
    let version = policy.version_label();
    let recorded = of_repo(ledger, ELIGIBILITY_CHECKED, repo)?
        .last()
        .is_some_and(|e| e.payload == payload && e.policy_version == version);
    if !recorded {
        let mut event = NewEvent::new(ELIGIBILITY_CHECKED, Actor::system("eligibility"), payload);
        event.policy_version = version;
        ledger.append(vec![event])?;
    }
    Ok(failures)
}
