//! The sandbox adapter (spec part 17), walking skeleton slice of M2-05: one fresh
//! container per attempt until the M2-04 spike picks the backend.
//!
//! Each attempt gets: no network (`--network none`; only the container's own
//! loopback), no secrets (only the environment the spec names, and never a key that
//! looks like a credential), no capabilities after start, a read-only root, throwaway
//! home and temp, the run's checkout at `/work`, and the broker's per-attempt socket.
//! The forwarder starts as root and relays `127.0.0.1:<port>` to the broker socket;
//! then the command runs as the worker's user, which cannot signal or replace it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const WORKER_UID: u32 = 1000;
pub const FORWARD_PORT: u16 = 4000;
const SOCKET_IN: &str = "/run/factory/broker.sock";
const FORWARDER_IN: &str = "/opt/factory/forwarder";

/// Who the command runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunAs {
    /// The worker's uid with no capabilities: every builder and install.
    #[default]
    Worker,
    /// Root inside the container, with only SETUID, SETGID, KILL and DAC_OVERRIDE, for a
    /// command that
    /// drops untrusted code to [`WORKER_UID`] itself. The verifier uses it: the test
    /// runner stays root and writes the report where the tests cannot reach it, and each
    /// test worker gives up root before any test code runs. Never with a broker.
    RootThenWorker,
}

/// The attempt's broker socket and the forwarder that relays to it.
#[derive(Debug, Clone)]
pub struct BrokerLink {
    pub socket: PathBuf,
    /// The `factory-forwarder` binary on the host, mounted read-only.
    pub forwarder: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Spec {
    pub run: String,
    pub image: String,
    /// The run's own checkout on the host, mounted read-write at `/work`.
    pub workdir: PathBuf,
    /// The way to the broker; `None` for a sandbox with no way out at all (the verifier).
    pub broker: Option<BrokerLink>,
    /// Further read-only mounts: host path and path inside (harness binary, its config).
    pub read_only: Vec<(PathBuf, String)>,
    /// Further read-write mounts: host path and path inside (the verifier's report dir).
    pub writable: Vec<(PathBuf, String)>,
    pub env: Vec<(String, String)>,
    pub command: Vec<String>,
    pub run_as: RunAs,
    pub memory: String,
    pub cpus: String,
    pub pids: u32,
    pub timeout: Duration,
    /// How many bytes the host's disk may lose while this runs. Every mount is a host
    /// directory, so the container's own limits do not cover it. See [`DISK`].
    pub disk: u64,
}

/// The disk an attempt may use up: room for an install and a build of a real repository.
pub const DISK: u64 = 8 << 30;
/// Free space the host always keeps, so the ledger can still be written. No attempt starts
/// below it plus the attempt's own allowance.
const DISK_KEPT: u64 = 2 << 30;
/// Set aside on disk before a run starts and given back before [`reclaim`], which needs
/// room to start a container even when the run left none. A quarter of a smaller allowance.
const RECLAIM_ROOM: u64 = 256 << 20;
/// How much of each output stream is kept. The rest is read and dropped.
const OUTPUT_KEPT: usize = 16 << 20;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SandboxError {
    #[error("environment variable {0} looks like a credential; workers never get secrets")]
    SecretEnv(String),
    #[error("the container runtime is not rootless; launch refused")]
    NotRootless,
    #[error("container runtime: {0}")]
    Runtime(String),
    #[error("a sandbox whose command runs as root gets no broker")]
    RootWithBroker,
    #[error("not enough disk to start an attempt: {free} bytes free, {needed} needed")]
    NoDisk { free: u64, needed: u64 },
    #[error("attempt {run} used up its disk allowance and was torn down")]
    DiskFull {
        run: String,
        stdout: String,
        stderr: String,
    },
    #[error("attempt {run} timed out and was torn down")]
    Timeout {
        run: String,
        /// What the attempt had printed by then: the evidence of why it hung.
        stdout: String,
        stderr: String,
    },
}

#[derive(Debug, Clone)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn looks_secret(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    ["TOKEN", "KEY", "SECRET", "PASSWORD", "CREDENTIAL", "AUTH"]
        .iter()
        .any(|s| k.contains(s))
}

