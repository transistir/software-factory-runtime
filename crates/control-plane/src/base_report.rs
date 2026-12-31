//! The base's last GREEN report, kept so that the same base is not tested again.
//!
//! The whole suite runs on the base before a build is paid for. It takes most of a walk's
//! time, and on the same commit, in the same image, with the same commands it says the same
//! thing. So the report of a GREEN run is kept, and a later walk may use it for a while.
//!
//! The report is a file in the directory of the run that made it, which no sandbox mounts,
//! and its digest is in the ledger. A record that is missing, damaged, too old or made with
//! anything else is no record, and the suite runs.

use std::io::Read;
use std::path::Path;

use ledger::{Actor, EventFilter, Ledger, LedgerError, NewEvent};
use policy::profile::Profile;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use verifier::gate::{self, Gate};
use verifier::runner::{PARSER, Plan, RUNNER, Report, TestStatus};

use crate::walk::Config;

/// How long a report stands in for a new run. The key pins the code, the image and the
/// commands, and the sandbox has no network, so what can still change the result is the
/// clock (a test that depends on the date) and the host (a test that is flaky under load).
/// A few hours covers the retries, review rounds and next issues on one base, while a suite
/// that has started to fail by itself is noticed the same day.
const KEPT_FOR: Duration = Duration::hours(6);

/// The ledger event that names the last GREEN report.
const KIND: &str = "base.verified";

const FILE: &str = "base-report.json";

/// More than any report needs; the host reads it whole.
const REPORT_BYTES: u64 = 64 << 20;

/// What a report was made with: a report stands only for a run with the same key.
pub(crate) fn key(cfg: &Config, profile: &Profile, plan: &Plan, commit: &str) -> String {
    let made_with = json!({
        "repo": profile.repo,
        "branch": profile.base_branch,
        "commit": commit,
        // The local image ID, which the walk has put here in place of the tag.
        "image": cfg.image,
        "plan": plan,
        "shell_line": plan.shell_line(),
        "commands": profile.commands,
        "runner": RUNNER,
        "parser": PARSER,
        "factory": env!("CARGO_PKG_VERSION"),
        "drop": verifier::run::DROP,
        "disk": cfg.disk,
        "timeout": cfg.verify_timeout.as_secs(),
        "require_rootless": cfg.require_rootless,
    });
    digest(made_with.to_string().as_bytes())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) struct Reused {
    pub report: Report,
    /// The run that tested the base.
    pub from: String,
}

/// The report as the file holds it.
#[derive(Deserialize)]
struct Stored {
    command: String,
    runner: String,
    parser: String,
    toolchain: String,
    exit_code: i32,
    tests: std::collections::BTreeMap<String, TestStatus>,
    file_errors: std::collections::BTreeMap<String, String>,
}

/// Keeps the base report of the run `run`, if it is GREEN. A file that cannot be written only
/// costs the next walk its shortcut.
pub(crate) fn keep(
    ledger: &mut Ledger,
    run_root: &Path,
    repo: &str,
    key: &str,
    run: &str,
    plan: &Plan,
    report: &Report,
) -> Result<(), LedgerError> {
    if gate::suite(plan, Some(report)) != Gate::Green {
        return Ok(());
    }
    let written = serde_json::to_vec(report)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            std::fs::write(run_root.join(run).join(FILE), &bytes)?;
            Ok(bytes)
        });
    let bytes = match written {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("factory: could not keep the base report: {e}");
            return Ok(());
        }
    };
    record(
        ledger,
        json!({ "repo": repo, "key": key, "run": run, "report": digest(&bytes) }),
    )
}

/// Drops the repository's kept report, so that the next walk runs the base's suite.
pub(crate) fn forget(ledger: &mut Ledger, repo: &str) -> Result<(), LedgerError> {
    record(ledger, json!({ "repo": repo }))
}

fn record(ledger: &mut Ledger, payload: serde_json::Value) -> Result<(), LedgerError> {
    let event = NewEvent::new(KIND, Actor::system("walk"), payload);
    ledger.append(vec![event])?;
    Ok(())
}

/// The kept report, if the last one is for this `key`, is young enough and is still what
/// was written.
pub(crate) fn reuse(
    ledger: &Ledger,
    run_root: &Path,
    repo: &str,
    key: &str,
    plan: &Plan,
    now: OffsetDateTime,
) -> Result<Option<Reused>, LedgerError> {
    let Some(last) = ledger
        .events(EventFilter::kind(KIND))?
        .into_iter()
        .rfind(|e| e.payload["repo"] == repo)
    else {
        return Ok(None);
    };
    let fresh = OffsetDateTime::parse(&last.occurred_at, &Rfc3339)
        .is_ok_and(|at| (Duration::ZERO..=KEPT_FOR).contains(&(now - at)));
    let (Some(from), Some(sha)) = (
        last.payload["run"].as_str(),
        last.payload["report"].as_str(),
    ) else {
        return Ok(None);
    };
    if !fresh || last.payload["key"] != key {
        return Ok(None);
    }
    let Some(bytes) = plain_file(&run_root.join(from).join(FILE)) else {
        return Ok(None);
    };
    if digest(&bytes) != sha {
        return Ok(None);
    }
    let Ok(kept) = serde_json::from_slice::<Stored>(&bytes) else {
        return Ok(None);
    };
    if kept.runner != RUNNER || kept.parser != PARSER {
        return Ok(None);
    }
    let report = Report {
        command: kept.command,
        runner: RUNNER,
        parser: PARSER,
        toolchain: kept.toolchain,
        exit_code: kept.exit_code,
        tests: kept.tests,
        file_errors: kept.file_errors,
    };
    Ok(
        (gate::suite(plan, Some(&report)) == Gate::Green).then(|| Reused {
            report,
            from: from.to_owned(),
        }),
    )
}

