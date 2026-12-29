//! The harness adapter (spec part 13; M2-02), walking skeleton slice: OpenCode with
//! one fixed model from policy, inside the attempt's sandbox. The model is reached only
//! through the broker route, by the forwarder on the sandbox's loopback; OpenCode holds
//! no key (the broker drops whatever it sends and adds its own).
//!
//! The worker's report is an untrusted claim. What changed is read by the control plane
//! from the checkout afterwards ([`changed_paths`]), with Git hooks and filters off, and
//! the verifier reruns the tests itself.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sandbox::{FORWARD_PORT, SandboxError, Spec};
use serde_json::{Value, json};

const HARNESS_IN: &str = "/opt/factory/opencode";
const CONFIG_IN: &str = "/opt/factory/opencode.json";
/// The target's own instructions; OpenCode skips the entry when there is no such file.
const AGENTS_IN: &str = "/work/AGENTS.md";
/// The provider id in OpenCode's config; the model is `factory/<model>`.
const PROVIDER: &str = "factory";

/// One build attempt.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub run: String,
    pub image: String,
    pub workdir: PathBuf,
    pub broker_socket: PathBuf,
    pub forwarder: PathBuf,
    /// The OpenCode binary on the host (a pinned version), mounted read-only.
    pub opencode: PathBuf,
    /// Where to write the attempt's OpenCode config on the host.
    pub scratch: PathBuf,
    pub route: String,
    pub model: String,
    pub prompt: String,
    pub timeout: Duration,
    /// The disk the attempt may use up; `sandbox::DISK` on a factory host.
    pub disk: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The harness finished. `text` is its last message, an untrusted claim.
    Finished {
        text: String,
        events: usize,
    },
    /// The harness exited with an error.
    Failed {
        exit_code: i32,
        detail: String,
    },
    TimedOut,
    /// It used up its disk allowance.
    DiskFull,
}

/// The OpenCode config for one attempt: one provider, the broker route, one model, no
/// sharing, no updates. The key is a placeholder the broker replaces. `instructions` brings
/// back the target's `AGENTS.md`, which [`env`] turns off with the rest of its config.
pub fn config(route: &str, model: &str) -> Value {
    json!({
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            PROVIDER: {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Factory broker",
                "options": {
                    "baseURL": format!("http://127.0.0.1:{FORWARD_PORT}/r/{route}/v1"),
                    "apiKey": "set-by-the-broker",
                },
                "models": { model: { "name": model } },
            }
        },
        "model": format!("{PROVIDER}/{model}"),
        "small_model": format!("{PROVIDER}/{model}"),
        "autoupdate": false,
        "share": "disabled",
        "instructions": [AGENTS_IN],
    })
}

/// OpenCode's environment. A target's image may point the XDG directories at places of its
/// own (guia-la's sends the cache to `/opt/cache`, for pnpm), and the sandbox's root is
/// read-only, so OpenCode gets writable ones in the throwaway home whatever the image says.
/// Commands the worker runs inherit these: its pnpm does not see `/opt/cache`, which is fine
/// while the dependencies stay as they were installed before it starts.
///
/// The target's `opencode.json` and `.opencode/` are ignored: they are read after the
/// factory's config and would override its agent, permissions and model. The
/// variables that name other places for OpenCode's config are set here too, because the
/// image could set them (checked in 1.19.6; look again when the version changes). Empty
/// means unset for some; the others need a real path, or OpenCode falls back to `/work` or
/// to the image's `/etc/opencode`.
fn env() -> Vec<(String, String)> {
    [
        ("OPENCODE_CONFIG", CONFIG_IN),
        ("OPENCODE_DISABLE_PROJECT_CONFIG", "1"),
        ("OPENCODE_CONFIG_CONTENT", ""),
        ("OPENCODE_CONFIG_DIR", "/home/worker/.config/opencode"),
        ("OPENCODE_PERMISSION", ""),
        ("OPENCODE_TEST_HOME", "/home/worker"),
        (
            "OPENCODE_TEST_MANAGED_CONFIG_DIR",
            "/home/worker/.config/opencode-managed",
        ),
        ("XDG_CACHE_HOME", "/home/worker/.cache"),
        ("XDG_CONFIG_HOME", "/home/worker/.config"),
        ("XDG_DATA_HOME", "/home/worker/.local/share"),
        ("XDG_STATE_HOME", "/home/worker/.local/state"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .to_vec()
}

/// The sandbox spec for the attempt; writes the config into `scratch`.
pub fn spec(a: &Attempt) -> std::io::Result<Spec> {
    let config_path = a.scratch.join("opencode.json");
    std::fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config(&a.route, &a.model))?,
    )?;
    Ok(Spec {
        run: a.run.clone(),
        image: a.image.clone(),
        workdir: a.workdir.clone(),
        broker: Some(sandbox::BrokerLink {
            socket: a.broker_socket.clone(),
            forwarder: a.forwarder.clone(),
        }),
        read_only: vec![
            (a.opencode.clone(), HARNESS_IN.into()),
            (config_path, CONFIG_IN.into()),
        ],
        writable: vec![],
        env: env(),
        command: vec![
            HARNESS_IN.into(),
            "run".into(),
            "--format".into(),
            "json".into(),
            "--pure".into(),
            "--auto".into(),
            "--model".into(),
            format!("{PROVIDER}/{}", a.model),
            a.prompt.clone(),
        ],
        run_as: sandbox::RunAs::Worker,
        memory: "4g".into(),
        cpus: "2".into(),
        pids: 1024,
        timeout: a.timeout,
        disk: a.disk,
    })
}

