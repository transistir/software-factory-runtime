//! One walk of one labelled issue (SK-01).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use adapters::github::{Get, OpenPull, Poll};
use adapters::harness::{self, Attempt, Outcome};
use broker::server::Upstream;
use effects::git::ForkPush;
use effects::github::{OpenPr, Rest, description};
use github_app::Credential;
use ledger::{Actor, Bindings, DecisionContext, IntentKind, Ledger, NewEvent, SendReport};
use policy::profile::Profile;
use policy::{Builder, Policy};
use runtime::eligibility::{self, Observed};
use runtime::evaluation;
use runtime::intake::{self, Outcome as Intake, RawIssue};
use runtime::permit::{self, Live, Proposal};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;
use verifier::runner::{Plan, Report, TestStatus, comparable};
use verifier::{gate, proof, run as vrun};

use crate::base_report;
use crate::selection::{Action, Selection, select};

/// Where things are, for one host.
#[derive(Debug, Clone)]
pub struct Config {
    pub label: String,
    /// A URL `git clone` can read the target from.
    pub target_url: String,
    pub fork_url: String,
    pub fork_owner: String,
    pub run_dir: PathBuf,
    /// The worker's and the verifier's image (Node and pnpm for guia-la).
    pub image: String,
    pub opencode: PathBuf,
    pub forwarder: PathBuf,
    pub toolchain_files: Vec<String>,
    /// What the owner confirmed about the repository's settings (the GitHub reader of
    /// M0-06 fills this later).
    pub observed: Observed,
    pub require_rootless: bool,
    pub verify_timeout: Duration,
    /// The disk each sandbox run may use up; `sandbox::DISK` on a factory host. No run
    /// starts with less than this plus the host's reserve free.
    pub disk: u64,
    /// The factory's own `roles/` directory. Roles are read only from here, never from a
    /// target checkout (MR12).
    pub roles_dir: PathBuf,
    /// Which of the policy's builders to use.
    pub builder: Builder,
    /// The free-model source's report, for a policy with `[build.source]`.
    pub free_models: Option<PathBuf>,
    /// The capacity this host offers all factory runs, already net of what the host keeps.
    /// `None` measures the host with [`sandbox::host`]; tests set a fixed value so they do
    /// not depend on the machine.
    pub offer: Option<ledger::Amount>,
}

#[cfg(test)]
impl Config {
    /// For tests that start no container.
    pub(crate) fn for_tests(run_dir: &Path) -> Self {
        Self {
            label: "factory:skeleton".into(),
            target_url: String::new(),
            fork_url: String::new(),
            fork_owner: "factory-fork".into(),
            run_dir: run_dir.into(),
            image: String::new(),
            opencode: "/nonexistent".into(),
            forwarder: "/nonexistent".into(),
            toolchain_files: vec![],
            observed: Observed {
                workflows: vec![],
                default_token_read_only: true,
                secret_environments_need_reviewer: true,
                connected_systems: vec![],
                builds_fork_with_secrets: vec![],
            },
            require_rootless: false,
            verify_timeout: Duration::from_secs(1),
            disk: 64 << 20,
            roles_dir: run_dir.into(),
            builder: Builder::Default,
            free_models: None,
            // Far more than any run asks for, so unit tests do not depend on the host.
            offer: Some(ledger::Amount {
                cpu_milli: 64_000,
                memory: 256 << 30,
                disk: 1024 << 30,
            }),
        }
    }
}

/// The outside systems, so a test can stand in for each one.
pub struct Outside<'a> {
    pub issues: &'a dyn Get,
    pub rest: &'a dyn Rest,
    pub model: Arc<dyn Upstream>,
    /// The model provider's credential, held by the broker only.
    pub model_credential: String,
    /// What signs in for pushes to the fork, or `None` for a local fork.
    pub push_token: Option<Credential>,
}

/// Why a change was rejected. A pull request is public, and the builder can choose a file's
/// name or what a command prints. So a comment there shows only `public`, the factory's own
/// words, and what came from elsewhere is `detail`, for the ledger and the console.
#[derive(Clone, PartialEq, Eq)]
pub struct Reason {
    pub(crate) public: String,
    detail: Option<String>,
}

impl Reason {
    /// `public` holds nothing but the factory's own words, names and numbers.
    pub(crate) fn new(public: impl Into<String>) -> Self {
        Self {
            public: public.into(),
            detail: None,
        }
    }

    pub(crate) fn with(public: &'static str, detail: impl std::fmt::Display) -> Self {
        Self {
            public: public.into(),
            detail: Some(detail.to_string()),
        }
    }

    /// The same reason, about one of the verifier's trees.
    fn in_tree(mut self, name: &str) -> Self {
        self.public = format!("{name}: {}", self.public);
        self
    }

    pub(crate) fn has_detail(&self) -> bool {
        self.detail.is_some()
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.public)?;
        match &self.detail {
            Some(detail) => write!(f, ": {detail}"),
            None => Ok(()),
        }
    }
}

/// One string, as the ledger and the console show it.
impl std::fmt::Debug for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.to_string(), f)
    }
}

/// Where the walk stopped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Walked {
    NothingNew,
    /// `--retry` was refused; nothing was started.
    NotRetried(String),
    NotRouted(String),
    Ineligible(Vec<String>),
    /// The builder entry has no passing smoke run; `factory smoke` runs one.
    NeedsSmoke(String),
    /// The walk waits without taking the issue in: no free model can build now, or the host
    /// has no room to reserve the whole run. No attempt is counted and no model is called;
    /// the next run tries again.
    Waiting(String),
    /// The base could not be verified before the build.
    BaseFailed(Base, Reason),
    /// The runner has already reported a failure on this base and image, in this run.
    WaitingForBase {
        commit: String,
        run: String,
    },
    BuildFailed(String),
    /// Something outside the change was in the way: no disk, no network, a provider that
    /// refused. The same work may succeed later.
    Unavailable(String),
    /// The model provider refused the key or the account, before any answer. An outage that
    /// only the owner can end, so it does not count as a try.
    Refused(String),
    NoChange,
    Rejected(Reason),
    EffectHeld(String),
    PrOpened {
        issue: String,
        branch: String,
        pr: String,
    },
}

/// The branch tip and local image ID that a walk checks.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Base {
    pub(crate) branch: String,
    pub(crate) commit: String,
    pub(crate) image: String,
}