/// A plain file's contents; a link or a pipe is not one.
fn plain_file(path: &Path) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > REPORT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use time::Duration;
    use verifier::runner::{PARSER, RUNNER, TestStatus};

    use super::*;

    const REPO: &str = "luandro/guia-la";

    struct World {
        dir: tempfile::TempDir,
        ledger: Ledger,
        cfg: Config,
        profile: Profile,
        plan: Plan,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let (ledger, _) =
            Ledger::init_with_owner(&dir.path().join("ledger.sqlite"), "luandro").unwrap();
        let mut cfg = Config::for_tests(dir.path());
        cfg.image = "sha256:one".into();
        std::fs::create_dir(dir.path().join("issue-7")).unwrap();
        World {
            cfg,
            ledger,
            profile: Profile::parse(include_str!("../../../targets/guia-la/profile.toml")).unwrap(),
            plan: Plan {
                command: "pnpm vitest run".into(),
                toolchain_files: vec!["package.json".into()],
                toolchain: "t1".into(),
            },
            dir,
        }
    }

    fn green() -> Report {
        Report {
            command: "pnpm vitest run".into(),
            runner: RUNNER,
            parser: PARSER,
            toolchain: "t1".into(),
            exit_code: 0,
            tests: BTreeMap::from([("a.test.ts::ok".into(), TestStatus::Passed)]),
            file_errors: BTreeMap::new(),
        }
    }

    impl World {
        fn key(&self) -> String {
            key(&self.cfg, &self.profile, &self.plan, "abc123")
        }

        fn keep(&mut self, report: &Report) {
            let key = self.key();
            keep(
                &mut self.ledger,
                self.dir.path(),
                REPO,
                &key,
                "issue-7",
                &self.plan,
                report,
            )
            .unwrap();
        }

        fn reuse_after(&self, age: Duration) -> Option<Reused> {
            reuse(
                &self.ledger,
                self.dir.path(),
                REPO,
                &self.key(),
                &self.plan,
                OffsetDateTime::now_utc() + age,
            )
            .unwrap()
        }

        fn file(&self) -> std::path::PathBuf {
            self.dir.path().join("issue-7/base-report.json")
        }
    }

    #[test]
    fn a_green_report_is_reused_and_says_which_run_made_it() {
        let mut w = world();
        assert!(w.reuse_after(Duration::ZERO).is_none(), "nothing was kept");
        w.keep(&green());
        let reused = w.reuse_after(Duration::hours(5)).expect("not reused");
        assert_eq!((reused.from.as_str(), reused.report), ("issue-7", green()));
    }

    #[test]
    fn only_a_green_report_is_kept() {
        let mut w = world();
        let mut red = green();
        red.tests
            .insert("a.test.ts::no".into(), TestStatus::Failed("x".into()));
        red.exit_code = 1;
        w.keep(&red);
        assert!(!w.file().exists());
        assert!(w.reuse_after(Duration::ZERO).is_none());
    }

    #[test]
    fn a_report_is_reused_for_a_limited_time_only() {
        let mut w = world();
        w.keep(&green());
        assert!(w.reuse_after(Duration::hours(5)).is_some());
        assert!(w.reuse_after(Duration::hours(7)).is_none());
        // A clock that went back says nothing about the age.
        assert!(w.reuse_after(Duration::hours(-1)).is_none());
    }

    type Change = fn(&mut World);

    #[test]
    fn anything_else_about_the_base_means_a_new_run() {
        let changes: [(&str, Change); 5] = [
            ("image", |w| w.cfg.image = "sha256:two".into()),
            ("command", |w| w.plan.command = "pnpm vitest run src".into()),
            ("toolchain", |w| w.plan.toolchain = "t2".into()),
            ("toolchain files", |w| w.plan.toolchain_files.clear()),
            ("profile commands", |w| {
                w.profile.commands.insert("prepare".into(), "other".into());
            }),
        ];
        for (what, change) in changes {
            let mut w = world();
            w.keep(&green());
            assert!(w.reuse_after(Duration::ZERO).is_some(), "{what}: not kept");
            change(&mut w);
            assert!(w.reuse_after(Duration::ZERO).is_none(), "{what}");
        }
        let w = world();
        assert_ne!(
            w.key(),
            key(&w.cfg, &w.profile, &w.plan, "def456"),
            "commit"
        );
    }

    #[test]
    fn a_missing_or_damaged_record_means_a_new_run() {
        let mut w = world();
        w.keep(&green());
        assert!(w.reuse_after(Duration::ZERO).is_some());
        let kept = std::fs::read_to_string(w.file()).unwrap();
        for damaged in [
            kept.replace("::ok", "::no"),
            "not json".into(),
            String::new(),
        ] {
            std::fs::write(w.file(), damaged).unwrap();
            assert!(w.reuse_after(Duration::ZERO).is_none());
        }
        std::fs::remove_file(w.file()).unwrap();
        assert!(w.reuse_after(Duration::ZERO).is_none());
        // A link is not the file the factory wrote, whatever it points at.
        std::fs::write(w.dir.path().join("copy"), &kept).unwrap();
        std::os::unix::fs::symlink(w.dir.path().join("copy"), w.file()).unwrap();
        assert!(w.reuse_after(Duration::ZERO).is_none());
    }

    #[test]
    fn a_forgotten_report_is_not_reused() {
        let mut w = world();
        w.keep(&green());
        assert!(w.reuse_after(Duration::ZERO).is_some());
        forget(&mut w.ledger, REPO).unwrap();
        assert!(w.reuse_after(Duration::ZERO).is_none());
    }
}
