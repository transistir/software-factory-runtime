//! Whether a head the factory did not push is its candidate with the base branch merged in
//! and nothing else, as GitHub's "Update branch" button makes it. Git's own objects decide,
//! never who GitHub or the commit says wrote it.

use std::path::Path;

/// The most updates in a row that are followed back to the candidate.
const UPDATES: usize = 20;

/// Why a head is not accepted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It holds something else.
    Differs,
    /// It could not be checked, and why, in words that may stand on the pull request.
    Unread(&'static str),
}

/// Fetches the head of pull request `pr` and the base branch into the factory's own Git
/// directory, and accepts `head` only if it is `candidate` with the base branch merged into
/// it, once or several times: every commit on the way has two parents, the earlier one of
/// these and a commit of the base branch, and exactly the tree Git makes of the two without
/// a conflict. The accepted commits are returned, newest first.
pub(crate) fn accept(
    git_dir: &Path,
    url: &str,
    pr: u64,
    base_branch: &str,
    candidate: &str,
    head: &str,
) -> Result<Vec<String>, Refused> {
    let fetched = run(
        git_dir,
        &[
            "fetch",
            "-q",
            "--no-tags",
            url,
            &format!("+refs/pull/{pr}/head:refs/factory/head"),
            &format!("+refs/heads/{base_branch}:refs/factory/base"),
        ],
    );
    if fetched.is_none_or(|(code, _)| code != 0) {
        return Err(Refused::Unread("The factory could not fetch it."));
    }
    let mut commit = head.to_owned();
    let mut accepted = Vec::new();
    for _ in 0..UPDATES {
        if commit == candidate {
            return Ok(accepted);
        }
        let Some((0, text)) = run(git_dir, &["cat-file", "commit", &commit]) else {
            return Err(Refused::Unread("The factory could not read it."));
        };
        // The header alone: a message may hold lines that look like it.
        let header = || text.lines().take_while(|l| !l.is_empty());
        let tree = header().find_map(|l| l.strip_prefix("tree "));
        let parents: Vec<&str> = header().filter_map(|l| l.strip_prefix("parent ")).collect();
        let (Some(tree), [first, second]) = (tree, &parents[..]) else {
            return Err(Refused::Differs);
        };
        match is_ancestor(git_dir, second, "refs/factory/base") {
            Some(true) => {}
            Some(false) => return Err(Refused::Differs),
            None => return Err(Refused::Unread("The factory could not read it.")),
        }
        match run(git_dir, &["merge-tree", "--write-tree", first, second]) {
            Some((0, merged)) if merged.lines().next() == Some(tree) => {}
            // A conflict ends with 1.
            Some((0 | 1, _)) => return Err(Refused::Differs),
            _ => {
                return Err(Refused::Unread(
                    "The factory could not compute the merge; it needs Git 2.38 or newer.",
                ));
            }
        }
        let first = (*first).to_owned();
        accepted.push(std::mem::replace(&mut commit, first));
    }
    Err(Refused::Differs)
}

/// Whether `older` is `newer` or part of its history. `None` when Git cannot tell.
pub(crate) fn is_ancestor(git_dir: &Path, older: &str, newer: &str) -> Option<bool> {
    match run(git_dir, &["merge-base", "--is-ancestor", older, newer])?.0 {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// The exit code and output of Git on `git_dir`, with no work tree and no index: no
/// attribute in either changes how two commits merge.
fn run(git_dir: &Path, args: &[&str]) -> Option<(i32, String)> {
    let out = adapters::git::command()
        .arg(format!("--git-dir={}", git_dir.display()))
        .args(args)
        .current_dir(git_dir)
        .env("GIT_INDEX_FILE", git_dir.join("no-index"))
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    Some((out.status.code()?, text))
}
