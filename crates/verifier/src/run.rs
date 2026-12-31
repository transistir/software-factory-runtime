//! Running the pinned plan in the verifier sandbox: no network and no broker at all.
//! The caller gives a fresh copy of the exact tree to check (the base, the candidate,
//! or the base with the candidate's test files); nothing from the builder's checkout
//! is reused, and the toolchain is hashed from that copy.

use std::path::{Component, Path};
use std::time::Duration;

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use sandbox::{RunAs, SandboxError, Spec, WORKER_UID};

use crate::runner::{self, DROP_IN, Plan, REPORT_IN, Report};

/// The script each test worker loads first; see [`DROP_IN`].
pub const DROP: &str = include_str!("drop.cjs");

/// Runs the plan on `tree`. `Ok(None)` means the runner left no readable report.
///
/// The runner runs as root in the sandbox and writes its report to a host directory
/// that only root opens, next to the tree; every test worker loads `drop.cjs` and gives
/// up root first. So the candidate's tests and code run as the worker and cannot
/// rewrite the report, signal the runner or write to its output. They still run inside
/// the worker that reports their results, which is where the runner's trust ends.
pub fn run_plan(
    plan: &Plan,
    tree: &Path,
    run: &str,
    image: &str,
    timeout: Duration,
    require_rootless: bool,
    disk: u64,
) -> Result<Option<Report>, SandboxError> {
    let line = plan.shell_line();
    run_line(
        plan,
        line,
        tree,
        run,
        image,
        timeout,
        require_rootless,
        disk,
    )
}

/// [`run_plan`] for the named test files only, for a tree whose other results nobody reads.
/// The runner takes each name as a filter, so it may run more files than named, never
/// none of them for the whole suite: an empty list is refused.
#[allow(clippy::too_many_arguments)]
pub fn run_files(
    plan: &Plan,
    files: &[String],
    tree: &Path,
    run: &str,
    image: &str,
    timeout: Duration,
    require_rootless: bool,
    disk: u64,
) -> Result<Option<Report>, SandboxError> {
    if files.is_empty() {
        return Err(SandboxError::Runtime("no test file named".into()));
    }
    let line = plan.shell_line_for(files).map_err(SandboxError::Runtime)?;
    run_line(
        plan,
        line,
        tree,
        run,
        image,
        timeout,
        require_rootless,
        disk,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_line(
    plan: &Plan,
    line: String,
    tree: &Path,
    run: &str,
    image: &str,
    timeout: Duration,
    require_rootless: bool,
    disk: u64,
) -> Result<Option<Report>, SandboxError> {
    let toolchain = runner::toolchain_hash(tree, &plan.toolchain_files)
        .map_err(|e| SandboxError::Runtime(e.to_string()))?;
    let report_dir = beside(tree, "report")?;
    let factory_dir = beside(tree, "factory")?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&report_dir)
        .map_err(io)?;
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(&factory_dir)
        .map_err(io)?;
    let drop = factory_dir.join("drop.cjs");
    std::fs::write(
        &drop,
        DROP.replace("__WORKER_UID__", &WORKER_UID.to_string()),
    )
    .map_err(io)?;
    std::fs::set_permissions(&drop, std::fs::Permissions::from_mode(0o644)).map_err(io)?;
    let report_parent = Path::new(REPORT_IN).parent().unwrap_or(Path::new("/"));
    let spec = Spec {
        run: run.to_owned(),
        image: image.to_owned(),
        workdir: tree.to_owned(),
        broker: None,
        read_only: vec![(drop, DROP_IN.into())],
        writable: vec![(report_dir.clone(), report_parent.display().to_string())],
        env: vec![
            ("CI".into(), "1".into()),
            // pnpm runs as root here and would otherwise start an install, with the
            // candidate's scripts, when a workspace manifest differs from node_modules.
            ("pnpm_config_verify_deps_before_run".into(), "false".into()),
            // The tree and its fresh repository belong to the factory user, and the test
            // workers run as the worker's uid, so git would refuse the repository as
            // owned by someone else. Trusted as command-line config, which git honours
            // for safe.directory; repository config cannot set it.
            (
                "GIT_CONFIG_PARAMETERS".into(),
                "'safe.directory'='*'".into(),
            ),
        ],
        command: vec!["sh".into(), "-c".into(), line],
        run_as: RunAs::RootThenWorker,
        memory: "4g".into(),
        cpus: "2".into(),
        pids: 2048,
        timeout,
        disk,
    };
    let out = sandbox::run(&spec, require_rootless)?;
    let report = report_dir.join("report.json");
    let text = match std::fs::symlink_metadata(&report) {
        Ok(meta) if meta.file_type().is_file() => std::fs::read_to_string(&report).ok(),
        _ => None,
    };
    Ok(text.and_then(|t| runner::parse(plan, &toolchain, out.exit_code, &t)))
}

/// A fresh directory next to `tree` (`<tree>.<what>`), for this run only.
fn beside(tree: &Path, what: &str) -> Result<std::path::PathBuf, SandboxError> {
    let name = tree
        .file_name()
        .ok_or_else(|| SandboxError::Runtime(format!("{} has no name", tree.display())))?;
    let dir = tree.with_file_name(format!("{}.{what}", name.to_string_lossy()));
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            std::fs::remove_dir_all(&dir).map_err(io)?
        }
        Ok(_) => std::fs::remove_file(&dir).map_err(io)?,
        Err(_) => {}
    }
    Ok(dir)
}

fn io(e: std::io::Error) -> SandboxError {
    SandboxError::Runtime(e.to_string())
}

/// Copies the candidate's reproducing test files into a copy of the base, for the proof
/// run. A path that leaves the tree, or a file that is a symlink, is refused.
pub fn add_test_files(candidate: &Path, tree: &Path, files: &[String]) -> std::io::Result<()> {
    for file in files {
        let rel = Path::new(file);
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(std::io::Error::other(format!(
                "{file}: not a plain relative path"
            )));
        }
        let from = candidate.join(rel);
        if std::fs::symlink_metadata(&from)?.file_type().is_symlink() {
            return Err(std::io::Error::other(format!("{file}: is a symlink")));
        }
        let to = tree.join(rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&from, &to)?;
    }
    Ok(())
}
