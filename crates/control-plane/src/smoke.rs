//! The builder's role and its smoke run (spec part 13), walking skeleton slices of M0-09
//! and M2-02.
//!
//! The walk builds only with an entry that passed smoke: the harness and its version,
//! the route, the model and the builder role's version, exactly as it is about to use
//! them. `factory smoke` runs the fixed smoke suite for that entry. The run reserves
//! against the evaluation allowance, never against an issue (fixture MR30), and goes
//! through the same sandbox and broker as a real attempt. The policy's strong builder is an
//! entry of its own, with its own smoke run.

use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adapters::harness::{self, Attempt, Outcome};
use broker::server::{self, Upstream};
use broker::{Audit, Broker, Refusal};
use github_app::Credential;
use ledger::{Ledger, LedgerError};
use policy::role::Role;
use policy::{Build, Builder, Policy};
use runtime::evaluation::{self, Entry, EvaluationError, Reservation};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::provider::provider;
use crate::selection::{Selection, SmokeEnd};
use crate::usage::{Metered, Usage};
use crate::walk::{Config, Outside, WalkError};

/// The role the build station uses.
pub const BUILDER: &str = "builder";

/// The smoke suite's one task. It is fixed: the same for every entry, so a pass means
/// the entry can reach its model through the broker, read a file and change it.
pub const SMOKE_FILE: &str = "greeting.txt";
pub const SMOKE_PROMPT: &str = "You are working in /work. In /work/greeting.txt, replace the word \
     hello with goodbye. Change nothing else, create no other file and do not commit.";
const SMOKE_START: &str = "hello\n";
const SMOKE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

fn step<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> WalkError + '_ {
    move |e| WalkError::Step(format!("{what}: {e}"))
}

/// Loads the builder role from the factory's own checkout. Target checkouts live under
/// the run directory, so a roles directory there is refused: a target repository's
/// `roles/builder/prompt.md` can never be the prompt (MR12).
pub fn builder_role(cfg: &Config) -> Result<Role, WalkError> {
    role(cfg, BUILDER)
}

/// Loads any role by name, under the same rule.
pub(crate) fn role(cfg: &Config, name: &str) -> Result<Role, WalkError> {
    let roles = std::fs::canonicalize(&cfg.roles_dir).map_err(step(&format!(
        "roles directory {}",
        cfg.roles_dir.display()
    )))?;
    std::fs::create_dir_all(&cfg.run_dir).map_err(step("run dir"))?;
    let runs = std::fs::canonicalize(&cfg.run_dir).map_err(step("run dir"))?;
    if roles.starts_with(&runs) || runs.starts_with(&roles) {
        return Err(WalkError::Step(format!(
            "roles are read only from the factory's checkout, never from under the run directory {}",
            runs.display()
        )));
    }
    Role::load(&roles, name).map_err(step(&format!("{name} role")))
}

/// A hash of the harness binary.
fn file_version(path: &Path) -> Result<String, WalkError> {
    let mut file = std::fs::File::open(path).map_err(step(&format!("{}", path.display())))?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(step("harness binary"))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}

/// The builder this run uses, as the policy names it, while its retention agreement holds;
/// after that its stand-in, if it has one.
pub(crate) fn chosen(policy: &Policy, cfg: &Config) -> Result<Build, WalkError> {
    let build = named(policy, cfg, time::OffsetDateTime::now_utc().date())?;
    build.check_retention()?;
    Ok(build)
}

/// The builder for `today` (UTC), its agreement not checked, for work that may call no model.
pub(crate) fn named(policy: &Policy, cfg: &Config, today: time::Date) -> Result<Build, WalkError> {
    let build = policy.builder(cfg.builder).ok_or_else(|| {
        let table = match cfg.builder {
            Builder::Default => "build",
            Builder::Strong => "strong_build",
        };
        WalkError::Step(format!("policy has no [{table}] table"))
    })?;
    Ok(build.on(today))
}

/// The entry the walk builds with, as the ledger names it. For a provider whose model ids
/// carry no version, `upstream` is asked which build the id points at now.
pub fn entry(
    cfg: &Config,
    build: &Build,
    role: &Role,
    upstream: &dyn Upstream,
) -> Result<Entry, WalkError> {
    Ok(Entry {
        harness: build.harness.clone(),
        harness_version: file_version(&cfg.opencode)?,
        route: build.route.clone(),
        model: build.model.clone(),
        role_version: role.version.clone(),
        canonical_model: provider(&build.route)?.canonical_model(build, upstream)?,
    })
}

/// Records broker refusals in the ledger's log of the run. The broker runs on its own
/// thread, so refusals are collected and written after the attempt.
#[derive(Default)]
pub(crate) struct Refusals(pub(crate) std::sync::Mutex<Vec<Value>>);