/// The `docker run` arguments for an attempt. Pure, so the isolation it asks for is tested.
pub fn docker_args(spec: &Spec) -> Result<Vec<String>, SandboxError> {
    if let Some((k, _)) = spec.env.iter().find(|(k, _)| looks_secret(k)) {
        return Err(SandboxError::SecretEnv(k.clone()));
    }
    if spec.run_as == RunAs::RootThenWorker && spec.broker.is_some() {
        return Err(SandboxError::RootWithBroker);
    }
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--name",
        &container(&spec.run, &spec.workdir),
        "--network",
        "none",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "SETUID",
        "--cap-add",
        "SETGID",
        "--security-opt",
        "no-new-privileges",
        // Docker makes a tmpfs noexec unless told otherwise. Test suites write stand-in
        // tools (a fake `gh`, a fake `wrangler`) to the temp dir and run them, and /work
        // is writable and executable anyway, so noexec here would only break tests.
        "--tmpfs",
        "/tmp:rw,exec,nosuid,nodev,size=1g",
        "--tmpfs",
        "/home/worker:rw,exec,nosuid,nodev,size=1g",
        "--memory",
        &spec.memory,
        "--cpus",
        &spec.cpus,
        "--pids-limit",
        &spec.pids.to_string(),
        // The kernel stops one file at the whole allowance; the watch in [`run`] counts the
        // rest.
        "--ulimit",
        &format!("fsize={}", spec.disk.min(i64::MAX as u64)),
        "--user",
        "0:0",
        "--workdir",
        "/work",
        "--entrypoint",
        "/bin/sh",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mount = |host: &PathBuf, inside: &str, ro: bool| {
        format!(
            "type=bind,src={},dst={inside}{}",
            host.display(),
            if ro { ",readonly" } else { "" }
        )
    };
    args.extend(["--mount".to_owned(), mount(&spec.workdir, "/work", false)]);
    if let Some(link) = &spec.broker {
        args.extend(["--mount".to_owned(), mount(&link.socket, SOCKET_IN, false)]);
        args.extend([
            "--mount".to_owned(),
            mount(&link.forwarder, FORWARDER_IN, true),
        ]);
    }
    if spec.run_as == RunAs::RootThenWorker {
        // KILL so the root runner can stop its own test workers, which run as the worker.
        // DAC_OVERRIDE so it can write its report on a rootful daemon too, where the host
        // directory's owner is not the container's root. Both go when a worker drops root.
        for cap in ["KILL", "DAC_OVERRIDE"] {
            args.extend(["--cap-add".into(), cap.into()]);
        }
    }
    for (host, inside) in &spec.read_only {
        args.extend(["--mount".to_owned(), mount(host, inside, true)]);
    }
    for (host, inside) in &spec.writable {
        args.extend(["--mount".to_owned(), mount(host, inside, false)]);
    }
    args.extend(["--env".into(), "HOME=/home/worker".into()]);
    for (k, v) in &spec.env {
        args.extend(["--env".into(), format!("{k}={v}")]);
    }
    if spec.image.starts_with("sha256:") {
        args.push("--pull=never".into());
    }
    args.push(spec.image.clone());
    // Forwarder as root, then drop every capability and run the command as the worker.
    let forwarder = match spec.broker {
        Some(_) => format!("{FORWARDER_IN} 127.0.0.1:{FORWARD_PORT} {SOCKET_IN} & sleep 0.2; "),
        None => String::new(),
    };
    let script = match spec.run_as {
        RunAs::Worker => format!(
            "{forwarder}exec setpriv --reuid={WORKER_UID} \
             --regid={WORKER_UID} --clear-groups --inh-caps=-all --no-new-privs -- \"$@\""
        ),
        RunAs::RootThenWorker => "exec \"$@\"".to_owned(),
    };
    args.extend(["-c".into(), script, "sandbox".into()]);
    args.extend(spec.command.iter().cloned());
    Ok(args)
}

/// The container's name: the run's name, then a hash of the directory it works in. Two
/// targets on one host can both have an `issue-7` run, and so can two tests running at
/// once; their run directories differ, so their containers never share a name, and a
/// teardown removes only its own container.
fn container(run: &str, place: &std::path::Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    place.hash(&mut hash);
    format!(
        "factory-{}-{:016x}",
        run.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "-"),
        hash.finish()
    )
}

/// The ID of a local image, which stays the same if a tag is moved to another image.
pub fn image_id(image: &str) -> Result<String, SandboxError> {
    let out = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", "--", image])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| SandboxError::Runtime(e.to_string()))?;
    let id = String::from_utf8_lossy(&out.stdout);
    let id = id.trim();
    if out.status.success()
        && id
            .strip_prefix("sha256:")
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Ok(id.to_owned())
    } else {
        Err(SandboxError::Runtime(
            "cannot read the local image ID".into(),
        ))
    }
}

/// Whether the `SecurityOptions` of `docker info` name the `rootless` option, as in
/// `["name=seccomp,profile=builtin","name=rootless","name=cgroupns"]`.
fn is_rootless(info: &str) -> bool {
    info.contains("rootless")
}