/// Reads OpenCode's JSON event lines: how many there were and the last text.
pub fn read_events(stdout: &str) -> (usize, String) {
    let events: Vec<Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let text = events
        .iter()
        .rev()
        .find_map(|e| e["part"]["text"].as_str().or(e["text"].as_str()))
        .unwrap_or_default()
        .to_owned();
    (events.len(), text)
}

/// The harness's whole output, kept in the attempt's scratch directory however the
/// attempt ended. It is the worker's claim, for a person to read; no rule reads it.
pub const TRANSCRIPT: &str = "transcript.jsonl";
pub const HARNESS_STDERR: &str = "harness-stderr.txt";

fn keep(a: &Attempt, stdout: &str, stderr: &str) -> Result<(), SandboxError> {
    for (name, text) in [(TRANSCRIPT, stdout), (HARNESS_STDERR, stderr)] {
        std::fs::write(a.scratch.join(name), text)
            .map_err(|e| SandboxError::Runtime(format!("{name}: {e}")))?;
    }
    Ok(())
}

/// Runs the attempt in its sandbox and keeps its transcript.
pub fn run(a: &Attempt, require_rootless: bool) -> Result<Outcome, SandboxError> {
    let spec = spec(a).map_err(|e| SandboxError::Runtime(e.to_string()))?;
    let ended = sandbox::run(&spec, require_rootless);
    match &ended {
        Ok(out) => keep(a, &out.stdout, &out.stderr)?,
        Err(
            SandboxError::Timeout { stdout, stderr, .. }
            | SandboxError::DiskFull { stdout, stderr, .. },
        ) => keep(a, stdout, stderr)?,
        Err(_) => {}
    }
    match ended {
        Ok(out) if out.exit_code == 0 => {
            let (events, text) = read_events(&out.stdout);
            Ok(Outcome::Finished { text, events })
        }
        Ok(out) => Ok(Outcome::Failed {
            exit_code: out.exit_code,
            detail: out
                .stderr
                .lines()
                .rev()
                .take(5)
                .collect::<Vec<_>>()
                .join(" | "),
        }),
        Err(SandboxError::Timeout { .. }) => Ok(Outcome::TimedOut),
        Err(SandboxError::DiskFull { .. }) => Ok(Outcome::DiskFull),
        Err(e) => Err(e),
    }
}

/// The files the attempt changed in `work_tree`, read by the control plane with hooks,
/// fsmonitor, external diff and filters off.
///
/// `git_dir` is the control plane's own Git directory, kept outside anything a sandbox
/// mounts. The worker can only write the work tree, so it cannot commit, move `HEAD`,
/// mark files unchanged or rewrite the config that the control plane's Git reads; a
/// change it makes always shows up here.
pub fn changed_paths(git_dir: &Path, work_tree: &Path) -> std::io::Result<Vec<String>> {
    let out = crate::git::command()
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .args(["-c", "diff.external="])
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
            // Git runs a nested repository's own filters when it looks inside one.
            "--ignore-submodules=all",
        ])
        .current_dir(work_tree)
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|e| e.len() > 3)
        .map(|e| String::from_utf8_lossy(&e[3..]).into_owned())
        .collect())
}
