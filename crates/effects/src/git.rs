//! Pushing the verified candidate to the factory fork (M2-10, skeleton slice; the
//! `factory/wip/*` checkpoints stay in M2-10).
//!
//! Git runs on the control plane's own Git directory, which no sandbox mounts, with
//! hooks, fsmonitor and system config off. A worker can edit the work tree but never
//! the config, hooks or refs that this push reads. The token never appears in argv: it goes in through `GIT_CONFIG_*`
//! environment variables as an HTTP header, and only into this process's children.

use std::path::PathBuf;
use std::process::Command;

use github_app::Credential;
use ledger::{Check, Destination, EffectIntent, Sent};

pub struct ForkPush {
    /// The control plane's Git directory that holds the candidate commit. It must be
    /// one no sandbox has mounted: the push runs with its config and the fork token.
    pub git_dir: PathBuf,
    /// The fork's URL, for example `https://github.com/<fork owner>/guia-la.git`.
    pub fork_url: String,
    pub branch: String,
    /// The commit the branch must hold now, for a push on top of an earlier candidate. A
    /// plain push would make a deleted branch again, or undo a reset. The candidate must be
    /// a child of it: with this, Git no longer refuses a push that drops commits.
    pub onto: Option<String>,
    /// What signs in to the fork and to nothing else, or `None` (a local URL in tests).
    pub token: Option<Credential>,
}

impl ForkPush {
    /// `git` outside any repository; [`Self::send`] adds the one it pushes from.
    fn git(&self, args: &[&str]) -> Result<Command, String> {
        let mut cmd = Command::new("git");
        cmd.current_dir("/")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                // A connection that stands still for two minutes ends; Git itself would wait
                // for ever.
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=120",
            ])
            .args(args);
        if let Some(token) = &self.token {
            let basic = base64(&format!("x-access-token:{}", token.token()?));
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("AUTHORIZATION: basic {basic}"),
                );
        }
        Ok(cmd)
    }

    fn remote_head(&self) -> Result<Option<String>, String> {
        let out = self
            .git(&[
                "ls-remote",
                &self.fork_url,
                &format!("refs/heads/{}", self.branch),
            ])?
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr)
                .lines()
                .next()
                .unwrap_or("ls-remote failed")
                .to_owned());
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .map(str::to_owned))
    }
}

impl Destination for ForkPush {
    fn check(&self, intent: &EffectIntent) -> Check {
        match self.remote_head() {
            Ok(Some(head)) if head == intent.bindings.candidate_commit => Check::Found(head),
            Ok(_) => Check::NotFound,
            Err(e) => Check::Unreadable(e),
        }
    }

    fn send(&self, intent: &EffectIntent) -> Sent {
        let refspec = format!(
            "{}:refs/heads/{}",
            intent.bindings.candidate_commit, self.branch
        );
        let git_dir = format!("--git-dir={}", self.git_dir.display());
        let lease = self
            .onto
            .as_ref()
            .map(|c| format!("--force-with-lease=refs/heads/{}:{c}", self.branch));
        let mut args = vec![git_dir.as_str(), "push", "--porcelain"];
        args.extend(lease.as_deref());
        args.extend([self.fork_url.as_str(), refspec.as_str()]);
        let mut push = match self.git(&args) {
            Ok(push) => push,
            Err(e) => {
                return Sent::DefiniteFailure(format!("no token, so nothing was pushed: {e}"));
            }
        };
        match push.output() {
            Ok(out) if out.status.success() => Sent::Applied {
                destination_ref: Some(intent.bindings.candidate_commit.clone()),
            },
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout).into_owned()
                    + &String::from_utf8_lossy(&out.stderr);
                // A refusal the remote stated is definite; anything else may or may not
                // have landed, and the ledger reconciles it with `check`.
                if text.contains("[rejected]")
                    || text.contains("[remote rejected]")
                    || text.contains("denied")
                {
                    Sent::DefiniteFailure(
                        text.lines()
                            .find(|l| l.contains("rejected") || l.contains("denied"))
                            .unwrap_or_default()
                            .to_owned(),
                    )
                } else {
                    Sent::Unknown(text.lines().last().unwrap_or("push failed").to_owned())
                }
            }
            Err(e) => Sent::DefiniteFailure(format!("git did not start: {e}")),
        }
    }
}

fn base64(input: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.as_bytes().chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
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
        let out = super::ForkPush {
            git_dir: "/".into(),
            fork_url: url.clone(),
            branch: "b".into(),
            onto: None,
            token: None,
        }
        .git(&args)
        .unwrap()
        .output()
        .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("too slow"));
        assert!(began.elapsed().as_secs() < 30);
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(super::base64("f"), "Zg==");
        assert_eq!(super::base64("fo"), "Zm8=");
        assert_eq!(super::base64("foo"), "Zm9v");
        assert_eq!(
            super::base64("x-access-token:abc"),
            "eC1hY2Nlc3MtdG9rZW46YWJj"
        );
    }
}
