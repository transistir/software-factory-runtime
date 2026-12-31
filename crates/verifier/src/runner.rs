//! The runner contract (spec part 07), walking skeleton slice of M2-06: Vitest only.
//!
//! A [`Plan`] is pinned from the profile and the base before the candidate runs: the
//! exact command and a hash of the toolchain files (manifest, lockfile, test config).
//! A runner [`Report`] names the command, runner, parser and toolchain hash, so two
//! reports are compared only when all of them match. A candidate that changes its own
//! test command or test config is run with the pinned command anyway, and its
//! evidence is not comparable, so it is never accepted (BU9).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RUNNER: &str = "vitest";
pub const PARSER: &str = "vitest-json@1";
/// Where the runner writes its JSON report inside the verifier sandbox: a directory
/// that only root, the runner, can open.
pub const REPORT_IN: &str = "/report/report.json";
/// The script each test worker loads before any test code, to give up root.
pub const DROP_IN: &str = "/opt/factory/drop.cjs";

/// Files Vitest and Vite look for in the root on their own and run as code, or read the
/// name of code from. The runner starts as root, so for every target these count as
/// toolchain files, present or absent, whether or not the target lists them.
const RUNNER_CONFIGS: [(&str, &[&str]); 5] = [
    ("vitest.config", &["ts", "mts", "cts", "js", "mjs", "cjs"]),
    (
        "vitest.workspace",
        &["ts", "mts", "cts", "js", "mjs", "cjs", "json"],
    ),
    ("vite.config", &["ts", "mts", "cts", "js", "mjs", "cjs"]),
    ("postcss.config", &["ts", "mts", "cts", "js", "mjs", "cjs"]),
    (
        ".postcssrc",
        &[
            "", "json", "yaml", "yml", "ts", "mts", "cts", "js", "mjs", "cjs",
        ],
    ),
];

fn runner_configs() -> impl Iterator<Item = String> {
    RUNNER_CONFIGS.iter().flat_map(|(stem, exts)| {
        exts.iter().map(move |ext| match *ext {
            "" => stem.to_string(),
            ext => format!("{stem}.{ext}"),
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// The test command from the profile, for example `pnpm vitest run`.
    pub command: String,
    /// Files whose contents define how tests run (`package.json`, the lockfile, the
    /// Vitest config); hashed on base and on every candidate.
    pub toolchain_files: Vec<String>,
    /// The base's toolchain hash, fixed when the plan is pinned.
    pub toolchain: String,
}

impl Plan {
    pub fn pin(command: &str, toolchain_files: &[&str], base: &Path) -> std::io::Result<Self> {
        let mut files: Vec<String> = toolchain_files.iter().map(|f| f.to_string()).collect();
        files.extend(runner_configs().filter(|f| !toolchain_files.contains(&f.as_str())));
        Ok(Self {
            command: command.to_owned(),
            toolchain: toolchain_hash(base, &files)?,
            toolchain_files: files,
        })
    }

    /// [`Plan::shell_line`] for the named test files only.
    pub fn shell_line_for(&self, files: &[String]) -> Result<String, String> {
        let mut line = self.shell_line();
        for file in files {
            // The candidate chose the name. Only a plain path in the tree is taken; it is
            // given as an absolute one, which no runner reads as an option, and quoted, so
            // the shell reads nothing in it.
            let plain = !file.is_empty()
                && !file.contains('\0')
                && file.split('/').all(|part| !matches!(part, "" | "." | ".."));
            if !plain {
                return Err(format!("{file:?}: not a plain relative path"));
            }
            line.push_str(&format!(" '/work/{}'", file.replace('\'', r"'\''")));
        }
        Ok(line)
    }

    /// The shell line the sandbox runs, as root: the pinned command with the JSON
    /// reporter writing to [`REPORT_IN`], and every test worker forked and loading
    /// [`DROP_IN`] first. The exit code is the runner's.
    pub fn shell_line(&self) -> String {
        format!(
            "{} --pool=forks --execArgv=--require={DROP_IN} --reporter=json --outputFile={REPORT_IN}",
            self.command
        )
    }
}

/// More than any lockfile or config needs; the host reads each one whole.
const TOOLCHAIN_BYTES: u64 = 64 << 20;

/// SHA-256 over each toolchain file's name and contents; a missing file counts too.
/// Anything but a plain file is refused: this read runs on the host, and a pipe or a link
/// to a device would never end.
pub fn toolchain_hash(root: &Path, files: &[String]) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    for file in files {
        hash.update(file.as_bytes());
        let path = root.join(file);
        let read = std::fs::symlink_metadata(&path).and_then(|meta| {
            if !meta.file_type().is_file() {
                Err(std::io::Error::other(format!("{file} is not a plain file")))
            } else if meta.len() > TOOLCHAIN_BYTES {
                Err(std::io::Error::other(format!("{file} is too large")))
            } else {
                std::fs::read(&path)
            }
        });
        match read {
            Ok(bytes) => {
                hash.update([1]);
                hash.update((bytes.len() as u64).to_be_bytes());
                hash.update(&bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => hash.update([0]),
            Err(e) => return Err(e),
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum TestStatus {
    Passed,
    Failed(String),
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub command: String,
    pub runner: &'static str,
    pub parser: &'static str,
    pub toolchain: String,
    pub exit_code: i32,
    /// `file::full name` to status. Files are relative to the checkout.
    pub tests: BTreeMap<String, TestStatus>,
    /// Test files that failed to load (an import error, a syntax error), with the reason.
    pub file_errors: BTreeMap<String, String>,
}

/// Parses the runner's JSON report. `None` means there was no readable report.
pub fn parse(plan: &Plan, toolchain: &str, exit_code: i32, report: &str) -> Option<Report> {
    let json: Value = serde_json::from_str(report.trim()).ok()?;
    let mut tests = BTreeMap::new();
    let mut file_errors = BTreeMap::new();
    for file in json["testResults"].as_array()? {
        let name = file["name"].as_str()?;
        let name = name.strip_prefix("/work/").unwrap_or(name).to_owned();
        let asserts = file["assertionResults"].as_array()?;
        let message = file["message"].as_str().unwrap_or_default();
        if asserts.is_empty() && !message.is_empty() {
            file_errors.insert(name.clone(), message.to_owned());
        }
        for a in asserts {
            let status = match a["status"].as_str()? {
                "passed" => TestStatus::Passed,
                "failed" => TestStatus::Failed(
                    a["failureMessages"][0]
                        .as_str()
                        .unwrap_or_default()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                ),
                _ => TestStatus::Skipped,
            };
            tests.insert(format!("{name}::{}", a["fullName"].as_str()?), status);
        }
    }
    Some(Report {
        command: plan.command.clone(),
        runner: RUNNER,
        parser: PARSER,
        toolchain: toolchain.to_owned(),
        exit_code,
        tests,
        file_errors,
    })
}

/// Two reports are evidence about the same thing only when the plan, runner, parser and
/// toolchain match.
pub fn comparable(plan: &Plan, report: &Report) -> Result<(), String> {
    if report.command != plan.command || report.runner != RUNNER || report.parser != PARSER {
        return Err("report was not produced by the pinned plan".into());
    }
    if report.toolchain != plan.toolchain {
        return Err(
            "the candidate changed the test toolchain (manifest, lockfile or test config)".into(),
        );
    }
    Ok(())
}