impl Audit for Refusals {
    fn refused(&self, run: &str, target: &str, refusal: &Refusal) {
        self.0
            .lock()
            .unwrap()
            .push(json!({ "run": run, "target": target, "refusal": refusal.to_string() }));
    }
}

/// Starts this run's broker on a socket in `run_dir`: the one route to the model, the
/// provider's credential held here and nowhere in the sandbox.
pub(crate) fn start_broker(
    run_dir: &Path,
    run: &str,
    data_class: &str,
    build: &Build,
    out: &Outside<'_>,
) -> Result<(PathBuf, Arc<Refusals>, Arc<Metered>), WalkError> {
    let route = provider(&build.route)?.route(build, &out.model_credential);
    let socket = run_dir.join("broker.sock");
    let refusals = Arc::new(Refusals::default());
    let listener = UnixListener::bind(&socket).map_err(step("broker socket"))?;
    let broker = Broker {
        run: run.to_owned(),
        data_class: data_class.to_owned(),
        routes: vec![route],
        registered_secrets: out.push_token.iter().filter_map(Credential::held).collect(),
    };
    let metered = Arc::new(Metered::new(out.model.clone(), build.retention()));
    let (model, audit) = (metered.clone(), refusals.clone() as Arc<dyn Audit>);
    std::thread::spawn(move || server::serve(listener, Arc::new(broker), model, audit));
    Ok((socket, refusals, metered))
}

/// How a smoke run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Smoked {
    Passed,
    Failed(String),
    /// The day's evaluation allowance is used up; nothing ran.
    Waiting(String),
}

/// What the task left behind, judged by the control plane, not by the worker.
fn judge(work: &Path) -> Result<(), String> {
    // The worker could write here, so the file may be anything: a symlink to a file of the
    // factory's, a pipe that never ends, or huge.
    let file = work.join(SMOKE_FILE);
    let meta = std::fs::symlink_metadata(&file).map_err(|e| format!("{SMOKE_FILE}: {e}"))?;
    if !meta.file_type().is_file() || meta.len() > 1024 {
        return Err(format!("{SMOKE_FILE} is not a small plain file"));
    }
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{SMOKE_FILE}: {e}"))?;
    if text.trim() != "goodbye" {
        return Err(format!(
            "{SMOKE_FILE} holds {:?}, not \"goodbye\"",
            text.trim()
        ));
    }
    let mut extra = Vec::new();
    for entry in std::fs::read_dir(work).map_err(|e| e.to_string())? {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let name = name.to_string_lossy();
        // Harness caches and config are hidden; anything else is a file it was told
        // not to create.
        if name != SMOKE_FILE && !name.starts_with('.') {
            extra.push(name.into_owned());
        }
    }
    if extra.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "created files it was told not to: {}",
            extra.join(", ")
        ))
    }
}

/// Records how the smoke run ended and which models answered. The names are the provider's
/// words, and the ledger refuses text that looks like a credential, as a long model name
/// can: then the result is stored without them, and a `detail` it refuses, which may quote
/// the harness, is left out too. A run that left no record would be tried again and again.
fn record(
    ledger: &mut Ledger,
    policy: &Policy,
    entry: &Entry,
    reservation: &Reservation,
    passed: bool,
    detail: &str,
    served: &BTreeSet<String>,
) -> Result<(), WalkError> {
    if !served.is_empty() {
        let names: Vec<_> = served.iter().map(String::as_str).collect();
        let full = format!("{detail}; answered by {}", names.join(", "));
        match evaluation::record_smoke(ledger, policy, entry, reservation, passed, &full) {
            Err(LedgerError::SecretDetected { .. }) => {}
            done => return Ok(done?),
        }
    }
    let detail = match ledger::redact::find(detail) {
        Some(_) => "not stored; see the run directory",
        None => detail,
    };
    evaluation::record_smoke(ledger, policy, entry, reservation, passed, detail)?;
    Ok(())
}