/// Whether the daemon runs rootless (`docker info` security options).
pub fn rootless() -> Result<bool, SandboxError> {
    let out = Command::new("docker")
        .args(["info", "--format", "{{json .SecurityOptions}}"])
        .output()
        .map_err(|e| SandboxError::Runtime(e.to_string()))?;
    Ok(is_rootless(&String::from_utf8_lossy(&out.stdout)))
}

/// The free space a run with this allowance needs before it is started: what [`run`] asks
/// for, and the room it sets aside before it looks.
pub fn room_to_start(disk: u64) -> u64 {
    disk.saturating_add(DISK_KEPT)
        .saturating_add(RECLAIM_ROOM.min(disk / 4))
}

/// Bytes the factory user can still write on the disk that holds `dir`.
pub fn free_disk(dir: &std::path::Path) -> Result<u64, SandboxError> {
    let at = rustix::fs::statvfs(dir)
        .map_err(|e| SandboxError::Runtime(format!("free disk at {}: {e}", dir.display())))?;
    Ok(at.f_bavail.saturating_mul(at.f_frsize))
}

/// What this host can offer the factory right now. Memory and disk are in bytes; CPU is
/// in thousandths of a core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub cpu_milli: u64,
    pub memory_total: u64,
    pub memory_available: u64,
    pub disk_free: u64,
}

/// Reads the host's CPU count, memory and the free disk at `dir` (or its nearest existing
/// parent). A host value that cannot be read is an error, never an unlimited default.
pub fn host(dir: &Path) -> Result<Host, SandboxError> {
    let cpu_milli = std::thread::available_parallelism()
        .map(|cores| cores.get() as u64 * 1000)
        .map_err(|e| SandboxError::Runtime(format!("count CPUs: {e}")))?;
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|e| SandboxError::Runtime(format!("read /proc/meminfo: {e}")))?;
    let (memory_total, memory_available) = parse_meminfo(&meminfo).ok_or_else(|| {
        SandboxError::Runtime("/proc/meminfo is missing MemTotal or MemAvailable".to_owned())
    })?;
    // The runs directory may not exist yet; stat the nearest ancestor that does.
    let mut at = dir.to_path_buf();
    while !at.exists() {
        if !at.pop() {
            at = PathBuf::from(".");
            break;
        }
    }
    let disk_free = free_disk(&at)?;
    Ok(Host {
        cpu_milli,
        memory_total,
        memory_available,
        disk_free,
    })
}

/// Parses `MemTotal` and `MemAvailable` from `/proc/meminfo` text. Both are reported in
/// kB and returned in bytes (kB * 1024). `None` when either line is missing.
fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut available = None;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key != "MemTotal" && key != "MemAvailable" {
            continue;
        }
        let Some(kb) = rest
            .split_whitespace()
            .next()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let bytes = kb * 1024;
        match key {
            "MemTotal" => total = Some(bytes),
            "MemAvailable" => available = Some(bytes),
            _ => {}
        }
    }
    Some((total?, available?))
}

/// Reads a stream to its end and keeps the first `keep` bytes, so a command that prints
/// without end cannot use up the host's memory.
fn capture(mut pipe: impl std::io::Read, keep: usize) -> String {
    let mut kept = Vec::new();
    let mut dropped = false;
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(keep - kept.len());
                kept.extend_from_slice(&chunk[..take]);
                dropped |= take < n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if dropped {
        text.push_str(&format!("\n[output cut after {keep} bytes]\n"));
    }
    text
}

/// Runs one attempt and tears the container down. `require_rootless` is true in the
/// control plane; tests on a rootful daemon pass false.
pub fn run(spec: &Spec, require_rootless: bool) -> Result<Output, SandboxError> {
    if require_rootless && !rootless()? {
        return Err(SandboxError::NotRootless);
    }
    let room = Room::set_aside(spec)?;
    let free = free_disk(&spec.workdir)?;
    let needed = spec.disk.saturating_add(DISK_KEPT);
    if free < needed {
        return Err(SandboxError::NoDisk { free, needed });
    }
    let least = free - spec.disk;
    // A disk that cannot be read counts as full: the limit must hold or the run ends.
    let full = || free_disk(&spec.workdir).map_or(true, |now| now < least);
    let mut child = Command::new("docker")
        .args(docker_args(spec)?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| SandboxError::Runtime(e.to_string()))?;
    let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || pipe.map(|p| capture(p, OUTPUT_KEPT)).unwrap_or_default())
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as _));
    let deadline = std::time::Instant::now() + spec.timeout;
    let (status, full) = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| SandboxError::Runtime(e.to_string()))?
        {
            // Read once more: a command can fill the disk and exit between two looks.
            break (Some(status), full());
        }
        let full = full();
        if full || std::time::Instant::now() > deadline {
            teardown(&spec.run, &spec.workdir);
            let _ = child.kill();
            let _ = child.wait();
            break (None, full);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let run = spec.run.clone();
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    if full {
        // The run's container is gone, so nothing else can take this room first.
        drop(room);
        reclaim(spec);
        return Err(SandboxError::DiskFull {
            run,
            stdout,
            stderr,
        });
    }
    match status {
        Some(status) => Ok(Output {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr,
        }),
        None => Err(SandboxError::Timeout {
            run,
            stdout,
            stderr,
        }),
    }
}

