//! `factory run`, `follow-up`, `work`, `smoke`, `confirm`, `merged` and `replay`: the walking skeleton from the
//! command line. Credentials come from the environment and go only to the broker
//! (`OPENROUTER_API_KEY`, or `OPENCODE_GO_API_KEY` for the strong builder) and the effects
//! (see [`GitHub`]).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use broker::server::Https;
use control_plane::{Config, Outside, WalkError};
use github_app::{App, Credential};
use ledger::{Actor, Ledger, NewEvent};
use policy::profile::Profile;
use policy::{Builder, Policy};
use runtime::eligibility::{self, Observed, Workflow};
use serde_json::json;
use toml::Value;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Confirmation {
    /// GitHub Actions are off on the factory fork and nothing is connected to it.
    Fork,
    /// The complete list of systems connected to the target repository.
    Systems,
}

#[derive(Clone, Copy, Default, clap::ValueEnum)]
pub enum BuilderArg {
    /// The policy's `[build]`.
    #[default]
    Default,
    /// The policy's `[strong_build]`.
    Strong,
}

impl From<BuilderArg> for Builder {
    fn from(arg: BuilderArg) -> Self {
        match arg {
            BuilderArg::Default => Builder::Default,
            BuilderArg::Strong => Builder::Strong,
        }
    }
}

/// The time between two turns of the runner.
const TURN: Duration = Duration::from_secs(600);

struct Loaded {
    ledger: PathBuf,
    policy: Policy,
    profile: Profile,
    config: Config,
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn load(path: &Path, builder: Builder) -> Result<Loaded, String> {
    let doc: toml::Table = toml::from_str(&read(path)?).map_err(|e| e.to_string())?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let s = |k: &str| {
        doc.get(k)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(format!("config: `{k}` is missing"))
    };
    let p = |k: &str| s(k).map(|v| dir.join(v));
    let strings = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let observed = doc
        .get("observed")
        .and_then(Value::as_table)
        .ok_or("config: `[observed]` is missing")?;
    let flag = |k: &str| {
        observed
            .get(k)
            .and_then(Value::as_bool)
            .ok_or(format!("config: `observed.{k}` is missing"))
    };
    let workflows = observed
        .get("workflows")
        .and_then(Value::as_array)
        .map(|ws| {
            ws.iter()
                .filter_map(Value::as_table)
                .map(|w| Workflow {
                    path: w
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    triggers: strings(w.get("triggers")),
                    runs_pr_code: w
                        .get("runs_pr_code")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                })
                .collect()
        })
        .unwrap_or_default();
    let policy = Policy::parse(&read(&p("policy")?)?).map_err(|e| e.to_string())?;
    let profile = Profile::parse(&read(&p("profile")?)?).map_err(|e| e.to_string())?;
    let config = Config {
        label: s("label")?,
        target_url: s("target_url")?,
        fork_url: s("fork_url")?,
        fork_owner: s("fork_owner")?,
        run_dir: p("run_dir")?,
        image: s("image")?,
        opencode: p("opencode")?,
        forwarder: p("forwarder")?,
        toolchain_files: strings(doc.get("toolchain_files")),
        observed: Observed {
            workflows,
            default_token_read_only: flag("default_token_read_only")?,
            secret_environments_need_reviewer: flag("secret_environments_need_reviewer")?,
            connected_systems: strings(observed.get("connected_systems")),
            builds_fork_with_secrets: strings(observed.get("builds_fork_with_secrets")),
        },
        // The factory's own roles, seen from `targets/<name>/` unless the config says otherwise.
        roles_dir: match doc.get("roles").and_then(Value::as_str) {
            Some(roles) => dir.join(roles),
            None => dir.join("../../roles"),
        },
        // Always rootless outside tests.
        require_rootless: true,
        verify_timeout: Duration::from_secs(
            60 * doc
                .get("verify_timeout_minutes")
                .and_then(Value::as_integer)
                .unwrap_or(20) as u64,
        ),
        disk: sandbox_disk(&doc),
        builder,
        free_models: doc
            .get("free_models")
            .and_then(Value::as_str)
            .map(|path| dir.join(path)),
    };
    Ok(Loaded {
        ledger: p("ledger")?,
        policy,
        profile,
        config,
    })
}

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

/// A setting that may be left out. An empty one counts as left out.
fn given(name: &str) -> Option<String> {
    env(name).ok().filter(|v| !v.is_empty())
}

/// What the factory uses GitHub with.
enum GitHub {
    /// Its own account: a GitHub App, `FACTORY_GITHUB_APP_ID` with the file
    /// `FACTORY_GITHUB_APP_KEY_FILE`.
    App(Arc<App>, String),
    /// The owner's: `FACTORY_GITHUB_TOKEN` to read issues, open the PR and comment on it, and
    /// `FACTORY_FORK_TOKEN` to push to the fork.
    Tokens(String, String),
}

impl GitHub {
    fn from_env(owners: &[String]) -> Result<Self, String> {
        let app = (
            given("FACTORY_GITHUB_APP_ID"),
            given("FACTORY_GITHUB_APP_KEY_FILE"),
        );
        let (id, key) = match app {
            (Some(id), Some(key)) => (id, key),
            (None, None) => {
                return Ok(Self::Tokens(
                    env("FACTORY_GITHUB_TOKEN")?,
                    env("FACTORY_FORK_TOKEN")?,
                ));
            }
            _ => {
                return Err(
                    "set both FACTORY_GITHUB_APP_ID and FACTORY_GITHUB_APP_KEY_FILE, or neither"
                        .into(),
                );
            }
        };
        for token in ["FACTORY_GITHUB_TOKEN", "FACTORY_FORK_TOKEN"] {
            if given(token).is_some() {
                return Err(format!(
                    "the factory has its own GitHub account now; remove {token}"
                ));
            }
        }
        let app = App::open(&id, Path::new(&key))?;
        let login = app.login()?;
        no_owner(&login, owners)?;
        Ok(Self::App(Arc::new(app), login))
    }