/// Runs the fixed smoke suite for the entry the walk would build with, reserved against
/// the evaluation allowance, and records the result. When the policy names a source of free
/// models, this makes the walk's selection, which smokes only what needs it.
pub fn smoke(
    ledger: &mut Ledger,
    policy: &Policy,
    repo: &str,
    cfg: &Config,
    out: &Outside<'_>,
) -> Result<Smoked, WalkError> {
    let build = chosen(policy, cfg)?;
    let role = builder_role(cfg)?;
    if build.source.is_some() {
        let model = out.model.as_ref();
        let mut selection =
            Selection::gather(ledger, policy, repo, cfg, &build, &role, model, None)?;
        selection.qualify(ledger, &mut |ledger, build, entry| {
            smoke_entry(ledger, policy, repo, cfg, out, build, entry, true)
        })?;
        return Ok(match selection.conclude(ledger, policy)? {
            Ok(_) => Smoked::Passed,
            Err(why) => Smoked::Waiting(why),
        });
    }
    let smoke_one = |ledger: &mut Ledger, build: &Build| {
        let entry = entry(cfg, build, &role, out.model.as_ref())?;
        Ok::<_, WalkError>(smoke_entry(ledger, policy, repo, cfg, out, build, &entry, false)?.0)
    };
    let smoked = smoke_one(ledger, &build)?;
    // The stand-in takes over by itself on the day after the agreement, so it is tried now.
    // It decides nothing yet: how it ended is only said.
    if smoked == Smoked::Passed
        && let Some(other) = build.stand_in()
    {
        match smoke_one(ledger, &other) {
            Ok(end) => eprintln!("factory: the stand-in {}: {end:?}", other.model),
            Err(e) => eprintln!("factory: the stand-in {} was not tried: {e}", other.model),
        }
    }
    Ok(smoked)
}

/// What a source's candidate needs besides the finished task: the model answered, and the
/// provider never refused the account. A changed file alone does not show that.
fn answered(usage: &Usage) -> Result<(), String> {
    if let Some(status) = usage.denied {
        return Err(format!("the provider refused the account: HTTP {status}"));
    }
    // An HTTP 200 may hold only an error, or nothing.
    if usage.output_tokens == 0 {
        return Err("no model call reported any output".into());
    }
    Ok(())
}

/// What the ledger keeps of a smoke run's end. For a source's candidate it names how the
/// last failed model call ended: the status or no answer, never the provider's words.
fn detail(
    verdict: &Result<(), String>,
    refused: usize,
    usage: &Usage,
    from_source: bool,
) -> String {
    let mut detail = match verdict {
        Ok(()) => "passed".to_owned(),
        Err(why) => why.clone(),
    };
    if let Some(how) = usage.last_failed.as_ref().filter(|_| from_source) {
        detail.push_str(&format!("; last failed model call: {how}"));
    }
    if refused > 0 {
        detail.push_str(&format!("; the broker refused {refused} requests"));
    }
    detail
}