/// A file that holds [`RECLAIM_ROOM`] beside the run's checkout, where no container can
/// reach it. Dropping it gives the room back.
struct Room(PathBuf);

impl Room {
    fn set_aside(spec: &Spec) -> Result<Self, SandboxError> {
        let failed = |e: std::io::Error| SandboxError::Runtime(format!("disk set aside: {e}"));
        let beside = spec.workdir.parent().unwrap_or(&spec.workdir);
        let room = Self(beside.join(format!(".{}.room", container(&spec.run, &spec.workdir))));
        let file = std::fs::File::create(&room.0).map_err(failed)?;
        rustix::fs::fallocate(
            &file,
            rustix::fs::FallocateFlags::empty(),
            0,
            RECLAIM_ROOM.min(spec.disk / 4),
        )
        .map_err(|e| failed(e.into()))?;
        Ok(room)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Empties every directory a run could write, after it went over its disk allowance.
/// What it printed is still kept. The files may belong to a subordinate uid, so a
/// container's root deletes them, as in [`tidy`].
fn reclaim(spec: &Spec) {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--name",
        &container(&format!("{}-reclaim", spec.run), &spec.workdir),
        "--network",
        "none",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "FOWNER",
        "--security-opt",
        "no-new-privileges",
        "--user",
        "0:0",
        "--entrypoint",
        "/bin/sh",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let dirs = std::iter::once(&spec.workdir).chain(spec.writable.iter().map(|(host, _)| host));
    for (n, dir) in dirs.enumerate() {
        args.push("--mount".into());
        args.push(format!("type=bind,src={},dst=/empty/{n}", dir.display()));
    }
    args.push(spec.image.clone());
    args.extend(["-c".into(), "find /empty -mindepth 2 -delete".into()]);
    match Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "factory: could not free the disk {} used: {}",
            spec.run,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => eprintln!("factory: could not free the disk {} used: {e}", spec.run),
    }
}

/// The `docker run` arguments that delete what a finished run no longer needs. Pure, so
/// what it may touch is tested. Under a rootless daemon the worker's files belong to a
/// subordinate uid that the factory user cannot delete, so a container's root does it:
/// with no network, and with nothing mounted but the run's own directory.
pub fn tidy_args(run: &str, image: &str, run_dir: &std::path::Path) -> Vec<String> {
    [
        "run",
        "--rm",
        "--name",
        &container(&format!("{run}-tidy"), run_dir),
        "--network",
        "none",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "FOWNER",
        "--security-opt",
        "no-new-privileges",
        "--user",
        "0:0",
        "--mount",
        &format!("type=bind,src={},dst=/run-dir", run_dir.display()),
        "--entrypoint",
        "/bin/sh",
        image,
        "-c",
        "cd /run-dir && rm -rf deps v-base v-cand v-alone v-proof v-*.factory v-*.git v-*.index .*.room \
         && if [ -d checkout ]; then find checkout -name node_modules -prune -exec rm -rf {} +; fi",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Deletes the dependency trees of a finished run and keeps its evidence: the private
/// Git directory, the worker's checkout, the transcript and the verifier's reports.
pub fn tidy(run: &str, image: &str, run_dir: &std::path::Path) -> Result<(), SandboxError> {
    let out = Command::new("docker")
        .args(tidy_args(run, image, run_dir))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| SandboxError::Runtime(e.to_string()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(SandboxError::Runtime(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}

/// Removes every container a run whose process died may have left behind: its build, and
/// each step before and after. Their names differ, so each is known by what it mounts, which
/// is always something in the run's own directory.
pub fn end_run(run: &str, run_dir: &std::path::Path) -> Result<(), SandboxError> {
    let docker = |args: &[&str]| -> Result<String, SandboxError> {
        let out = Command::new("docker")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| SandboxError::Runtime(e.to_string()))?;
        if !out.status.success() {
            return Err(SandboxError::Runtime(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    end_containers(run, run_dir, &docker)
}

fn end_containers(
    run: &str,
    run_dir: &std::path::Path,
    docker: &dyn Fn(&[&str]) -> Result<String, SandboxError>,
) -> Result<(), SandboxError> {
    // Docker names the real place of a mount.
    let run_dir = run_dir
        .canonicalize()
        .map_err(|e| SandboxError::Runtime(format!("{}: {e}", run_dir.display())))?;
    let name = format!("name=^factory-{run}-");
    for id in docker(&["ps", "-aq", "--no-trunc", "--filter", &name])?.lines() {
        let format = "{{range .Mounts}}{{println .Source}}{{end}}";
        let mounts = match docker(&["inspect", "--format", format, id]) {
            Ok(mounts) => mounts,
            // It may have ended by itself in between; then there is nothing left to remove.
            // Any other failure says nothing about it, and it may still run.
            Err(e) => {
                let there = docker(&["ps", "-aq", "--no-trunc", "--filter", &format!("id={id}")])?;
                match there.trim().is_empty() {
                    true => continue,
                    false => return Err(e),
                }
            }
        };
        if mounts
            .lines()
            .any(|m| std::path::Path::new(m).starts_with(&run_dir))
        {
            docker(&["rm", "-f", id])?;
        }
    }
    Ok(())
}

/// Removes the attempt's container and its whole process tree.
pub fn teardown(run: &str, workdir: &std::path::Path) {
    let _ = Command::new("docker")
        .args(["rm", "-f", &container(run, workdir)])
        .output();
}

#[cfg(test)]
mod tests {
    use super::{SandboxError, capture, end_containers, is_rootless, parse_meminfo};

    /// A rootless daemon lists the `rootless` security option; a rootful one does not.
    /// Output that cannot be read is answered as rootful.
    #[test]
    fn rootless_is_read_from_the_security_options() {
        let rootless = r#"["name=seccomp,profile=builtin","name=rootless","name=cgroupns"]"#;
        assert!(is_rootless(rootless));
        let rootless_apparmor =
            r#"["name=apparmor","name=seccomp,profile=builtin","name=rootless","name=cgroupns"]"#;
        assert!(is_rootless(rootless_apparmor));

        let rootful = r#"["name=seccomp,profile=builtin","name=cgroupns"]"#;
        assert!(!is_rootless(rootful));
        let rootful_plain = "[name=apparmor name=seccomp,profile=default name=cgroupns]";
        assert!(!is_rootless(rootful_plain));

        // Malformed: an empty answer, a daemon connection error and a truncated
        // JSON array. None contains the rootless option, so the launch is refused.
        for malformed in [
            "",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
            r#"["name=seccomp,profile=builtin","name=root"#,
        ] {
            assert!(!is_rootless(malformed), "{malformed:?}");
        }
    }

    #[test]
    fn meminfo_is_read() {
        let sample = "\
MemTotal:       16384000 kB
MemFree:        10000000 kB
MemAvailable:    7340032 kB
HugePages_Total:       0
";
        assert_eq!(
            parse_meminfo(sample),
            Some((16_384_000 * 1024, 7_340_032 * 1024))
        );
        let missing = "MemTotal:       16384000 kB\nMemFree:        10000000 kB\n";
        assert_eq!(parse_meminfo(missing), None);
    }

    /// Only a container that is gone may be passed over.
    #[test]
    fn a_container_docker_cannot_look_at_is_not_taken_for_gone() {
        let dir = tempfile::tempdir().unwrap();
        for gone in [true, false] {
            let docker = |args: &[&str]| match args[0] {
                "ps" if gone && args[4].starts_with("id=") => Ok(String::new()),
                "ps" => Ok("c1\n".to_owned()),
                _ => Err(SandboxError::Runtime("daemon is busy".into())),
            };
            let ended = end_containers("issue-7", dir.path(), &docker);
            assert_eq!(ended.is_ok(), gone, "{ended:?}");
        }
    }

    #[test]
    fn endless_output_is_read_to_the_end_but_not_kept() {
        let mut long = std::io::Read::take(std::io::repeat(b'y'), 1 << 20);
        let text = capture(&mut long, 100);
        assert!(text.starts_with(&"y".repeat(100)));
        assert!(text.ends_with("[output cut after 100 bytes]\n"), "{text}");
        assert_eq!(
            long.limit(),
            0,
            "the pipe is drained, so the command never blocks"
        );
        assert_eq!(capture(&b"short"[..], 100), "short");
    }
}