    /// For the target repository. An App's token cannot push there, and so cannot merge.
    fn target(&self, repo: &str) -> Credential {
        match self {
            Self::App(app, _) => app.on(
                repo,
                json!({
                    "actions": "read", "checks": "read", "contents": "read",
                    "issues": "read", "pull_requests": "write", "statuses": "read",
                }),
            ),
            Self::Tokens(target, _) => target.clone().into(),
        }
    }

    /// For the fork.
    fn fork(&self, url: &str) -> Result<Credential, String> {
        Ok(match self {
            Self::App(app, _) => app.on(on_github(url)?, json!({ "contents": "write" })),
            Self::Tokens(_, fork) => fork.clone().into(),
        })
    }

    fn login(&self) -> Option<String> {
        match self {
            Self::App(_, login) => Some(login.clone()),
            Self::Tokens(..) => None,
        }
    }
}

/// An owner's label starts work and an owner's comment is an order, so the factory's own
/// account must never be one.
fn no_owner(login: &str, owners: &[String]) -> Result<(), String> {
    match owners.iter().any(|o| o.eq_ignore_ascii_case(login)) {
        true => Err(format!(
            "{login} is the factory's own account; take it off the policy's owners"
        )),
        false => Ok(()),
    }
}

/// `owner/name` of a repository's URL on GitHub.
fn on_github(url: &str) -> Result<&str, String> {
    url.strip_prefix("https://github.com/")
        .map(|repo| repo.trim_end_matches('/').trim_end_matches(".git"))
        .filter(|repo| repo.split('/').filter(|part| !part.is_empty()).count() == 2)
        .ok_or(format!(
            "{url} is not https://github.com/<owner>/<name>.git"
        ))
}

/// The key of the chosen builder's provider, and of no other.
fn model_key(l: &Loaded) -> Result<String, String> {
    let build = l
        .policy
        .builder(l.config.builder)
        .ok_or("the policy does not name this builder")?;
    let provider = control_plane::provider::provider(&build.route).map_err(|e| e.to_string())?;
    env(provider.credential_env)
}

fn finish(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("factory: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Opens the ledger and GitHub for a command that works on the target repository.
fn with_github(
    path: &Path,
    builder: BuilderArg,
    work: impl FnOnce(&mut Ledger, &Loaded, &Outside<'_>) -> Result<(), String>,
) -> ExitCode {
    finish((|| {
        let l = load(path, builder.into())?;
        let owners = l
            .policy
            .repos
            .get(&l.profile.repo)
            .map_or(&[][..], |r| &r.owners);
        let owner = owners
            .first()
            .ok_or("the policy names no owner for the repository")?;
        let github = GitHub::from_env(owners)?;
        let target = github.target(&l.profile.repo);
        let fork = github.fork(&l.config.fork_url)?;
        // An App that is not installed on one of them, or lacks a permission there, shows
        // now and not after the build.
        target.token()?;
        fork.token()?;
        let (mut ledger, _) =
            Ledger::init_with_owner(&l.ledger, owner).map_err(|e| e.to_string())?;
        let issues = adapters::github::Api::new(target.clone());
        let rest = effects::github::Api::new(target, github.login());
        let outside = Outside {
            issues: &issues,
            rest: &rest,
            model: Arc::new(Https::default()),
            model_credential: model_key(&l)?,
            push_token: Some(fork),
        };
        work(&mut ledger, &l, &outside)
    })())
}

pub fn run(path: &Path, retry: Option<u64>, builder: BuilderArg) -> ExitCode {
    with_github(path, builder, |ledger, l, outside| {
        let walked = control_plane::walk(ledger, &l.policy, &l.profile, &l.config, outside, retry)
            .map_err(|e| e.to_string())?;
        println!("{walked:?}");
        Ok(())
    })
}

/// How each pull request stands, and how many could not be followed.
fn standing(all: &[control_plane::pass::Stands]) -> (Vec<String>, usize) {
    let mut lines = Vec::new();
    let mut failed = 0;
    for stands in all {
        let number = stands.number;
        match &stands.followed {
            Ok(followed) => lines.push(format!("#{number}: {followed:?}")),
            Err(e) => {
                failed += 1;
                lines.push(format!("#{number}: failed: {e}"));
            }
        }
        for comment in &stands.undelivered {
            lines.push(format!("#{number}: a comment did not arrive: {comment}"));
        }
    }
    (lines, failed)
}

/// Prints how each open pull request of the factory stands. It fails when one could not be
/// followed, after it looked at the others.
pub fn follow_up(path: &Path, builder: BuilderArg) -> ExitCode {
    with_github(path, builder, |ledger, l, outside| {
        let all = control_plane::follow_up(ledger, &l.policy, &l.profile, &l.config, outside)
            .map_err(|e| e.to_string())?;
        let (lines, failed) = standing(&all);
        lines.iter().for_each(|line| println!("{line}"));
        match failed {
            0 => Ok(()),
            n => Err(format!("{n} of {} could not be followed", all.len())),
        }
    })
}

/// The runner's turns. Each opens the ledger and lets go of it, so the owner's own commands
/// work in between, and a changed config or policy counts from the next turn. A turn that
/// fails is printed and the next one tries again.
pub fn work(path: &Path, builder: BuilderArg, once: bool) -> ExitCode {
    let mut before = Vec::new();
    loop {
        let mut said = Vec::new();
        let done = with_github(path, builder, |ledger, l, outside| {
            let turn = control_plane::turn(ledger, &l.policy, &l.profile, &l.config, outside)
                .map_err(|e| e.to_string())?;
            said = standing(&turn.followed).0;
            said.push(match turn.walked {
                Ok(walked) => format!("issues: {walked:?}"),
                Err(WalkError::RetentionExpired(expired)) => format!("issues: waiting. {expired}"),
                Err(e) => format!("issues: failed: {e}"),
            });
            Ok(())
        });
        if said != before {
            said.iter().for_each(|line| println!("{line}"));
            before = said;
        }
        if once {
            return done;
        }
        std::thread::sleep(TURN);
    }
}

pub fn smoke(path: &Path, builder: BuilderArg) -> ExitCode {
    finish((|| {
        let l = load(path, builder.into())?;
        if let Some(build) = l.policy.builder(l.config.builder) {
            build.check_retention().map_err(|e| e.to_string())?;
        }
        let (mut ledger, _) = Ledger::init(&l.ledger).map_err(|e| e.to_string())?;
        // Smoke reads no issue and opens no PR: GitHub is not touched.
        let none = NoGitHub;
        let outside = Outside {
            issues: &none,
            rest: &none,
            model: Arc::new(Https::default()),
            model_credential: model_key(&l)?,
            push_token: None,
        };
        let smoked =
            control_plane::smoke(&mut ledger, &l.policy, &l.profile.repo, &l.config, &outside)
                .map_err(|e| e.to_string())?;
        println!("{smoked:?}");
        match smoked {
            control_plane::Smoked::Passed => Ok(()),
            control_plane::Smoked::Failed(why) | control_plane::Smoked::Waiting(why) => Err(why),
        }
    })())
}

/// Stands in for GitHub where a command must not reach it.
struct NoGitHub;

impl adapters::github::Get for NoGitHub {
    fn get(&self, path: &str) -> Result<serde_json::Value, String> {
        Err(format!("smoke does not read GitHub ({path})"))
    }
}

impl effects::github::Rest for NoGitHub {
    fn get(&self, path: &str) -> Result<(u16, serde_json::Value), String> {
        Err(format!("smoke does not read GitHub ({path})"))
    }

    fn post(&self, path: &str, _: &serde_json::Value) -> Result<(u16, serde_json::Value), String> {
        Err(format!("smoke does not write to GitHub ({path})"))
    }
}

pub fn confirm(path: &Path, what: Confirmation, by: &str, systems: Vec<String>) -> ExitCode {
    finish((|| {
        let l = load(path, Builder::Default)?;
        let repo = l.profile.repo.as_str();
        if !l
            .policy
            .repos
            .get(repo)
            .is_some_and(|r| r.owners.iter().any(|o| o == by))
        {
            return Err(format!("{by} is not an owner of {repo} in the policy"));
        }
        let (kind, payload) = match what {
            Confirmation::Fork => (
                eligibility::FORK_SETTINGS_CONFIRMED,
                json!({ "repo": repo }),
            ),
            Confirmation::Systems if systems.is_empty() => {
                return Err("--systems lists every connected system".into());
            }
            Confirmation::Systems => {
                let mut systems = systems;
                systems.sort();
                systems.dedup();
                let listed = eligibility::system_names(&l.profile);
                if systems != listed {
                    return Err(format!(
                        "the profile lists {}, not {}; correct the profile or the list, so both say what is really connected",
                        listed.join(", "),
                        systems.join(", ")
                    ));
                }
                (
                    eligibility::CONNECTED_SYSTEMS_CONFIRMED,
                    json!({ "repo": repo, "systems": systems }),
                )
            }
        };
        let (mut ledger, _) = Ledger::init(&l.ledger).map_err(|e| e.to_string())?;
        let mut event = NewEvent::new(kind, Actor::person(by), payload);
        event.policy_version = l.policy.version_label();
        ledger.append(vec![event]).map_err(|e| e.to_string())?;
        println!("recorded {kind} for {repo} by {by}");
        Ok(())
    })())
}

pub fn merged(path: &Path, issue: &str, pr: &str) -> ExitCode {
    finish((|| {
        let l = load(path, Builder::Default)?;
        let (mut ledger, _) = Ledger::init(&l.ledger).map_err(|e| e.to_string())?;
        // Reading a public pull request needs no token.
        let rest = match (
            given("FACTORY_GITHUB_TOKEN"),
            given("FACTORY_GITHUB_APP_ID"),
        ) {
            (None, None) => effects::github::Api::public(),
            (Some(token), None) => effects::github::Api::new(token, None),
            (_, Some(_)) => {
                let github = GitHub::from_env(&[])?;
                effects::github::Api::new(github.target(&l.profile.repo), github.login())
            }
        };
        let done =
            control_plane::record_merge(&mut ledger, &l.policy, &rest, &l.profile.repo, issue, pr)
                .map_err(|e| e.to_string())?;
        println!(
            "{}",
            if done {
                "merge recorded"
            } else {
                "not merged yet"
            }
        );
        Ok(())
    })())
}

pub fn replay(path: &Path) -> ExitCode {
    finish((|| {
        let l = load(path, Builder::Default)?;
        let ledger = Ledger::open_readonly(&l.ledger).map_err(|e| e.to_string())?;
        let n = control_plane::replay(&ledger, &l.policy).map_err(|e| e.to_string())?;
        println!("{n} decisions replayed, all match");
        Ok(())
    })())
}

/// Each sandbox run's disk allowance: `disk_gib` in the config, or the factory default.
fn sandbox_disk(doc: &toml::Table) -> u64 {
    doc.get("disk_gib")
        .and_then(Value::as_integer)
        .and_then(|g| u64::try_from(g).ok())
        .map_or(control_plane::DEFAULT_DISK, |g| g << 30)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_factorys_own_account_is_never_an_owner() {
        let owners = ["luandro".to_owned(), "My-Factory[bot]".to_owned()];
        assert!(no_owner("my-factory[bot]", &owners).is_err());
        assert!(no_owner("my-factory[bot]", &owners[..1]).is_ok());
    }

    #[test]
    fn the_fork_is_read_from_its_url() {
        let fork = "factory-fork/guia-la";
        for end in ["", ".git", "/"] {
            assert_eq!(
                on_github(&format!("https://github.com/{fork}{end}")),
                Ok(fork)
            );
        }
        for other in [
            "/srv/fork.git",
            "https://github.com/x",
            "https://example.org/a/b",
        ] {
            assert!(on_github(other).is_err(), "{other}");
        }
    }
}
