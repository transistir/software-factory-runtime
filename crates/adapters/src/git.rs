//! How the control plane runs Git on the host. Work trees hold what a worker or a
//! candidate wrote, so a Git process here gets none of the ways a tree or the user's own
//! configuration could make it run something, and none of the factory's credentials.

use std::process::Command;

/// `git` with no hooks, no file-system monitor, no system or user configuration, and no
/// environment variable that looks like a credential. Callers that read a work tree also
/// pass `--ignore-submodules=all`, because Git runs a nested repository's own filters.
pub fn command() -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.excludesFile=/dev/null",
        // No housekeeping in the background: a detached `git maintenance` would still
        // be writing lock files under .git when the caller chmods or copies the tree.
        "-c",
        "maintenance.auto=false",
        "-c",
        "gc.auto=0",
        // A connection that stands still for two minutes ends; Git itself would wait for ever.
        "-c",
        "http.lowSpeedLimit=1",
        "-c",
        "http.lowSpeedTime=120",
    ])
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env_remove("GIT_DIR")
    .env_remove("GIT_WORK_TREE")
    .env_remove("GIT_INDEX_FILE");
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        // Config passed in the environment (GIT_CONFIG_COUNT, GIT_CONFIG_KEY_n and
        // GIT_CONFIG_VALUE_n, GIT_CONFIG_PARAMETERS) is the host's, not the factory's;
        // dropping only the keys would leave a count that git refuses to parse.
        if name.starts_with("GIT_CONFIG_")
            && name != "GIT_CONFIG_NOSYSTEM"
            && name != "GIT_CONFIG_GLOBAL"
            || ["TOKEN", "KEY", "SECRET", "PASSWORD", "CREDENTIAL"]
                .iter()
                .any(|s| name.contains(s))
        {
            cmd.env_remove(&key);
        }
    }
    cmd
}

#[cfg(test)]
mod tests {
    /// A server that takes the connection and never answers.
    #[test]
    fn a_stalled_connection_ends() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x.git", silent.local_addr().unwrap());
        let began = std::time::Instant::now();
        // The same limit, with a shorter time.
        let args = ["-c", "http.lowSpeedTime=1", "ls-remote", &url];
        let out = super::command().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("too slow"));
        assert!(began.elapsed().as_secs() < 30);
    }
}