/// Smokes one entry. `from_source` is set for a candidate of the free-model source, which
/// also has to pass [`answered`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn smoke_entry(
    ledger: &mut Ledger,
    policy: &Policy,
    repo: &str,
    cfg: &Config,
    out: &Outside<'_>,
    build: &Build,
    entry: &Entry,
    from_source: bool,
) -> SmokeEnd {
    let reservation = match evaluation::reserve(
        ledger,
        policy,
        "smoke",
        entry,
        time::OffsetDateTime::now_utc(),
    ) {
        Ok(r) => r,
        Err(EvaluationError::AllowanceUsed { day, allowance }) => {
            let why = format!(
                "the evaluation allowance for {day} is used up ({allowance} runs); try again tomorrow (UTC)"
            );
            return Ok((Smoked::Waiting(why), None));
        }
        Err(EvaluationError::Ledger(e)) => return Err(e.into()),
    };

    let run = format!("smoke-{}", reservation.id.simple());
    let run_dir = cfg.run_dir.join(&run);
    let work = run_dir.join("work");
    std::fs::create_dir_all(&work).map_err(step("smoke dir"))?;
    std::fs::set_permissions(
        &cfg.run_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .map_err(step("run dir mode"))?;
    std::fs::write(work.join(SMOKE_FILE), SMOKE_START).map_err(step("smoke file"))?;
    crate::walk::open_to_worker(&work)?;

    let data_class = policy
        .repos
        .get(repo)
        .map(|r| r.data_class.clone())
        .unwrap_or_else(|| "public".into());
    let (socket, refusals, metered) = start_broker(&run_dir, &run, &data_class, build, out)?;
    let attempt = Attempt {
        run: run.clone(),
        image: cfg.image.clone(),
        workdir: work.clone(),
        broker_socket: socket,
        forwarder: cfg.forwarder.clone(),
        opencode: cfg.opencode.clone(),
        scratch: run_dir.clone(),
        route: build.route.clone(),
        model: build.model.clone(),
        prompt: SMOKE_PROMPT.into(),
        timeout: SMOKE_TIMEOUT.min(Duration::from_secs(u64::from(build.timeout_minutes) * 60)),
        disk: cfg.disk,
    };
    let outcome = harness::run(&attempt, cfg.require_rootless).map_err(step("smoke"));
    let usage = metered.usage();
    if let Some(expired) = usage.retention_expired {
        record(
            ledger,
            policy,
            entry,
            &reservation,
            false,
            &expired.to_string(),
            &usage.served_models,
        )?;
        return Err(expired.into());
    }
    let outcome = outcome?;
    let refused = std::mem::take(&mut *refusals.0.lock().unwrap());
    let verdict = match &outcome {
        Outcome::Failed { detail, .. } => Err(format!("the harness failed: {detail}")),
        Outcome::TimedOut => Err("timed out".into()),
        Outcome::DiskFull => Err("used up its disk allowance".into()),
        Outcome::Finished { .. } => judge(&work),
    };
    let verdict = if from_source {
        verdict.and_then(|()| answered(&usage))
    } else {
        verdict
    };
    // Refused requests are recorded, as in a real attempt; the task's result decides.
    let detail = detail(&verdict, refused.len(), &usage, from_source);
    record(
        ledger,
        policy,
        entry,
        &reservation,
        verdict.is_ok(),
        &detail,
        &usage.served_models,
    )?;
    let smoked = match verdict {
        Ok(()) => Smoked::Passed,
        Err(why) => Smoked::Failed(why),
    };
    Ok((smoked, usage.denied))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worker owns the directory, so what it left is never followed or trusted.
    #[test]
    fn judge_reads_only_a_small_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let (work, secret) = (dir.path().join("work"), dir.path().join("secret"));
        std::fs::create_dir(&work).unwrap();
        std::fs::write(&secret, "host file").unwrap();
        let file = work.join(SMOKE_FILE);
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        let why = judge(&work).unwrap_err();
        assert!(!why.contains("host file"), "{why}");
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, "goodbye\n").unwrap();
        assert_eq!(judge(&work), Ok(()));
    }

    /// A worker that changed the file without the model has shown nothing about the model.
    #[test]
    fn a_source_candidate_needs_an_answer_and_no_refusal() {
        let usage = |failed, output_tokens, denied| Usage {
            requests: 2,
            failed,
            output_tokens,
            denied,
            ..Usage::default()
        };
        assert_eq!(answered(&usage(1, 3, None)), Ok(()));
        assert!(answered(&Usage::default()).is_err());
        assert!(answered(&usage(2, 0, None)).is_err());
        // Answered with HTTP 200, but with an error or nothing in it.
        assert!(answered(&usage(0, 0, None)).is_err());
        assert!(answered(&usage(1, 3, Some(403))).is_err());
    }

    #[test]
    fn a_source_candidates_detail_names_the_last_failed_status() {
        let failed = Err("the harness failed: ".to_owned());
        let usage = |last_failed: Option<&str>| Usage {
            requests: 1,
            failed: 1,
            last_failed: last_failed.map(str::to_owned),
            ..Usage::default()
        };
        assert_eq!(
            detail(&failed, 0, &usage(Some("HTTP 429")), true),
            "the harness failed: ; last failed model call: HTTP 429"
        );
        assert_eq!(
            detail(&failed, 0, &usage(None), true),
            "the harness failed: "
        );
        assert_eq!(
            detail(&failed, 2, &usage(Some("HTTP 429")), false),
            "the harness failed: ; the broker refused 2 requests"
        );
    }

    /// A provider's name for its model may look like a credential to the ledger. The run
    /// still counts.
    #[test]
    fn a_model_name_the_ledger_refuses_does_not_lose_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let (mut ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
        let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
        let entry = Entry {
            harness: "opencode".into(),
            harness_version: "sha256:aa".into(),
            route: "openrouter".into(),
            model: "m".into(),
            role_version: "sha256:bb".into(),
            canonical_model: None,
        };
        for (name, detail) in [
            ("vendor/m-1", "passed; answered by vendor/m-1"),
            ("NVIDIA-Nemotron-3-Nano-30B-A3B-BF16", "passed"),
        ] {
            let now = time::OffsetDateTime::now_utc();
            let r = evaluation::reserve(&mut ledger, &policy, "smoke", &entry, now).unwrap();
            let served = BTreeSet::from([name.to_owned()]);
            record(&mut ledger, &policy, &entry, &r, true, "passed", &served).unwrap();
            let done = ledger
                .events(ledger::EventFilter::kind(evaluation::SMOKE_FINISHED))
                .unwrap();
            assert_eq!(done.last().unwrap().payload["detail"], detail);
            assert!(evaluation::smoke_passed(&ledger, &entry).unwrap());
        }

        // A failure may quote the harness, and that may look like one too.
        let now = time::OffsetDateTime::now_utc();
        let r = evaluation::reserve(&mut ledger, &policy, "smoke", &entry, now).unwrap();
        let quoted = "the harness failed: Ab3dEf7hIj9lMn2pQr5tUv8xYz1cDe4gHj6k";
        record(
            &mut ledger,
            &policy,
            &entry,
            &r,
            false,
            quoted,
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!evaluation::smoke_passed(&ledger, &entry).unwrap());
    }
}