#[derive(Debug, thiserror::Error)]
pub enum WalkError {
    #[error(transparent)]
    Ledger(#[from] ledger::LedgerError),
    #[error(transparent)]
    RetentionExpired(#[from] policy::RetentionExpired),
    #[error("{0}")]
    Step(String),
}

fn step<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> WalkError + '_ {
    move |e| WalkError::Step(format!("{what}: {e}"))
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, WalkError> {
    let out = adapters::git::command()
        .args([
            "-c",
            "user.name=software factory",
            "-c",
            "user.email=factory@invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(step("git"))?;
    if !out.status.success() {
        return Err(WalkError::Step(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Reads the branch tip and image without cloning a tree or starting a sandbox.
pub(crate) fn current_base(cfg: &Config, profile: &Profile) -> Result<Base, WalkError> {
    let reference = format!("refs/heads/{}", profile.base_branch);
    let out = adapters::git::command()
        .args([
            "ls-remote",
            "--exit-code",
            "--refs",
            "--",
            &cfg.target_url,
            &reference,
        ])
        .output()
        .map_err(step("read base branch"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some((commit, _)) = stdout
        .trim()
        .split_once('\t')
        .filter(|(_, name)| out.status.success() && *name == reference)
    else {
        return Err(WalkError::Step("cannot read the base branch tip".into()));
    };
    Ok(Base {
        branch: profile.base_branch.clone(),
        commit: commit.to_owned(),
        image: sandbox::image_id(&cfg.image).map_err(step("sandbox image"))?,
    })
}

/// The sandbox runs as uid 1000; the run's directories are private to the factory
/// user, so opening a tree inside them to that uid exposes it to no one else.
pub(crate) fn open_to_worker(dir: &Path) -> Result<(), WalkError> {
    let status = Command::new("chmod")
        .args(["-R", "a+rwX"])
        .arg(dir)
        .status()
        .map_err(step("chmod"))?;
    if status.success() {
        Ok(())
    } else {
        Err(WalkError::Step(format!("chmod {} failed", dir.display())))
    }
}

/// Git on the control plane's own Git directory, with `work` as the work tree. The Git
/// directory sits outside everything a sandbox mounts, so its config, hooks, refs and
/// index are out of the worker's reach.
fn repo_git(git_dir: &Path, work: &Path, args: &[&str]) -> Result<String, WalkError> {
    let mut all = vec![
        format!("--git-dir={}", git_dir.display()),
        format!("--work-tree={}", work.display()),
    ];
    all.extend(args.iter().map(|a| a.to_string()));
    git(work, &all.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The tree of `commit`, written fresh into `into` for the verifier, as a repository of
/// its own. Nothing is copied from the worker's checkout. [`furnish`] adds the rest.
fn tree(git_dir: &Path, into: &Path, commit: &str) -> Result<(), WalkError> {
    let index = into.with_extension("index");
    let run = |args: &[&str]| -> Result<(), WalkError> {
        let out = adapters::git::command()
            .arg(format!("--git-dir={}", git_dir.display()))
            .args(args)
            .current_dir(into)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .map_err(step("git"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(WalkError::Step(format!(
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    };
    run(&["read-tree", commit])?;
    let prefix = format!("{}/", into.display());
    run(&["checkout-index", "-a", "-f", &format!("--prefix={prefix}")])?;
    let _ = std::fs::remove_file(&index);
    fresh_repo(into)
}

/// A command run as the worker in a sandbox with no network and no broker: the
/// profile's `install` or `prepare`.
fn worker_spec(
    cfg: &Config,
    run: String,
    workdir: &Path,
    read_only: Vec<(PathBuf, String)>,
    command: &str,
) -> sandbox::Spec {
    sandbox::Spec {
        run,
        image: cfg.image.clone(),
        workdir: workdir.to_owned(),
        broker: None,
        read_only,
        writable: vec![],
        env: vec![("CI".into(), "1".into())],
        command: vec!["sh".into(), "-c".into(), command.to_owned()],
        run_as: sandbox::RunAs::Worker,
        memory: "4g".into(),
        cpus: "2".into(),
        pids: 2048,
        timeout: cfg.verify_timeout,
        disk: cfg.disk,
    }
}

/// `command`, and then what the worker owns in every dependency directory made readable. Under a rootless daemon
/// the worker's files belong to a subordinate uid, and pnpm writes some of its own for
/// their owner only, so the factory user could not copy them.
fn readable_modules(command: &str) -> String {
    format!(
        "{{ {command}\n}} && find . -path '*/node_modules*' -user \"$(id -u)\" ! -type l \
         -exec chmod a+rX {{}} +"
    )
}

/// What a candidate's changed files may add up to. The host copies them several times,
/// outside every sandbox's disk allowance.
const CANDIDATE_BYTES: u64 = 50 << 20;

/// How many trees the verifier makes, each about as large as the checkout
/// with its dependencies: the base, the candidate, the candidate for its new tests alone,
/// and the proof.
const VERIFIER_TREES: u64 = 4;

/// The bytes the files under `dir` take up on disk.
fn disk_used(dir: &Path) -> Result<u64, WalkError> {
    // The worker owns part of the tree and may hide a directory from the factory user. `du`
    // then exits with an error but still prints the sum of the rest.
    let out = Command::new("du")
        .args(["-s", "--block-size=1"])
        .arg(dir)
        .output()
        .map_err(step("du"))?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .and_then(|bytes| bytes.parse().ok())
        .ok_or_else(|| WalkError::Step(format!("du gave no size for {}", dir.display())))
}

/// Why the rest of the walk does not fit on the disk, or `None`. Asked before the build,
/// which costs money: every sandbox run needs [`sandbox::room_to_start`] free when it starts,
/// and the last one starts when all verifier trees exist. Half a tree more covers their Git
/// repositories and what the builder leaves behind.
fn no_room(free: u64, allowance: u64, tree: u64, trees: u64) -> Option<String> {
    let needed = sandbox::room_to_start(allowance)
        .saturating_add(tree.saturating_mul(trees))
        .saturating_add(tree / 2);
    (free < needed).then(|| {
        format!(
            "not enough disk for the whole walk, so nothing was built: {free} bytes free, {needed} needed"
        )
    })
}

/// The size of the changed files that exist, links not followed.
fn size_of(work: &Path, changed: &[String]) -> u64 {
    changed
        .iter()
        .filter_map(|p| std::fs::symlink_metadata(work.join(p)).ok())
        .map(|meta| meta.len())
        .sum()
}

/// The last line a failed command printed, on either stream.
fn last_line(out: &sandbox::Output) -> &str {
    [&out.stderr, &out.stdout]
        .iter()
        .find_map(|s| s.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("no output")
}

/// A command that hit its own limit failed the base check. Errors starting the sandbox
/// still follow the walk's usual outage handling.
fn base_step<T>(
    what: &'static str,
    result: Result<T, sandbox::SandboxError>,
) -> Result<Result<T, Reason>, WalkError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(
            e @ (sandbox::SandboxError::Timeout { .. } | sandbox::SandboxError::DiskFull { .. }),
        ) => Ok(Err(Reason::with(what, e))),
        Err(e) => Err(step(what)(e)),
    }
}

/// Finishes a verifier tree: the profile's `prepare` command, then the dependencies the
/// base installed. `Ok(Err(why))` means the tree could not be prepared.
///
/// `prepare` writes the files a target generates and never commits. For the candidate's
/// tree it runs the candidate's code, and the test runner later starts as root in this
/// tree, so `prepare` gets no more say than a commit has: it runs as the worker, with the
/// dependencies mounted read-only and the tree's repository moved away, and it may leave
/// only files that the commit's own ignore rules cover. The toolchain files, present or
/// absent, are hashed again when the plan runs.
fn furnish(
    cfg: &Config,
    git_dir: &Path,
    deps: &Path,
    into: &Path,
    commit: &str,
    run: &str,
    prepare: Option<&String>,
) -> Result<Result<(), Reason>, WalkError> {
    open_to_worker(into)?;
    let modules = node_modules_dirs(deps)?;
    if let Some(command) = prepare {
        let mut mounts = Vec::new();
        for rel in &modules {
            make_room(into, rel)?;
            std::fs::create_dir(into.join(rel)).map_err(step("node_modules mount"))?;
            mounts.push((deps.join(rel), format!("/work/{}", rel.display())));
        }
        let aside = into.with_extension("git");
        std::fs::rename(into.join(".git"), &aside).map_err(step("tree repo"))?;
        let spec = worker_spec(cfg, format!("{run}-prepare"), into, mounts, command);
        let done = match sandbox::run(&spec, cfg.require_rootless) {
            Ok(done) => done,
            Err(sandbox::SandboxError::Timeout { .. }) => {
                return Ok(Err(Reason::new("prepare timed out")));
            }
            Err(sandbox::SandboxError::DiskFull { .. }) => {
                return Ok(Err(Reason::new("prepare used up its disk allowance")));
            }
            Err(e) => return Err(step("prepare")(e)),
        };
        if done.exit_code != 0 {
            return Ok(Err(Reason::with("prepare failed", last_line(&done))));
        }
        if std::fs::symlink_metadata(into.join(".git")).is_ok() {
            return Ok(Err(Reason::new("prepare created a .git of its own")));
        }
        // Module resolution would prefer a nearer dependency directory to the base's.
        if let Err(why) = only_these_modules(into, into, &modules) {
            return Ok(Err(why));
        }
        // Compared with the commit itself, read from the factory's own Git directory.
        let touched = beyond_commit(git_dir, into, commit)?;
        if !touched.is_empty() {
            return Ok(Err(Reason::with(
                "prepare changed files that are not ignored",
                touched.join(", "),
            )));
        }
        std::fs::rename(&aside, into.join(".git")).map_err(step("tree repo"))?;
    }
    for rel in copy_node_modules(deps, into)? {
        open_to_worker(&into.join(rel))?;
    }
    Ok(Ok(()))
}

/// Refuses anything named `node_modules` under `dir` that the base's install does not have,
/// and any directory that cannot be read, since it could hide one.
fn only_these_modules(root: &Path, dir: &Path, known: &[PathBuf]) -> Result<(), Reason> {
    let show = |p: &Path| p.strip_prefix(root).unwrap_or(p).display().to_string();
    let unreadable = |e| {
        Reason::with(
            "prepare left a directory unreadable",
            format!("{}: {e}", show(dir)),
        )
    };
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let path = entry.path();
        if entry.file_name() == "node_modules" {
            if !known.iter().any(|rel| root.join(rel) == path) {
                return Err(Reason::with(
                    "prepare left dependencies the base does not have",
                    show(&path),
                ));
            }
        } else if entry.file_type().map_err(unreadable)?.is_dir() {
            only_these_modules(root, &path, known)?;
        }
    }
    Ok(())
}

/// Files in `work` that differ from `commit` or are new and not ignored.
fn beyond_commit(git_dir: &Path, work: &Path, commit: &str) -> Result<Vec<String>, WalkError> {
    let index = work.with_extension("index");
    let run = |args: &[&str]| -> Result<Vec<String>, WalkError> {
        let out = adapters::git::command()
            .arg(format!("--git-dir={}", git_dir.display()))
            .arg(format!("--work-tree={}", work.display()))
            .args(args)
            .current_dir(work)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .map_err(step("git"))?;
        if !out.status.success() {
            return Err(WalkError::Step(format!(
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    };
    run(&["read-tree", commit])?;
    let mut paths = run(&[
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        // Git would otherwise run a nested repository's own filters, here on the host.
        "--ignore-submodules=all",
        "--no-renames",
        "--name-only",
        "-z",
        commit,
    ])?;
    paths.extend(run(&["ls-files", "--others", "--exclude-standard", "-z"])?);
    let _ = std::fs::remove_file(&index);
    // Replaced by the base's install in any case.
    paths.retain(|p| !p.split('/').any(|part| part == "node_modules"));
    Ok(paths)
}

/// Makes `tree` a repository of its own, whose one commit holds exactly the files just
/// written. Some suites run git on their own work tree (guia-la's do), and nothing in
/// this repository points back at the factory's Git directory. No global or system
/// config and no hooks, because the files come from the candidate.
fn fresh_repo(tree: &Path) -> Result<(), WalkError> {
    for args in [
        &["init", "-q", "-b", "factory"][..],
        &["add", "-A", "-f"],
        &["commit", "-q", "--no-gpg-sign", "-m", "verifier tree"],
    ] {
        let out = adapters::git::command()
            .args([
                "-c",
                "user.name=software factory",
                "-c",
                "user.email=factory@invalid",
            ])
            .args(args)
            .current_dir(tree)
            .output()
            .map_err(step("git"))?;
        if !out.status.success() {
            return Err(WalkError::Step(format!(
                "verifier tree repo {args:?}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(())
}

/// Every `node_modules` directory under `root`, as relative paths, without following
/// symlinks or looking inside one.
fn node_modules_dirs(root: &Path) -> Result<Vec<PathBuf>, WalkError> {
    fn walk_dir(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), WalkError> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries {
            let entry = entry.map_err(step("read dir"))?;
            let kind = entry.file_type().map_err(step("file type"))?;
            if !kind.is_dir() || entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == "node_modules" {
                let rel = path.strip_prefix(root).map_err(step("node_modules path"))?;
                found.push(rel.to_owned());
            } else {
                walk_dir(root, &path, found)?;
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    walk_dir(root, root, &mut found)?;
    found.sort();
    Ok(found)
}

/// Copies every `node_modules` directory under `from` to the same place under `to`. Used
/// to keep the install made from the base out of the worker's reach, and to give it to
/// each verifier tree.
fn copy_node_modules(from: &Path, to: &Path) -> Result<Vec<PathBuf>, WalkError> {
    let found = node_modules_dirs(from)?;
    for rel in &found {
        make_room(to, rel)?;
        copy_dir(&from.join(rel), &to.join(rel))?;
    }
    Ok(found)
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), WalkError> {
    let status = Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(from)
        .arg(to)
        .status()
        .map_err(step("copy node_modules"))?;
    if status.success() {
        Ok(())
    } else {
        Err(WalkError::Step(format!(
            "copy of {} failed",
            from.display()
        )))
    }
}

/// Gets `to/rel` ready for a copy that must stay inside `to`. A tree written from a
/// commit can hold symlinks, so no part of the path may be one: each missing directory
/// is made here, and whatever the commit put at `rel` itself is removed. A symlink on
/// the way is refused, because following it would write outside the tree.
fn make_room(to: &Path, rel: &Path) -> Result<(), WalkError> {
    let mut at = to.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for (i, part) in parts.iter().enumerate() {
        let std::path::Component::Normal(name) = part else {
            return Err(WalkError::Step(format!("bad path {}", rel.display())));
        };
        at.push(name);
        let last = i + 1 == parts.len();
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(WalkError::Step(format!(
                    "{} is a symlink in the commit, so its dependencies cannot be restored",
                    at.strip_prefix(to).unwrap_or(&at).display()
                )));
            }
            Ok(meta) if last && meta.is_dir() => {
                std::fs::remove_dir_all(&at).map_err(step("node_modules from the commit"))?
            }
            Ok(_) if last => {
                std::fs::remove_file(&at).map_err(step("node_modules from the commit"))?
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(WalkError::Step(format!(
                    "{} is not a directory",
                    at.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if !last {
                    std::fs::create_dir(&at).map_err(step("node_modules dir"))?;
                }
            }
            Err(e) => return Err(step("node_modules dir")(e)),
        }
    }
    Ok(())
}

pub(crate) fn decide(
    ledger: &mut Ledger,
    policy: &Policy,
    issue: Option<&str>,
    inputs: Value,
) -> Result<ledger::Decision, WalkError> {
    let context = DecisionContext {
        issue: issue.map(str::to_owned),
        task: issue.map(|issue| format!("task:{issue}")),
        actor: Actor::rule("skeleton"),
        policy_version: policy.version_label(),
    };
    Ok(ledger.decide(&inputs, |i| crate::rules(policy, i), context)?)
}

/// The builder role's prompt for one work item. The issue's fields are data the role
/// quotes; the role itself comes from the factory's checkout.
fn prompt(role: &policy::role::Role, item: &Value) -> Result<String, WalkError> {
    role.render(&issue_values(item))
        .map_err(step("builder prompt"))
}

/// The issue's fields, as every role that quotes the issue names them.
pub(crate) fn issue_values(item: &Value) -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("repo", item["repo"].as_str().unwrap_or_default().to_owned()),
        ("number", item["external_ref"].to_string()),
        (
            "title",
            item["title"].as_str().unwrap_or_default().to_owned(),
        ),
        ("body", item["body"].as_str().unwrap_or_default().to_owned()),
    ])
}

/// The issue one cycle took in, and where its evidence is.
struct Run {
    issue_key: String,
    name: String,
    dir: PathBuf,
}

/// What a cycle leaves for its caller to finish: the run it started (if any) and the
/// capacity slot it holds (if any). The slot is released on every way out.
struct Progress {
    run: Option<Run>,
    slot: Option<Uuid>,
}

/// One decision cycle. Walks the first new labelled issue as far as it can go, or, with
/// `retry`, the issue of that number again from the start. However it ends, the ledger
/// says where it stopped, and the run directory keeps its evidence without the
/// dependency trees.
pub fn walk(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    retry: Option<u64>,
) -> Result<Walked, WalkError> {
    let owner = policy.repos.get(&profile.repo);
    let owner = owner.and_then(|r| r.owners.first()).cloned();
    walk_for(ledger, policy, profile, cfg, out, retry, owner)
}

/// A walk that `asked` wants, or the factory itself. Only an owner may have an effect with a
/// lost answer closed, so without one such a retry is refused, and only an owner's own issue
/// is taken; see [`owners_issues`].
pub(crate) fn walk_for(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    retry: Option<u64>,
    asked: Option<String>,
) -> Result<Walked, WalkError> {
    let mut state = Progress {
        run: None,
        slot: None,
    };
    let wanted = (retry, asked.as_deref());
    let result = cycle(ledger, policy, profile, cfg, out, wanted, &mut state);
    let Progress { run, slot } = state;

    // First, so a full disk has room again when the ledger is written.
    if let Some(run) = &run
        && run.dir.is_dir()
        && let Err(e) = sandbox::tidy(&run.name, &cfg.image, &run.dir)
    {
        eprintln!("factory: could not tidy {}: {e}", run.dir.display());
    }

    // Every end of a walk gives the slot back, even a wait that took no run in. This is
    // after tidy and before `walk.stopped`, so the ledger order is reserved, released,
    // stopped. A release error is printed; the next reserve cleans the slot up.
    if let Some(id) = slot {
        crate::slots::release(ledger, policy, id, "the run ended");
    }

    if let Some(run) = run {
        let retention_expired = matches!(result, Err(WalkError::RetentionExpired(_)));
        let stopped = match &result {
            Ok(walked) => format!("{walked:?}"),
            Err(e) => format!("error: {e}"),
        };
        let unavailable = match &result {
            Ok(walked) => matches!(walked, Walked::Unavailable(_) | Walked::Refused(_)),
            Err(e) => failed_before_the_build(ledger, &run.name, e)?,
        };
        let refused =
            matches!(result, Ok(Walked::Refused(_))) || (retention_expired && unavailable);
        let base_failed = match &result {
            Ok(Walked::BaseFailed(base, _)) => Some(base),
            _ => None,
        };
        let event = |stopped: &str| {
            let mut event = NewEvent::new(
                "walk.stopped",
                Actor::system("walk"),
                json!({
                    "run": run.name, "result": stopped, "unavailable": unavailable, "refused": refused,
                    "retention_expired": retention_expired, "base_failed": base_failed,
                }),
            );
            event.issue = Some(run.issue_key.clone());
            event.policy_version = policy.version_label();
            vec![event]
        };
        // The ledger refuses text that looks like a credential. The reason may quote a
        // tool's output, so a refusal must not hide how the walk ended.
        if ledger.append(event(&stopped)).is_err() {
            ledger.append(event("not stored; see the run directory"))?;
        }
    }
    result
}

/// Whether a step of the factory's own failed before the model did any work. Later the
/// candidate's code or files can make one fail, by hanging a test run for example, so such a
/// failure is never taken for an outage: that would pay for the same bad change again.
pub(crate) fn failed_before_the_build(
    ledger: &Ledger,
    run: &str,
    error: &WalkError,
) -> Result<bool, WalkError> {
    Ok(
        matches!(error, WalkError::Step(_) | WalkError::RetentionExpired(_))
            && !built(ledger, run)?,
    )
}

/// Whether the ledger holds the end of this run's build, and the model worked in it.
pub(crate) fn built(ledger: &Ledger, run: &str) -> Result<bool, WalkError> {
    Ok(finished_attempt(ledger, run)?.is_some_and(|e| e.payload["unavailable"] != true))
}

pub(crate) fn finished_attempt(
    ledger: &Ledger,
    run: &str,
) -> Result<Option<ledger::Event>, WalkError> {
    Ok(ledger
        .events(ledger::EventFilter::kind("attempt.finished"))?
        .into_iter()
        .rfind(|e| e.payload["run"] == run))
}

/// The fork branch of an issue's nth attempt. Each attempt has its own, so a push of an
/// earlier attempt that lands late can never change what a later one opened.
pub(crate) fn branch_of(number: u64, attempt: usize) -> String {
    match attempt {
        1 => format!("factory/issue-{number}"),
        n => format!("factory/issue-{number}-{n}"),
    }
}

/// Why the issue must not be tried again: an earlier attempt has a pull request that is
/// open or merged, or GitHub cannot say. The destination is read, never assumed, so a
/// lost reply in an earlier attempt cannot lead to a second pull request.
fn earlier_pr(
    rest: &dyn Rest,
    repo: &str,
    owner: &str,
    number: u64,
    attempts: usize,
) -> Option<String> {
    for attempt in 1..=attempts {
        let branch = branch_of(number, attempt);
        let path = format!("/repos/{repo}/pulls?state=all&head={owner}:{branch}&per_page=100");
        let prs = match rest.get(&path) {
            Ok((200, Value::Array(prs))) => prs,
            Ok((status, _)) => return Some(format!("cannot list pull requests: HTTP {status}")),
            Err(e) => return Some(format!("cannot list pull requests: {e}")),
        };
        if let Some(pr) = prs
            .iter()
            .find(|pr| pr["state"] != "closed" || !pr["merged_at"].is_null())
        {
            return Some(format!(
                "attempt {attempt} already has pull request #{}; close it first if you want another attempt",
                pr["number"]
            ));
        }
    }
    None
}

/// What is true now, read from GitHub and the ledger just before an effect: the issue is
/// still open with the owner's label and the text that was built, the target branch still
/// holds the base commit, and the repository is still eligible. `Err` says why the effect
/// must wait.
///
/// The target branch may have moved on since the build: a branch or a pull request changes
/// nothing on it, and what merges is tested again on the newest commit (part 09).
#[allow(clippy::too_many_arguments)]
pub(crate) fn read_live(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    number: u64,
    bindings: &Bindings,
) -> Result<Result<Live, String>, WalkError> {
    let poll = match adapters::github::poll_labelled(out.issues, &profile.repo, &cfg.label) {
        Ok(poll) => poll,
        Err(e) => return Ok(Err(format!("cannot read issue #{number} again: {e}"))),
    };
    let Some(issue) = poll.issues.iter().find(|i| i.number == number) else {
        return Ok(Err(format!(
            "issue #{number} is no longer open with the label {}",
            cfg.label
        )));
    };
    let (repo, base) = (&profile.repo, &profile.base_branch);
    let path = format!("/repos/{repo}/compare/{}...{base}", bindings.base_commit);
    match out.rest.get(&path) {
        Ok((200, body)) if matches!(body["status"].as_str(), Some("identical" | "ahead")) => {}
        Ok((200, _)) => return Ok(Err(format!("{base} no longer holds the base commit"))),
        Ok((status, _)) => return Ok(Err(format!("cannot read {base} again: HTTP {status}"))),
        Err(e) => return Ok(Err(format!("cannot read {base} again: {e}"))),
    }
    let facts = intake::facts(&intake::item(policy, issue));
    let route = crate::rules(policy, &json!({ "stage": "route", "facts": facts }));
    let failures = eligibility::check(ledger, policy, profile, &cfg.observed)?;
    Ok(Ok(Live {
        current_decision: (route.action == "build").then_some(route.rule_id),
        // The two commits are the ones the verifier ran on, in the control plane's own
        // Git directory; the base is also still on the target branch, as read above.
        candidate_commit: bindings.candidate_commit.clone(),
        base_commit: bindings.base_commit.clone(),
        spec_hash: intake::revision(issue),
        policy_version: policy.version_label(),
        // One lane, started by hand: no plan quota (M2-01) and no owner fence (M4) yet. A
        // used-up plan of the strong builder ends the build itself.
        quota_ok: true,
        fence_ok: true,
        eligible: failures.is_empty(),
    }))
}

/// What may be built with nobody watching: the issues an owner wrote. Anybody else can edit
/// their own issue after the owner read and labelled it, and GitHub's REST API does not say
/// whether they did.
fn owners_issues(policy: &Policy, repo: &str, mut poll: Poll) -> Poll {
    let owners = policy.repos.get(repo).map(|r| &r.owners);
    poll.issues.retain(|issue| {
        let own = owners.is_some_and(|all| all.contains(&issue.author));
        if !own {
            eprintln!(
                "factory: passed over issue #{}: its author is not an owner and could edit it after the label; only `factory run` builds it",
                issue.number
            );
        }
        own
    });
    poll
}

/// The open pull requests whose word the factory takes on what they fix. Anybody can open
/// one, so only an owner's counts, or one by somebody GitHub calls an owner, member or
/// collaborator of the repository. The factory's own are left out: its ledger and
/// [`earlier_pr`] handle those.
fn others_pulls(
    policy: &Policy,
    cfg: &Config,
    api: &dyn Get,
    repo: &str,
) -> Result<Vec<OpenPull>, String> {
    let owners = policy.repos.get(repo).map(|r| &r.owners);
    let mut pulls = adapters::github::open_pulls(api, repo)
        .map_err(|e| format!("cannot read open pull requests: {e}"))?;
    pulls.retain(|pr| {
        let trusted = owners.is_some_and(|all| all.contains(&pr.author))
            || matches!(pr.association.as_str(), "OWNER" | "MEMBER" | "COLLABORATOR");
        let own = pr.head_owner.eq_ignore_ascii_case(&cfg.fork_owner)
            && pr.head_branch.starts_with("factory/");
        trusted && !own
    });
    Ok(pulls)
}

/// Why somebody else is already fixing the issue, if one of [`others_pulls`] says so.
fn claimed(pulls: &[OpenPull], repo: &str, number: u64) -> Option<String> {
    pulls
        .iter()
        .find(|pr| adapters::github::closes(&pr.body, repo, number))
        .map(|pr| format!("open pull request #{} says it closes it", pr.number))
}

/// [`claimed`], reading the pull requests now; when they cannot be read, that is why.
fn claimed_now(
    policy: &Policy,
    cfg: &Config,
    api: &dyn Get,
    repo: &str,
    number: u64,
) -> Option<String> {
    match others_pulls(policy, cfg, api, repo) {
        Ok(pulls) => claimed(&pulls, repo, number),
        Err(why) => Some(why),
    }
}

/// Passes over the new issues that somebody is already fixing, saying each once a walk.
fn unclaimed(
    ledger: &Ledger,
    policy: &Policy,
    cfg: &Config,
    api: &dyn Get,
    mut poll: Poll,
    said: &mut BTreeSet<u64>,
) -> Result<Poll, WalkError> {
    let mut new = Vec::new();
    for issue in &poll.issues {
        if intake::attempts(ledger, &intake::dedupe_key(issue))? == 0 {
            new.push((issue.repo.clone(), issue.number));
        }
    }
    let Some((repo, _)) = new.first() else {
        return Ok(poll);
    };
    let pulls = others_pulls(policy, cfg, api, repo).map_err(step("poll"))?;
    for (repo, number) in &new {
        if let Some(why) = claimed(&pulls, repo, *number) {
            if said.insert(*number) {
                eprintln!("factory: passed over issue #{number}: {why}");
            }
            poll.issues.retain(|i| i.number != *number);
        }
    }
    Ok(poll)
}

/// Why a build is not worth verifying, read right after it: the issue was closed or lost its
/// label, or, before a first pull request, somebody else's now says it closes it. The check
/// before the push stays.
pub(crate) fn overtaken(
    policy: &Policy,
    cfg: &Config,
    out: &Outside<'_>,
    repo: &str,
    number: u64,
    first: bool,
) -> Option<String> {
    match adapters::github::poll_labelled(out.issues, repo, &cfg.label) {
        Ok(poll) if poll.issues.iter().any(|i| i.number == number) => {}
        Ok(_) => {
            return Some(format!(
                "issue #{number} is no longer open with the label {}",
                cfg.label
            ));
        }
        Err(e) => return Some(format!("cannot read issue #{number} again: {e}")),
    }
    // A follow-up round works on the factory's pull request, which is open already.
    if !first {
        return None;
    }
    claimed_now(policy, cfg, out.issues, repo, number)
}

/// The issue this cycle would take in; only reads. Without `retry`, which asks for one
/// issue, one that no free model may see is passed over for the next new one, and is the
/// answer only when no other is left.
fn next_issue<'a>(
    ledger: &Ledger,
    poll: &'a Poll,
    retry: Option<u64>,
) -> Result<Option<&'a RawIssue>, WalkError> {
    if let Some(number) = retry {
        return Ok(poll.issues.iter().find(|i| i.number == number));
    }
    let mut held: Vec<&RawIssue> = Vec::new();
    for issue in &poll.issues {
        if intake::attempts(ledger, &intake::dedupe_key(issue))? != 0 {
            continue;
        }
        if crate::selection::security(issue) == Some(false) {
            for held in held {
                eprintln!(
                    "factory: passed over issue #{}: security work, or its labels could not be read",
                    held.number
                );
            }
            return Ok(Some(issue));
        }
        held.push(issue);
    }
    Ok(held.first().copied())
}

/// The test files the proof run needs: those that hold one of the new tests.
fn proof_files(test_files: &[String], repro: &[String]) -> Vec<String> {
    test_files
        .iter()
        .filter(|f| repro.iter().any(|id| id.starts_with(&format!("{f}::"))))
        .cloned()
        .collect()
}

/// Whether every new test passes when only the new tests' files run on the candidate.
fn pass_alone(plan: &Plan, alone: Option<&Report>, repro: &[String]) -> bool {
    alone.is_some_and(|report| {
        comparable(plan, report).is_ok()
            && repro
                .iter()
                .all(|id| report.tests.get(id) == Some(&TestStatus::Passed))
    })
}

/// Runs one of the verifier's suites, and records when it started and ended: how long each
/// takes is part of the run's evidence.
fn timed<T>(
    ledger: &mut Ledger,
    issue_key: &str,
    run: &str,
    tree: &str,
    suite: impl FnOnce() -> T,
) -> Result<T, WalkError> {
    let note = |ledger: &mut Ledger, kind: &str, payload: Value| {
        let mut event = NewEvent::new(kind, Actor::system("walk"), payload);
        event.issue = Some(issue_key.to_owned());
        ledger.append(vec![event]).map(drop)
    };
    note(ledger, "suite.started", json!({ "run": run, "tree": tree }))?;
    let began = std::time::Instant::now();
    let ran = suite();
    let seconds = began.elapsed().as_secs();
    note(
        ledger,
        "suite.finished",
        json!({ "run": run, "tree": tree, "seconds": seconds }),
    )?;
    Ok(ran)
}

/// Whether a changed file is a test the runner collects.
fn is_test(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    ["ts", "tsx", "js", "jsx", "mts", "mjs"].iter().any(|ext| {
        name.ends_with(&format!(".test.{ext}")) || name.ends_with(&format!(".spec.{ext}"))
    })
}

/// Commits what is staged and returns the number of commits. The tests the change adds or
/// edits come first, in a commit of their own, so a reviewer can see them fail there: the
/// proof runs those same files without the fix. A change of tests only, or of none, is one
/// commit.
fn commit_tests_first(
    git_dir: &Path,
    checkout: &Path,
    number: u64,
    what: &str,
) -> Result<usize, WalkError> {
    // Read from the index, so a file that Git finds unchanged after all is not asked for.
    // With the status before each name, because `git` trims what Git printed.
    let staged = || -> Result<Vec<(String, String)>, WalkError> {
        let args = [
            "diff",
            "--cached",
            "--name-status",
            "--no-renames",
            "-z",
            "HEAD",
        ];
        let out = repo_git(git_dir, checkout, &args)?;
        let mut parts = out.split('\0').map(str::to_owned);
        Ok(std::iter::from_fn(|| Some((parts.next()?, parts.next()?))).collect())
    };
    let all = staged()?;
    let tests: Vec<&str> = all
        .iter()
        .filter(|(status, path)| status != "D" && is_test(path))
        .map(|(_, path)| path.as_str())
        .collect();
    let mut commits = 0;
    if !tests.is_empty() && all.len() > tests.len() {
        let message = format!("Test for #{number}, before the change (software factory)");
        // Literal, because a route file such as `[id].test.ts` is a pattern to Git.
        let mut args = vec!["--literal-pathspecs", "commit", "-q", "--no-verify"];
        args.extend(["-m", &message, "--only", "--"]);
        args.extend(&tests);
        repo_git(git_dir, checkout, &args)?;
        commits += 1;
        // A test in place of a file of the same name as its directory took that file along.
        if staged()?.is_empty() {
            return Ok(commits);
        }
    }
    repo_git(
        git_dir,
        checkout,
        &["commit", "-q", "--no-verify", "-m", what],
    )?;
    Ok(commits + 1)
}

/// Turns a checkout of `base` into `commit`: writes the files that differ, opens them to
/// the worker, and moves `HEAD`. The other files stay as the install left them.
fn lay_over(git_dir: &Path, checkout: &Path, base: &str, commit: &str) -> Result<(), WalkError> {
    repo_git(git_dir, checkout, &["checkout", "-q", "--detach", commit])?;
    let differ = repo_git(
        git_dir,
        checkout,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=d",
            "-z",
            base,
            commit,
        ],
    )?;
    for path in differ.split('\0').filter(|p| !p.is_empty()) {
        let file = checkout.join(path);
        // Nothing to open behind a link, and chmod would follow it.
        if std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
            open_to_worker(&file)?;
        }
        // The checkout may have made these, and then only the factory user can write them.
        let mut dir = file.parent();
        while let Some(at) = dir.filter(|d| *d != checkout && d.starts_with(checkout)) {
            match std::fs::set_permissions(at, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            {
                // The worker's own directory, which it can write anyway.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
                done => done.map_err(step("open directory"))?,
            }
            dir = at.parent();
        }
    }
    Ok(())
}

/// One attempt's work: what to build, with which entry, and where.
pub(crate) struct Job<'a> {
    pub policy: &'a Policy,
    pub profile: &'a Profile,
    pub cfg: &'a Config,
    pub out: &'a Outside<'a>,
    pub build: &'a policy::Build,
    pub role: &'a policy::role::Role,
    pub entry: &'a evaluation::Entry,
    pub item: &'a Value,
    pub issue_key: &'a str,
    pub run: &'a str,
    pub run_dir: &'a Path,
    /// What the model is asked to do.
    pub prompt: String,
    /// The candidate to go on from, or `None` to start from the target's branch.
    pub earlier: Option<&'a Earlier>,
}

/// A candidate the verifier accepted before, which a follow-up round goes on from.
#[derive(Debug, Clone)]
pub(crate) struct Earlier {
    pub commit: String,
    /// The commit it was built and verified on.
    pub base: String,
    /// The control plane's own Git directory that holds both.
    pub git_dir: PathBuf,
}

/// The file in which a follow-up's builder answers the findings, and where the control
/// plane keeps it, in the run directory.
const ANSWERS_IN: &str = "factory-answers.json";
pub(crate) const ANSWERS: &str = "answers.json";

/// A change the verifier accepted (G2 and G1), committed in the control plane's own Git
/// directory. Nothing has been sent yet.
pub(crate) struct Candidate {
    pub commit: String,
    pub base: String,
    pub git_dir: PathBuf,
    /// Every file that differs from the base.
    pub changed: Vec<String>,
    pub gate: gate::Gate,
    pub proof: proof::Proof,
}

/// Builds the work item in a sandbox and puts the result through the independent verifier.
/// `Ok(Err(..))` says where it stopped short of an accepted candidate.
pub(crate) fn build_and_verify(
    ledger: &mut Ledger,
    job: &Job<'_>,
) -> Result<Result<Candidate, Walked>, WalkError> {
    let Job {
        policy,
        profile,
        cfg,
        out,
        build,
        role,
        entry,
        item,
        earlier,
        ..
    } = *job;
    build.check_retention()?;
    let repo = profile.repo.as_str();
    let number = item["external_ref"].as_u64().unwrap_or_default();
    let (issue_key, run) = (job.issue_key.to_owned(), job.run.to_owned());
    let run_dir = job.run_dir.to_path_buf();

    // The run's own checkout of the base.
    std::fs::create_dir_all(&run_dir).map_err(step("run dir"))?;
    std::fs::set_permissions(
        &cfg.run_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .map_err(step("run dir mode"))?;
    let checkout = run_dir.join("checkout");
    // The Git directory lives beside the checkout, never inside it: the worker gets the
    // checkout read-write, and the control plane later commits and pushes from this
    // directory with the fork token.
    let git_dir = run_dir.join("git");
    let separate = format!("--separate-git-dir={}", git_dir.display());
    git(
        &run_dir,
        &[
            "clone",
            "-q",
            &separate,
            "--branch",
            &profile.base_branch,
            &cfg.target_url,
            "checkout",
        ],
    )?;
    // Not even a pointer to the Git directory stays in the worker's view.
    std::fs::remove_file(checkout.join(".git")).map_err(step("git dir pointer"))?;
    if let Some(earlier) = earlier {
        // Both commits come from the factory's own earlier run, never from the fork. The
        // work starts on the base, so that its dependencies are installed from it.
        let from = earlier.git_dir.display().to_string();
        repo_git(&git_dir, &checkout, &["fetch", "-q", &from, "HEAD"])?;
        let fetched = repo_git(&git_dir, &checkout, &["rev-parse", "FETCH_HEAD"])?;
        if fetched != earlier.commit {
            return Err(WalkError::Step(format!(
                "{from} holds {fetched}, not the candidate {}",
                earlier.commit
            )));
        }
        repo_git(
            &git_dir,
            &checkout,
            &["checkout", "-q", "--detach", &earlier.base],
        )?;
    }
    let base = repo_git(&git_dir, &checkout, &["rev-parse", "HEAD"])?;
    let pinned = Config {
        image: sandbox::image_id(&cfg.image).map_err(step("sandbox image"))?,
        ..cfg.clone()
    };
    let cfg = &pinned;
    let base_failed = |why: Reason| {
        Walked::BaseFailed(
            Base {
                branch: profile.base_branch.clone(),
                commit: base.clone(),
                image: cfg.image.clone(),
            },
            why.in_tree("base"),
        )
    };
    open_to_worker(&checkout)?;
    let plan = match Plan::pin(
        &profile.commands["test"],
        &cfg.toolchain_files
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        &checkout,
    ) {
        Ok(plan) => plan,
        Err(e) => {
            return Ok(Err(base_failed(Reason::with(
                "could not pin the test plan",
                e,
            ))));
        }
    };
    // Both run the base's code only: the worker has not started yet.
    for what in ["install", "prepare"] {
        let Some(command) = profile.commands.get(what) else {
            continue;
        };
        let command = readable_modules(command);
        let spec = worker_spec(cfg, format!("{run}-{what}"), &checkout, vec![], &command);
        let result = sandbox::run(&spec, cfg.require_rootless);
        let done = match base_step(what, result)? {
            Ok(done) => done,
            Err(why) => return Ok(Err(base_failed(why))),
        };
        if done.exit_code != 0 {
            return Ok(Err(base_failed(Reason::with(what, last_line(&done)))));
        }
    }

    // The dependencies the base installed, kept where the worker cannot reach them. The
    // verifier runs with these, never with the worker's node_modules.
    let deps = run_dir.join("deps");
    std::fs::create_dir_all(&deps).map_err(step("deps dir"))?;
    copy_node_modules(&checkout, &deps)?;

    // Check before making verifier trees, which are copied by the host.
    let free = sandbox::free_disk(&run_dir).map_err(step("free disk"))?;
    let tree_bytes = disk_used(&checkout)?;
    if let Some(why) = no_room(free, cfg.disk, tree_bytes, VERIFIER_TREES) {
        return Ok(Err(Walked::Unavailable(why)));
    }

    let base_tree = run_dir.join("v-base");
    let go = |dir: &Path, name: &str| {
        vrun::run_plan(
            &plan,
            dir,
            &format!("{run}-{name}"),
            &cfg.image,
            cfg.verify_timeout,
            cfg.require_rootless,
            cfg.disk,
        )
    };
    // Check the base before paying for a build. Keep its report for the verifier's gate. A
    // recent GREEN report of the same base, image and commands is that check already.
    let report_key = base_report::key(cfg, profile, &plan, &base);
    let reused = base_report::reuse(
        ledger,
        &cfg.run_dir,
        repo,
        &report_key,
        &plan,
        OffsetDateTime::now_utc(),
    )?;
    let base_reused = reused.is_some();
    let on_base = match reused {
        Some(kept) => {
            let mut event = NewEvent::new(
                "base.reused",
                Actor::system("walk"),
                json!({ "run": run, "from": kept.from, "commit": base }),
            );
            event.issue = Some(issue_key.clone());
            ledger.append(vec![event])?;
            // Install and prepare may have crossed midnight.
            build.check_retention()?;
            Some(kept.report)
        }
        None => {
            std::fs::create_dir_all(&base_tree).map_err(step("verifier tree"))?;
            tree(&git_dir, &base_tree, &base)?;
            if let Err(why) = furnish(
                cfg,
                &git_dir,
                &deps,
                &base_tree,
                &base,
                &format!("{run}-base"),
                profile.commands.get("prepare"),
            )? {
                return Ok(Err(base_failed(why)));
            }
            // Install and prepare may have crossed midnight.
            build.check_retention()?;
            let ran = timed(ledger, &issue_key, &run, "base", || {
                go(&base_tree, "verify-base")
            })?;
            match base_step("test", ran)? {
                Ok(report) => report,
                Err(why) => return Ok(Err(base_failed(why))),
            }
        }
    };
    match gate::suite(&plan, on_base.as_ref()) {
        gate::Gate::Green => {}
        gate::Gate::Red(reasons) => {
            return Ok(Err(base_failed(Reason::with(
                "test failed",
                reasons.join("\n"),
            ))));
        }
        gate::Gate::Misconfigured(why) => {
            return Ok(Err(base_failed(Reason::with(
                "test could not be verified",
                why,
            ))));
        }
    }
    if !base_reused && let Some(report) = &on_base {
        base_report::keep(ledger, &cfg.run_dir, repo, &report_key, &run, &plan, report)?;
    }
    crate::pass::midwalk::look(ledger, job);
    let free = sandbox::free_disk(&run_dir).map_err(step("free disk"))?;
    if let Some(why) = no_room(free, cfg.disk, tree_bytes, VERIFIER_TREES - 1) {
        return Ok(Err(Walked::Unavailable(why)));
    }

    // Only now the earlier candidate's files: nothing of it ran while the dependencies the
    // verifier uses were installed.
    let parent = match earlier {
        Some(earlier) => {
            // The install and `prepare` ran as the worker, whose directories the factory
            // user cannot write under a rootless daemon.
            let spec = worker_spec(
                cfg,
                format!("{run}-open"),
                &checkout,
                vec![],
                "find . -name node_modules -prune -o -type d -user \"$(id -u)\" -exec chmod a+rwx {} +",
            );
            let done = sandbox::run(&spec, cfg.require_rootless).map_err(step("open"))?;
            if done.exit_code != 0 {
                return Ok(Err(Walked::BuildFailed(format!(
                    "could not open the worker's directories: {}",
                    last_line(&done)
                ))));
            }
            lay_over(&git_dir, &checkout, &base, &earlier.commit)?;
            earlier.commit.clone()
        }
        None => base.clone(),
    };

    // The build, in a sandbox that reaches the model only through this run's broker.
    let (socket, refusals, metered) =
        crate::smoke::start_broker(&run_dir, &run, &policy.repos[repo].data_class, build, out)?;
    let attempt = Attempt {
        run: run.clone(),
        image: cfg.image.clone(),
        workdir: checkout.clone(),
        broker_socket: socket,
        forwarder: cfg.forwarder.clone(),
        opencode: cfg.opencode.clone(),
        scratch: run_dir.clone(),
        route: build.route.clone(),
        model: build.model.clone(),
        prompt: job.prompt.clone(),
        timeout: Duration::from_secs(u64::from(build.timeout_minutes) * 60),
        disk: cfg.disk,
    };
    let began = std::time::Instant::now();
    let ran = harness::run(&attempt, cfg.require_rootless).map_err(step("build"));
    let usage = metered.usage();
    // A failure around the build is recorded like one in it once the model has worked, so it
    // is not taken for an outage.
    let ran = match ran {
        Err(e) if !usage.answered() && usage.retention_expired.is_none() => return Err(e),
        ran => ran,
    };
    let transcript = run_dir.join(harness::TRANSCRIPT);
    // The harness's own words stay in the transcript: they are the worker's claim, and
    // the ledger would refuse the whole event if they looked like a credential.
    let (ended, exit_code) = match &ran {
        _ if usage.retention_expired.is_some() => ("retention_expired", None),
        Ok(Outcome::Finished { .. }) => ("finished", Some(0)),
        Ok(Outcome::Failed { exit_code, .. }) => ("failed", Some(*exit_code)),
        Ok(Outcome::TimedOut) => ("timed_out", None),
        Ok(Outcome::DiskFull) => ("disk_full", None),
        Err(_) => ("error", None),
    };
    let refused = std::mem::take(&mut *refusals.0.lock().unwrap());
    let mut attempt_event = NewEvent::new(
        "attempt.finished",
        Actor::model(format!("opencode/{}", build.model)),
        json!({
            "run": run, "outcome": ended, "exit_code": exit_code, "egress_refused": refused,
            "seconds": began.elapsed().as_secs(), "usage": usage,
            // For a process that dies before it can record how the walk or the round ended.
            "unavailable": usage.outage() || usage.refused()
                || (usage.retention_expired.is_some() && !usage.answered()),
            "refused": usage.refused(),
            "transcript": transcript.display().to_string(),
            "role": { "name": role.name, "version": role.version },
            "entry": entry.to_json(),
        }),
    );
    attempt_event.issue = Some(issue_key.clone());
    attempt_event.policy_version = policy.version_label();
    ledger.append(vec![attempt_event])?;
    if let Some(expired) = usage.retention_expired {
        return Err(expired.into());
    }
    let outcome = ran?;
    crate::pass::midwalk::look(ledger, job);
    // The provider's answers say whose failure it is, never the worker's own words.
    if !matches!(outcome, Outcome::Finished { .. }) && metered.usage().outage() {
        return Ok(Err(Walked::Unavailable(format!(
            "the model provider did not answer; transcript: {}",
            transcript.display()
        ))));
    }
    if !matches!(outcome, Outcome::Finished { .. }) && metered.usage().refused() {
        return Ok(Err(refused_key(&metered.usage())));
    }
    if let Outcome::Failed { detail, .. } = &outcome {
        return Ok(Err(Walked::BuildFailed(format!(
            "{detail}; transcript: {}",
            transcript.display()
        ))));
    }
    if matches!(outcome, Outcome::TimedOut | Outcome::DiskFull) {
        return Ok(Err(Walked::BuildFailed(format!(
            "{ended}; transcript: {}",
            transcript.display()
        ))));
    }

    // A file the worker made for its owner only would stop the host's Git, so the worker's
    // own user opens what it owns, as after the install.
    let spec = worker_spec(
        cfg,
        format!("{run}-readable"),
        &checkout,
        vec![],
        "find . -user \"$(id -u)\" ! -type l -exec chmod a+rX {} +",
    );
    let done = sandbox::run(&spec, cfg.require_rootless).map_err(step("readable"))?;
    if done.exit_code != 0 {
        return Ok(Err(Walked::BuildFailed(format!(
            "could not make the worker's files readable: {}",
            last_line(&done)
        ))));
    }

    // Out of the checkout before anything looks at what changed. A rename follows no link.
    if earlier.is_some() {
        match std::fs::rename(checkout.join(ANSWERS_IN), run_dir.join(ANSWERS)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(step("answers")(e)),
        }
    }

    // The candidate: what changed, committed by the control plane.
    let changed = harness::changed_paths(&git_dir, &checkout).map_err(step("changed paths"))?;
    let changed: Vec<String> = changed
        .into_iter()
        .filter(|p| !p.starts_with("node_modules/") && !p.contains("/node_modules/"))
        .collect();
    if changed.is_empty() {
        // A harness that gives up on its provider may still end as if it had finished.
        if metered.usage().outage() {
            return Ok(Err(Walked::Unavailable(
                "the model provider did not answer, and nothing was changed".into(),
            )));
        }
        if metered.usage().refused() {
            return Ok(Err(refused_key(&metered.usage())));
        }
        return Ok(Err(Walked::NoChange));
    }
    // Verification takes many minutes; what would hold the push anyway stops it here.
    if let Some(why) = overtaken(policy, cfg, out, repo, number, earlier.is_none()) {
        return Ok(Err(Walked::EffectHeld(format!("push: {why}"))));
    }
    // A nested repository (Git reports it with a trailing slash) would be committed as a
    // link to a commit nobody can review, and Git runs its configuration when it looks in.
    if let Some(nested) = changed.iter().find(|p| p.ends_with('/')) {
        return Ok(Err(Walked::Rejected(Reason::with(
            "the candidate holds a Git repository of its own",
            nested,
        ))));
    }
    let size = size_of(&checkout, &changed);
    if size > CANDIDATE_BYTES {
        return Ok(Err(Walked::Rejected(Reason::new(format!(
            "the changed files add up to {size} bytes; the limit is {CANDIDATE_BYTES}"
        )))));
    }
    let mut add = vec!["add", "--"];
    add.extend(changed.iter().map(String::as_str));
    repo_git(&git_dir, &checkout, &add)?;
    let what = match earlier {
        None => format!("Fix #{number} (software factory, walking skeleton)"),
        Some(_) => format!("Follow up on #{number} (software factory)"),
    };
    let commits = commit_tests_first(&git_dir, &checkout, number, &what)?;
    let candidate = repo_git(&git_dir, &checkout, &["rev-parse", "HEAD"])?;
    if repo_git(&git_dir, &checkout, &["ls-tree", "-r", &candidate])?
        .lines()
        .any(|entry| entry.starts_with("160000 "))
    {
        return Ok(Err(Walked::Rejected(Reason::new(
            "the candidate holds a link to another Git repository",
        ))));
    }
    // The permit checks protected paths against everything that differs from the base, read
    // from the commit itself, and the commits must sit right on the one the work began with.
    let on = repo_git(
        &git_dir,
        &checkout,
        &["rev-parse", &format!("{candidate}~{commits}")],
    )?;
    if on != parent {
        return Err(WalkError::Step(format!(
            "candidate {candidate} is not {commits} commits on {parent}"
        )));
    }
    let changed: Vec<String> = repo_git(
        &git_dir,
        &checkout,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &base,
            &candidate,
        ],
    )?
    .split('\0')
    .filter(|p| !p.is_empty())
    .map(str::to_owned)
    .collect();
    // With an earlier candidate, both changes together: the verifier copies them all.
    let size = size_of(&checkout, &changed);
    if size > CANDIDATE_BYTES {
        return Ok(Err(Walked::Rejected(Reason::new(format!(
            "the files changed since the base add up to {size} bytes; the limit is {CANDIDATE_BYTES}"
        )))));
    }

    // The independent verifier, on fresh copies.
    // The test files the candidate added or edited, in the state it left them. The proof
    // tree gets them whole; which tests in them are new is read from the base's report.
    let test_files: Vec<String> = changed
        .iter()
        .filter(|p| is_test(p))
        .filter(|p| {
            repo_git(
                &git_dir,
                &checkout,
                &["cat-file", "-e", &format!("{candidate}:{p}")],
            )
            .is_ok()
        })
        .cloned()
        .collect();
    let (cand_tree, proof_tree) = (run_dir.join("v-cand"), run_dir.join("v-proof"));
    for (dir, commit) in [(&cand_tree, &candidate), (&proof_tree, &base)] {
        std::fs::create_dir_all(dir).map_err(step("verifier tree"))?;
        tree(&git_dir, dir, commit)?;
    }
    // The candidate's tree comes last: its test files are read before its code runs in it.
    for (dir, commit, name) in [
        (&proof_tree, &base, "proof"),
        (&cand_tree, &candidate, "candidate"),
    ] {
        if name == "candidate" {
            vrun::add_test_files(&cand_tree, &proof_tree, &test_files)
                .map_err(step("proof tree"))?;
        }
        let furnished = furnish(
            cfg,
            &git_dir,
            &deps,
            dir,
            commit,
            &format!("{run}-{name}"),
            profile.commands.get("prepare"),
        )?;
        if let Err(why) = furnished {
            return Ok(Err(Walked::Rejected(why.in_tree(name))));
        }
    }
    // The candidate's own tree always gets the whole suite.
    let on_cand = timed(ledger, &issue_key, &run, "candidate", || {
        go(&cand_tree, "verify-candidate")
    })?
    .map_err(step("verify candidate"))?;
    crate::pass::midwalk::look(ledger, job);
    let repro: Vec<String> = on_cand
        .as_ref()
        .map(|r| {
            r.tests
                .keys()
                .filter(|id| test_files.iter().any(|f| id.starts_with(&format!("{f}::"))))
                .filter(|id| {
                    on_base
                        .as_ref()
                        .is_none_or(|base| !base.tests.contains_key(*id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // The proof reads only the new tests from its run, so their files are enough, if they
    // need no other test file. A test that reads what another file's tests write would fail
    // alone on the base whatever the change does, and look like a proof. So the same files
    // first run alone on a fresh copy of the candidate, and unless every new test passes
    // there too, the proof runs the whole suite, as the candidate did.
    let files = proof_files(&test_files, &repro);
    let only = |tree: &Path, name: &str| {
        vrun::run_files(
            &plan,
            &files,
            tree,
            &format!("{run}-{name}"),
            &cfg.image,
            cfg.verify_timeout,
            cfg.require_rootless,
            cfg.disk,
        )
    };
    let on_proof = if files.is_empty() {
        // No new test, so no proof whatever a run would say: the base's report stands in.
        on_base.clone()
    } else {
        let alone_tree = run_dir.join("v-alone");
        std::fs::create_dir_all(&alone_tree).map_err(step("verifier tree"))?;
        tree(&git_dir, &alone_tree, &candidate)?;
        let furnished = furnish(
            cfg,
            &git_dir,
            &deps,
            &alone_tree,
            &candidate,
            &format!("{run}-alone"),
            profile.commands.get("prepare"),
        )?;
        if let Err(why) = furnished {
            return Ok(Err(Walked::Rejected(why.in_tree("candidate"))));
        }
        let on_alone = timed(ledger, &issue_key, &run, "alone", || {
            only(&alone_tree, "verify-alone")
        })?
        .map_err(step("verify the new tests alone"))?;
        if pass_alone(&plan, on_alone.as_ref(), &repro) {
            timed(ledger, &issue_key, &run, "proof", || {
                only(&proof_tree, "verify-proof")
            })?
        } else {
            timed(ledger, &issue_key, &run, "proof (whole suite)", || {
                go(&proof_tree, "verify-proof")
            })?
        }
        .map_err(step("verify proof"))?
    };
    let gate = gate::gate(&plan, on_base.as_ref(), on_cand.as_ref());
    let proof = proof::proof(&plan, on_proof.as_ref(), on_cand.as_ref(), &repro);
    // A kept report may be what is wrong, for example when a test has started to depend on
    // the date since: the next walk tests the base again.
    if base_reused && gate != gate::Gate::Green {
        base_report::forget(ledger, repo)?;
    }
    let accepted = decide(
        ledger,
        policy,
        Some(&issue_key),
        json!({
            "stage": "accept", "candidate": candidate, "gate": gate, "proof": proof, "reproducing_tests": repro,
        }),
    )?;
    if accepted.action != "push_and_pr" {
        return Ok(Err(Walked::Rejected(Reason::new(format!(
            "{}: {}",
            accepted.rule_id, accepted.reason
        )))));
    }

    Ok(Ok(Candidate {
        commit: candidate,
        base,
        git_dir,
        changed,
        gate,
        proof,
    }))
}

fn refused_key(usage: &crate::usage::Usage) -> Walked {
    Walked::Refused(format!(
        "the model provider refused the key or the account (HTTP {}); please check both",
        usage.denied.unwrap_or_default()
    ))
}

fn cycle(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    (retry, asked): (Option<u64>, Option<&str>),
    state: &mut Progress,
) -> Result<Walked, WalkError> {
    let repo = profile.repo.as_str();
    let build = crate::smoke::chosen(policy, cfg)?;
    crate::recovery::recover(ledger, policy, profile, cfg, out)?;

    // The builder: its role from the factory's checkout, and an entry that passed smoke.
    // Checked before intake, so an issue is never taken in by a walk that cannot build.
    let role = crate::smoke::builder_role(cfg)?;
    // With a source of free models there is no builder until the selection below.
    let mut builder = None;
    if build.source.is_none() {
        let entry = crate::smoke::entry(cfg, &build, &role, out.model.as_ref())?;
        if !evaluation::smoke_passed(ledger, &entry)? {
            return Ok(Walked::NeedsSmoke(format!(
                "{}/{} with builder role {} has no passing smoke run; run `factory smoke{}`",
                build.harness,
                entry.canonical_model.as_ref().unwrap_or(&build.model),
                role.version,
                match cfg.builder {
                    Builder::Default => "",
                    Builder::Strong => " --builder strong",
                }
            )));
        }
        builder = Some((build.clone(), entry));
    }

    // Eligibility, also before intake: a repository that cannot take a push takes no issue.
    let failures = eligibility::check(ledger, policy, profile, &cfg.observed)?;
    if !failures.is_empty() {
        return Ok(Walked::Ineligible(
            failures.into_iter().map(|f| f.fix).collect(),
        ));
    }

    // Intake.
    // A retry names its issue and is told why not, below; otherwise an issue that somebody is
    // already fixing is left out of the poll.
    let mut said = BTreeSet::new();
    let mut read_issues = |ledger: &Ledger| {
        let poll =
            adapters::github::poll_labelled(out.issues, repo, &cfg.label).map_err(step("poll"))?;
        let poll = match asked {
            Some(_) => poll,
            None => owners_issues(policy, repo, poll),
        };
        match retry {
            Some(_) => Ok(poll),
            None => unclaimed(ledger, policy, cfg, out.issues, poll, &mut said),
        }
    };
    let mut poll = read_issues(ledger)?;
    if let Some(number) = retry {
        let Some(issue) = next_issue(ledger, &poll, retry)? else {
            return Ok(Walked::NotRetried(format!(
                "issue #{number} is not open with the label {}{}",
                cfg.label,
                match asked {
                    Some(_) => "",
                    None => ", or not an owner's",
                }
            )));
        };
        let earlier = intake::attempts(ledger, &intake::dedupe_key(issue))?;
        if let Some(why) = crate::recovery::settle(ledger, &intake::dedupe_key(issue), asked)? {
            return Ok(Walked::NotRetried(why));
        }
        if let Some(why) = earlier_pr(out.rest, repo, &cfg.fork_owner, number, earlier)
            .or_else(|| claimed_now(policy, cfg, out.issues, repo, number))
        {
            return Ok(Walked::NotRetried(why));
        }
    }

    // The free model to build with, chosen only when an issue is there to build, and before
    // it is taken in: a wait leaves the issue as it is. One that no rule sends to the build
    // needs no model.
    let would_build = |issue: &RawIssue| {
        let facts = intake::facts(&intake::item(policy, issue));
        crate::rules(policy, &json!({ "stage": "route", "facts": facts })).action == "build"
    };
    // With a model source, or on a retry, the issue is the one selection or the retry names.
    // Without either, the intake loop below takes the first issue with no attempt yet, so
    // choose that same one here, before intake, to reserve its slot.
    let chosen = if build.source.is_some() || retry.is_some() {
        next_issue(ledger, &poll, retry)?.cloned()
    } else {
        let mut first = None;
        for issue in &poll.issues {
            if intake::attempts(ledger, &intake::dedupe_key(issue))? == 0 {
                first = Some(issue.clone());
                break;
            }
        }
        first
    };

    // Reserve the whole run before any model call, smoke run or intake. A wait here takes
    // nothing in and counts no attempt. Under a model source, security work is left to the
    // selection block, which handles it without a build slot.
    if let Some(issue) = &chosen
        && would_build(issue)
        && (build.source.is_none() || crate::selection::security(issue) == Some(false))
    {
        let nth = intake::attempts(ledger, &intake::dedupe_key(issue))? + 1;
        let branch = branch_of(issue.number, nth);
        match crate::slots::reserve(
            ledger,
            policy,
            cfg,
            repo,
            branch.trim_start_matches("factory/"),
        )? {
            Ok(id) => state.slot = Some(id),
            Err(waiting) => return Ok(waiting),
        }
    }

    // Selection of a free model exists only for a policy that names a model source. `chosen`
    // is now also set without one, so gate the block on the source explicitly.
    if build.source.is_some()
        && let Some(issue) = &chosen
        && (would_build(issue) || crate::selection::security(issue) != Some(false))
    {
        let model = out.model.as_ref();
        let mut selection =
            Selection::gather(ledger, policy, repo, cfg, &build, &role, model, Some(issue))?;
        selection.qualify(ledger, &mut |ledger, build, entry| {
            crate::smoke::smoke_entry(ledger, policy, repo, cfg, out, build, entry, true)
        })?;
        if matches!(select(&selection.facts).0, Action::Use(_)) {
            // Smoke runs take minutes: the issue may have been closed, edited or marked as
            // security work since. When it cannot be read, nothing is taken in, but the
            // decision its smoke runs led to is still recorded.
            poll = match read_issues(ledger) {
                Ok(poll) => poll,
                Err(e) => {
                    let _ = selection.conclude(ledger, policy)?;
                    return Err(e);
                }
            };
            let now = next_issue(ledger, &poll, Some(issue.number))?;
            if let Some(now) = now {
                selection.set_issue(now);
            }
            selection.facts.issue_changed = now.is_none_or(|now| {
                // A label can also change hands: only an owner's counts.
                intake::revision(now) != intake::revision(issue)
                    || would_build(now) != would_build(issue)
            });
        }
        match selection.conclude(ledger, policy)? {
            Ok(chosen) => builder = Some(chosen),
            Err(why) => return Ok(Walked::Waiting(why)),
        }
        // An earlier attempt's pull request may have appeared since, too. Checked after the
        // decision is recorded, as its smoke runs may have used the allowance.
        if retry.is_some() {
            let earlier = intake::attempts(ledger, &intake::dedupe_key(issue))?;
            let owner = &cfg.fork_owner;
            if let Some(why) = earlier_pr(out.rest, repo, owner, issue.number, earlier)
                .or_else(|| claimed_now(policy, cfg, out.issues, repo, issue.number))
            {
                return Ok(Walked::NotRetried(why));
            }
        }
    }

    let mut item = None;
    if retry.is_some() {
        if let Some(issue) = next_issue(ledger, &poll, retry)? {
            item = Some(
                if intake::attempts(ledger, &intake::dedupe_key(issue))? == 0 {
                    match intake::record(ledger, policy, issue)? {
                        Intake::Created(created) => created,
                        Intake::Duplicate { .. } => intake::again(ledger, policy, issue)?,
                    }
                } else {
                    intake::again(ledger, policy, issue)?
                },
            );
        }
    } else {
        for issue in &poll.issues {
            // Exactly the issue the slot, and with a source the model, was taken for.
            if chosen.as_ref().is_some_and(|c| c.number != issue.number) {
                continue;
            }
            if let Intake::Created(created) = intake::record(ledger, policy, issue)? {
                item = Some(created);
                break;
            }
        }
    }
    let Some(item) = item else {
        return Ok(Walked::NothingNew);
    };
    let issue_key = item["dedupe_key"].as_str().unwrap_or_default().to_owned();
    let number = item["external_ref"].as_u64().unwrap_or_default();
    let branch = branch_of(number, intake::attempts(ledger, &issue_key)?);
    let run = branch.trim_start_matches("factory/").to_owned();
    let run_dir = cfg.run_dir.join(&run);
    state.run = Some(Run {
        issue_key: issue_key.clone(),
        name: run.clone(),
        dir: run_dir.clone(),
    });

    // The build rule.
    let routed = decide(
        ledger,
        policy,
        Some(&issue_key),
        json!({ "stage": "route", "facts": intake::facts(&item) }),
    )?;
    if routed.action != "build" {
        return Ok(Walked::NotRouted(routed.rule_id));
    }
    let Some((build, entry)) = builder else {
        return Err(WalkError::Step("no builder was selected".into()));
    };
    // Every path that reaches a model or a sandbox must hold a reservation. The reserve step
    // waits instead of getting here when the host has no room, so this guards a missed path.
    if state.slot.is_none() {
        return Err(WalkError::Step("no slot was reserved".into()));
    }

    let job = Job {
        policy,
        profile,
        cfg,
        out,
        build: &build,
        role: &role,
        entry: &entry,
        item: &item,
        issue_key: &issue_key,
        run: &run,
        run_dir: &run_dir,
        prompt: prompt(&role, &item)?,
        earlier: None,
    };
    let Candidate {
        commit: candidate,
        base,
        git_dir,
        changed,
        gate,
        proof,
    } = match build_and_verify(ledger, &job)? {
        Ok(candidate) => candidate,
        Err(stopped) => return Ok(stopped),
    };

    // The effects, each through the permit gate and its recheck. What the recheck compares
    // with is read again right before each one.
    let bindings = Bindings {
        candidate_commit: candidate.clone(),
        base_commit: base.clone(),
        spec_hash: item["revision"].as_str().unwrap_or_default().to_owned(),
        policy_version: policy.version_label(),
        grant: String::new(),
    };
    let proposal = |kind: IntentKind| Proposal {
        repo: repo.to_owned(),
        issue: issue_key.clone(),
        task: format!("task:{issue_key}"),
        kind,
        operation_id: format!("{}:{repo}:{branch}:{candidate}", kind.as_str()),
        decided_by: routed.rule_id.clone(),
        bindings: bindings.clone(),
        changed_paths: changed.clone(),
    };
    let push = ForkPush {
        onto: None,
        git_dir: git_dir.clone(),
        fork_url: cfg.fork_url.clone(),
        branch: branch.clone(),
        token: out.push_token.clone(),
    };
    let live = match read_live(ledger, policy, profile, cfg, out, number, &bindings)? {
        Ok(live) => live,
        Err(why) => return Ok(Walked::EffectHeld(format!("push: {why}"))),
    };
    let intent = match permit::issue(ledger, policy, &proposal(IntentKind::CandidatePush), &live) {
        Ok(intent) => intent,
        Err(e) => return Ok(Walked::EffectHeld(e.to_string())),
    };
    match ledger.send(intent.effect_id, &push, |i| permit::recheck(i, &live))? {
        SendReport::Done(_) => {}
        other => return Ok(Walked::EffectHeld(format!("push: {other:?}"))),
    }
    let pr = OpenPr {
        rest: out.rest,
        target: repo.to_owned(),
        base: profile.base_branch.clone(),
        fork_owner: cfg.fork_owner.clone(),
        branch: branch.clone(),
        title: format!(
            "Fix #{number}: {}",
            item["title"].as_str().unwrap_or_default()
        ),
        body: description(
            &format!("#{number}"),
            &routed.rule_id,
            &policy.version_label(),
            &format!("{} at {base}", profile.base_branch),
            &format!("{gate:?}"),
            &format!("{proof:?}"),
        ),
    };
    let live = match read_live(ledger, policy, profile, cfg, out, number, &bindings)? {
        Ok(live) => live,
        Err(why) => return Ok(Walked::EffectHeld(format!("pull request: {why}"))),
    };
    let intent = match permit::issue(ledger, policy, &proposal(IntentKind::PrCreate), &live) {
        Ok(intent) => intent,
        Err(e) => return Ok(Walked::EffectHeld(e.to_string())),
    };
    match ledger.send(intent.effect_id, &pr, |i| permit::recheck(i, &live))? {
        SendReport::Done(done) => Ok(Walked::PrOpened {
            issue: issue_key,
            branch,
            pr: done.destination_ref.unwrap_or_default(),
        }),
        other => Ok(Walked::EffectHeld(format!("pr: {other:?}"))),
    }
}

/// Records the merge of the PR and who GitHub says did it. Returns whether it merged. An app
/// is no person, so what one merged was not merged by hand. A person's login says only whose
/// account it was: the owner's own agents use it too.
pub fn record_merge(
    ledger: &mut Ledger,
    policy: &Policy,
    rest: &dyn Rest,
    repo: &str,
    issue: &str,
    pr: &str,
) -> Result<bool, WalkError> {
    let (status, body) = rest
        .get(&format!("/repos/{repo}/pulls/{pr}"))
        .map_err(step("read PR"))?;
    if status != 200 || body["merged"] != json!(true) {
        return Ok(false);
    }
    let by = body["merged_by"]["login"].as_str().unwrap_or("unknown");
    let by_hand = body["merged_by"]["type"] == "User";
    let mut event = NewEvent::new(
        "merge.recorded",
        match by_hand {
            true => Actor::person(by),
            false => Actor::system(by),
        },
        json!({
            "repo": repo, "pr": pr, "merge_commit": body["merge_commit_sha"], "merged_at": body["merged_at"], "by_hand": by_hand,
        }),
    );
    event.issue = Some(issue.to_owned());
    event.policy_version = policy.version_label();
    ledger.append(vec![event])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proof reads only the new tests from its run, so only their files are run.
    #[test]
    fn the_proof_runs_only_the_files_of_the_new_tests() {
        let changed = ["a.test.ts", "b.test.ts", "c.test.ts"].map(String::from);
        let repro = ["a.test.ts::new", "c.test.ts::x::y", "c.test.ts::z"].map(String::from);
        assert_eq!(proof_files(&changed, &repro), ["a.test.ts", "c.test.ts"]);
        // With no new test there is nothing to run, which must not mean the whole suite.
        assert!(proof_files(&changed, &[]).is_empty());
    }

    /// A new test that needs another test file fails alone on any commit, so its failure
    /// alone on the base would prove nothing: the proof then runs the whole suite.
    #[test]
    fn new_tests_that_fail_alone_get_the_whole_suite_as_proof() {
        let plan = Plan {
            command: "pnpm vitest run".into(),
            toolchain_files: vec![],
            toolchain: "t1".into(),
        };
        let report = |status: TestStatus| Report {
            command: plan.command.clone(),
            runner: verifier::runner::RUNNER,
            parser: verifier::runner::PARSER,
            toolchain: plan.toolchain.clone(),
            exit_code: i32::from(status != TestStatus::Passed),
            tests: BTreeMap::from([
                ("a.test.ts::old".into(), TestStatus::Passed),
                ("a.test.ts::new".into(), status),
            ]),
            file_errors: BTreeMap::new(),
        };
        let repro = ["a.test.ts::new".to_owned()];
        let alone = |r: Option<&Report>| pass_alone(&plan, r, &repro);
        assert!(alone(Some(&report(TestStatus::Passed))));
        let failed = report(TestStatus::Failed("no such file".into()));
        assert!(!alone(Some(&failed)));
        assert!(!alone(Some(&report(TestStatus::Skipped))));
        assert!(!alone(None), "no readable report");
        let missing = ["a.test.ts::other".to_owned()];
        let passed = report(TestStatus::Passed);
        assert!(
            !pass_alone(&plan, Some(&passed), &missing),
            "it did not run"
        );
    }

    /// A verifier tree is the commit's files plus the dependencies kept from the base.
    /// Nothing the worker did to the checkout, its node_modules included, reaches it.
    #[test]
    fn verifier_tree_comes_from_the_commit_and_the_kept_install() {
        let root = tempfile::tempdir().unwrap();
        let (run_dir, src) = (root.path().join("run"), root.path().join("src"));
        std::fs::create_dir_all(src.join("node_modules/vitest")).unwrap();
        std::fs::write(src.join("a.ts"), "1").unwrap();
        std::fs::write(src.join(".gitignore"), "node_modules\n").unwrap();
        git(&src, &["init", "-q", "-b", "main"]).unwrap();
        git(&src, &["add", "."]).unwrap();
        git(&src, &["commit", "-qm", "base"]).unwrap();

        std::fs::create_dir_all(&run_dir).unwrap();
        let (checkout, git_dir) = (run_dir.join("checkout"), run_dir.join("git"));
        let separate = format!("--separate-git-dir={}", git_dir.display());
        let url = src.display().to_string();
        git(&run_dir, &["clone", "-q", &separate, &url, "checkout"]).unwrap();
        std::fs::remove_file(checkout.join(".git")).unwrap();
        let base = repo_git(&git_dir, &checkout, &["rev-parse", "HEAD"]).unwrap();

        // The install from the base, kept before the worker runs.
        std::fs::create_dir_all(checkout.join("packages/app/node_modules/dep")).unwrap();
        std::fs::create_dir_all(checkout.join("node_modules/vitest")).unwrap();
        std::fs::write(checkout.join("node_modules/vitest/index.js"), "real").unwrap();
        let deps = run_dir.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        copy_node_modules(&checkout, &deps).unwrap();

        // The worker tampers with the runner and plants its own Git config.
        std::fs::write(checkout.join("node_modules/vitest/index.js"), "forged").unwrap();
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::write(checkout.join(".git/config"), "[core]\n\tpager = evil\n").unwrap();
        std::fs::write(checkout.join("a.ts"), "2").unwrap();

        let into = run_dir.join("v-base");
        std::fs::create_dir_all(&into).unwrap();
        tree(&git_dir, &into, &base).unwrap();
        copy_node_modules(&deps, &into).unwrap();
        assert_eq!(std::fs::read_to_string(into.join("a.ts")).unwrap(), "1");
        assert_eq!(
            std::fs::read_to_string(into.join("node_modules/vitest/index.js")).unwrap(),
            "real"
        );
        assert!(into.join("packages/app/node_modules/dep").is_dir());
        // The tree's own repository holds the commit's files and nothing of the factory's.
        assert!(into.join(".git").is_dir());
        let own = |args: &[&str]| git(&into, args).unwrap();
        assert_eq!(own(&["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(
            own(&["rev-parse", "HEAD^{tree}"]),
            repo_git(
                &git_dir,
                &checkout,
                &["rev-parse", &format!("{base}^{{tree}}")]
            )
            .unwrap()
        );
        assert_eq!(own(&["remote"]), "");
        assert!(
            !std::fs::read_to_string(into.join(".git/config"))
                .unwrap()
                .contains("pager")
        );

        // The control plane's own view of the change ignores the planted .git.
        let changed = harness::changed_paths(&git_dir, &checkout).unwrap();
        assert_eq!(changed, ["a.ts"]);
    }

    /// The tests go into a commit of their own before the change, whatever they are called.
    /// Together the commits hold what one commit would.
    #[test]
    fn the_tests_are_committed_before_the_change() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path();
        let git_dir = work.join(".git");
        let write = |path: &str, text: &str| {
            let file = work.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        git(work, &["init", "-q", "-b", "main"]).unwrap();
        for path in ["a.ts", "gone.ts", "gone.test.ts", "b", "i.test.ts"] {
            write(path, "1");
        }
        git(work, &["add", "."]).unwrap();
        git(work, &["commit", "-qm", "base"]).unwrap();

        let commit = || {
            git(work, &["add", "-A"]).unwrap();
            commit_tests_first(&git_dir, work, 7, "Fix #7").unwrap()
        };
        let in_commit = |rev: &str| {
            git(
                work,
                &["show", "--no-renames", "--name-status", "--format=%s", rev],
            )
            .unwrap()
        };

        // `[i].test.ts` is a pattern that matches `i.test.ts` too.
        write("a.ts", "2");
        write("[i].test.ts", "new");
        std::fs::remove_file(work.join("gone.ts")).unwrap();
        std::fs::remove_file(work.join("gone.test.ts")).unwrap();
        assert_eq!(commit(), 2);
        assert_eq!(
            in_commit("HEAD~1"),
            "Test for #7, before the change (software factory)\n\nA\t[i].test.ts"
        );
        assert_eq!(
            in_commit("HEAD"),
            "Fix #7\n\nM\ta.ts\nD\tgone.test.ts\nD\tgone.ts"
        );

        // Git's output starts with this name, and its space belongs to it.
        write(" n.test.ts", "1");
        write("a.ts", "2, spaced");
        assert_eq!(commit(), 2);
        assert_eq!(in_commit("HEAD"), "Fix #7\n\nM\ta.ts");
        std::fs::remove_file(work.join(" n.test.ts")).unwrap();
        assert_eq!(commit(), 1);

        // Nothing to put before the change, or nothing after the tests: one commit.
        write("a.ts", "3");
        assert_eq!(commit(), 1);
        assert_eq!(in_commit("HEAD"), "Fix #7\n\nM\ta.ts");
        write("i.test.ts", "2");
        assert_eq!(commit(), 1);
        assert_eq!(in_commit("HEAD"), "Fix #7\n\nM\ti.test.ts");

        // A test's directory in place of a file leaves nothing for a second commit.
        std::fs::remove_file(work.join("b")).unwrap();
        write("b/b.test.ts", "1");
        assert_eq!(commit(), 1);
        assert_eq!(git(work, &["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            git(work, &["ls-files"]).unwrap(),
            "[i].test.ts\na.ts\nb/b.test.ts\ni.test.ts"
        );
    }

    /// A commit that turns a directory, or node_modules itself, into a symlink cannot
    /// make the restored dependencies land outside the verifier tree.
    #[test]
    fn restored_dependencies_never_follow_a_committed_symlink() {
        for link in ["packages/app", "node_modules"] {
            let root = tempfile::tempdir().unwrap();
            let (run_dir, src) = (root.path().join("run"), root.path().join("src"));
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join("a.ts"), "1").unwrap();
            git(&src, &["init", "-q", "-b", "main"]).unwrap();
            git(&src, &["add", "."]).unwrap();
            git(&src, &["commit", "-qm", "base"]).unwrap();
            // The candidate commits a symlink that points at the private Git dir.
            let target = if link == "node_modules" {
                "../git"
            } else {
                "../../git"
            };
            let at = src.join(link);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &at).unwrap();
            git(&src, &["add", "."]).unwrap();
            git(&src, &["commit", "-qm", "candidate"]).unwrap();

            std::fs::create_dir_all(&run_dir).unwrap();
            let git_dir = run_dir.join("git");
            let separate = format!("--separate-git-dir={}", git_dir.display());
            let url = src.display().to_string();
            git(
                &run_dir,
                &["clone", "-q", "--no-checkout", &separate, &url, "checkout"],
            )
            .unwrap();
            let checkout = run_dir.join("checkout");
            let candidate = repo_git(&git_dir, &checkout, &["rev-parse", "HEAD"]).unwrap();

            let deps = run_dir.join("deps");
            std::fs::create_dir_all(deps.join("packages/app/node_modules/dep")).unwrap();
            std::fs::create_dir_all(deps.join("node_modules/vitest")).unwrap();

            let into = run_dir.join("v-cand");
            std::fs::create_dir_all(&into).unwrap();
            tree(&git_dir, &into, &candidate).unwrap();
            assert!(copy_node_modules(&deps, &into).is_err(), "{link}");
            assert!(!git_dir.join("node_modules").exists(), "{link}");
            assert!(!git_dir.join("vitest").exists(), "{link}");
            assert!(!git_dir.join("dep").exists(), "{link}");
        }
    }

    /// What `prepare` leaves in a verifier tree is compared with the commit: ignored files
    /// pass, and an edit, a new file, a deletion or a directory swapped for a symlink shows.
    #[test]
    fn prepare_may_leave_only_ignored_files() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir_all(src.join("app")).unwrap();
        std::fs::write(src.join("app/a.ts"), "1").unwrap();
        std::fs::write(src.join(".gitignore"), "generated/\n").unwrap();
        git(&src, &["init", "-q", "-b", "main"]).unwrap();
        git(&src, &["add", "."]).unwrap();
        git(&src, &["commit", "-qm", "base"]).unwrap();
        let git_dir = src.join(".git");
        let commit = git(&src, &["rev-parse", "HEAD"]).unwrap();
        let fresh = |name: &str| {
            let into = root.path().join(name);
            std::fs::create_dir(&into).unwrap();
            tree(&git_dir, &into, &commit).unwrap();
            std::fs::create_dir(into.join("generated")).unwrap();
            std::fs::write(into.join("generated/x.json"), "{}").unwrap();
            into
        };
        let left = |dir: &Path| beyond_commit(&git_dir, dir, &commit).unwrap();

        assert!(left(&fresh("clean")).is_empty());
        let edited = fresh("edited");
        std::fs::write(edited.join("app/a.ts"), "2").unwrap();
        std::fs::write(edited.join("app/new.test.ts"), "").unwrap();
        assert_eq!(left(&edited), ["app/a.ts", "app/new.test.ts"]);
        let swapped = fresh("swapped");
        std::fs::remove_dir_all(swapped.join("app")).unwrap();
        std::os::unix::fs::symlink(src.join("app"), swapped.join("app")).unwrap();
        assert!(left(&swapped).contains(&"app/a.ts".to_owned()));
    }

    /// pnpm writes some of its files for their owner only; the host must still copy them.
    #[test]
    fn installed_dependencies_are_readable_whatever_the_install_does() {
        let dir = tempfile::tempdir().unwrap();
        let install = "mkdir -p a/node_modules/x node_modules && umask 077 \
                       && echo 1 > node_modules/.state && echo 2 > a/node_modules/x/f # done";
        let run = |command: &str| {
            Command::new("sh")
                .args(["-c", &readable_modules(command)])
                .current_dir(dir.path())
                .status()
                .unwrap()
        };
        assert!(run(install).success());
        for file in ["node_modules/.state", "a/node_modules/x/f"] {
            let mode = std::fs::metadata(dir.path().join(file)).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::mode(&mode.permissions());
            assert_eq!(mode & 0o004, 0o004, "{file}");
        }
        assert!(!run("false").success(), "a failed install still fails");
    }

    #[test]
    fn the_size_of_a_candidate_counts_sparse_files_and_skips_deleted_ones() {
        let dir = tempfile::tempdir().unwrap();
        let big = std::fs::File::create(dir.path().join("big")).unwrap();
        big.set_len(CANDIDATE_BYTES + 1).unwrap();
        let changed = ["big".to_owned(), "deleted".to_owned()];
        assert_eq!(size_of(dir.path(), &changed), CANDIDATE_BYTES + 1);
    }

    /// The last verifier run starts with all four trees on disk and still needs its own
    /// allowance, the host's reserve and the room set aside for the clean-up.
    #[test]
    fn a_build_starts_only_with_room_for_the_verifier() {
        let (allowance, tree) = (8 << 30, 2 << 30);
        let needed = allowance + (2 << 30) + (256 << 20) + 4 * tree + tree / 2;
        assert_eq!(no_room(needed, allowance, tree, VERIFIER_TREES), None);
        let why = no_room(needed - 1, allowance, tree, VERIFIER_TREES).unwrap();
        assert!(why.contains(&needed.to_string()), "{why}");
        assert!(no_room(u64::MAX - 1, u64::MAX, tree, VERIFIER_TREES).is_some());
    }

    #[test]
    fn the_disk_a_tree_uses_counts_its_nested_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/a")).unwrap();
        std::fs::write(dir.path().join("node_modules/a/b"), vec![1u8; 1 << 20]).unwrap();
        assert!(disk_used(dir.path()).unwrap() >= 1 << 20);
        assert!(disk_used(&dir.path().join("missing")).is_err());
    }

    /// `prepare` cannot add a dependency directory that would shadow the base's install.
    #[test]
    fn prepare_may_not_add_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let into = root.path();
        std::fs::create_dir_all(into.join("node_modules/a/node_modules")).unwrap();
        std::fs::create_dir_all(into.join("src/generated")).unwrap();
        let known = [PathBuf::from("node_modules")];
        assert_eq!(only_these_modules(into, into, &known), Ok(()));
        std::os::unix::fs::symlink("generated", into.join("src/node_modules")).unwrap();
        assert!(only_these_modules(into, into, &known).is_err());
        std::fs::remove_file(into.join("src/node_modules")).unwrap();
        std::fs::create_dir(into.join("src/generated/node_modules")).unwrap();
        let why = only_these_modules(into, into, &known).unwrap_err();
        assert!(why.to_string().contains("generated"), "{why}");
        assert!(!why.public.contains("generated"), "{}", why.public);
    }

    /// A candidate can commit a link to a nested repository, and its `prepare` can fill that
    /// repository with a filter command. Looking at the tree on the host must not run it.
    #[test]
    fn a_nested_repository_never_runs_its_filters_on_the_host() {
        let root = tempfile::tempdir().unwrap();
        let (src, marker) = (root.path().join("src"), root.path().join("ran"));
        let nested = src.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("f.txt"), "1\n").unwrap();
        std::fs::write(nested.join(".gitattributes"), "* filter=x\n").unwrap();
        for dir in [&nested, &src] {
            git(dir, &["init", "-q", "-b", "main"]).unwrap();
            git(dir, &["add", "."]).unwrap();
            git(dir, &["commit", "-qm", "c"]).unwrap();
        }
        let commit = git(&src, &["rev-parse", "HEAD"]).unwrap();
        assert!(git(&src, &["ls-tree", &commit]).unwrap().contains("160000"));
        let clean = format!("touch {}; cat", marker.display());
        git(&nested, &["config", "filter.x.clean", &clean]).unwrap();
        std::fs::write(nested.join("f.txt"), "2\n").unwrap();

        // The trap works: plain Git runs the filter.
        git(&src, &["diff", "--name-only", &commit]).unwrap();
        assert!(marker.exists(), "the trap is not set up as intended");
        std::fs::remove_file(&marker).unwrap();

        beyond_commit(&src.join(".git"), &src, &commit).unwrap();
        harness::changed_paths(&src.join(".git"), &src).unwrap();
        assert!(!marker.exists());
    }

    /// The nested repository a worker leaves in its checkout is seen before it is added.
    #[test]
    fn a_new_nested_repository_is_reported_with_a_trailing_slash() {
        let root = tempfile::tempdir().unwrap();
        let (src, nested) = (root.path().join("src"), root.path().join("src/sub"));
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(src.join("a"), "1").unwrap();
        git(&src, &["init", "-q", "-b", "main"]).unwrap();
        git(&src, &["add", "a"]).unwrap();
        git(&src, &["commit", "-qm", "c"]).unwrap();
        std::fs::write(nested.join("f"), "1").unwrap();
        git(&nested, &["init", "-q", "-b", "main"]).unwrap();
        git(&nested, &["add", "."]).unwrap();
        git(&nested, &["commit", "-qm", "c"]).unwrap();
        let changed = harness::changed_paths(&src.join(".git"), &src).unwrap();
        assert_eq!(changed, ["sub/"]);
    }
}
