//! Reading a pull request the factory opened: its state and the checks on a commit. All
//! of it is public on a public repository. Job logs are not, and nothing here reads them.

use std::collections::BTreeMap;

use runtime::follow_up::{Check, Comment, Place, State};
use serde_json::Value;

use crate::github::{Get, pages};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub open: bool,
    pub merged: bool,
    /// Whether it can be merged into its base without a conflict. `None` while GitHub works
    /// that out, for example after the base moved.
    pub mergeable: Option<bool>,
    /// The commit the pull request shows now.
    pub head: String,
}

pub fn pull(api: &dyn Get, repo: &str, number: u64) -> Result<Pull, String> {
    let body = api.get(&format!("/repos/{repo}/pulls/{number}"))?;
    let read = || {
        Some(Pull {
            open: body["state"].as_str()? == "open",
            merged: body["merged"].as_bool()?,
            mergeable: body["mergeable"].as_bool(),
            head: body["head"]["sha"].as_str()?.to_owned(),
        })
    };
    read().ok_or_else(|| format!("pull request #{number} of {repo} is malformed"))
}

/// What decides whether an open pull request can be recommended for merging now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeState {
    pub open: bool,
    pub head: String,
    pub base_branch: String,
    /// The newest commit of the base branch.
    pub base_tip: String,
    /// As in [`Pull`].
    pub mergeable: Option<bool>,
}

/// One answer for all of it, so that the head and the base are of the same moment.
pub fn merge_state(api: &dyn Get, repo: &str, number: u64) -> Result<MergeState, String> {
    const QUERY: &str = "
        query($owner: String!, $name: String!, $number: Int!) {
          repository(owner: $owner, name: $name) {
            pullRequest(number: $number) {
              state headRefOid mergeable baseRef { name target { oid } }
            }
          }
        }";
    let malformed = || format!("the merge state of #{number} of {repo} is malformed");
    let (owner, name) = repo.split_once('/').ok_or_else(malformed)?;
    let variables = serde_json::json!({ "owner": owner, "name": name, "number": number });
    let body = api.graphql(QUERY, variables)?;
    if body.get("errors").is_some() {
        return Err(format!(
            "GitHub could not read the merge state of #{number} of {repo}"
        ));
    }
    let pr = &body["data"]["repository"]["pullRequest"];
    let read = || {
        Some(MergeState {
            open: pr["state"].as_str()? == "OPEN",
            head: pr["headRefOid"].as_str()?.to_owned(),
            base_branch: pr["baseRef"]["name"].as_str()?.to_owned(),
            base_tip: pr["baseRef"]["target"]["oid"].as_str()?.to_owned(),
            mergeable: match pr["mergeable"].as_str()? {
                "MERGEABLE" => Some(true),
                "CONFLICTING" => Some(false),
                "UNKNOWN" => None,
                _ => return None,
            },
        })
    };
    read().ok_or_else(malformed)
}

/// Whether the workflows of the pull request at `head` ran together with `tip`, the newest
/// commit of the base branch. GitHub tests a pull request merged into its base, but reports on
/// the head alone and does not run again when the base moves. So every run must have been
/// created after the base moved to `tip`. A run started again keeps its date, and rightly:
/// it tests the old merge again. What cannot be told counts as not seen.
pub fn ci_saw_base(
    api: &dyn Get,
    repo: &str,
    head: &str,
    branch: &str,
    tip: &str,
) -> Result<bool, String> {
    let path = format!("/repos/{repo}/activity?ref=refs/heads/{branch}&per_page=1");
    let moves = api.get(&path)?;
    let newest = moves
        .as_array()
        .ok_or_else(|| format!("{path}: no list of moves"))?
        .first();
    let Some(moved_at) = newest
        .filter(|m| m["after"] == tip)
        .and_then(|m| m["timestamp"].as_str())
    else {
        return Ok(false);
    };
    let path =
        format!("/repos/{repo}/actions/runs?head_sha={head}&event=pull_request&per_page=100");
    let body = api.get(&path)?;
    let runs = body["workflow_runs"]
        .as_array()
        .ok_or_else(|| format!("{path}: no list of runs"))?;
    // Both dates are UTC in one format, so their text sorts as they do.
    Ok(!runs.is_empty()
        && body["total_count"].as_u64() == Some(runs.len() as u64)
        && runs
            .iter()
            .all(|r| r["created_at"].as_str().is_some_and(|at| at > moved_at)))
}

pub struct ReviewThread {
    /// The REST id of the first comment, which identifies the thread in the diff.
    pub root: u64,
    pub resolved: bool,
    pub outdated: bool,
    pub path: String,
    pub line: Option<u64>,
}

/// The REST comments list does not include thread resolution.
pub fn review_threads(api: &dyn Get, repo: &str, number: u64) -> Result<Vec<ReviewThread>, String> {
    const QUERY: &str = "
        query($owner: String!, $name: String!, $number: Int!, $after: String) {
          repository(owner: $owner, name: $name) {
            pullRequest(number: $number) {
              reviewThreads(first: 100, after: $after) {
                pageInfo { hasNextPage endCursor }
                nodes {
                  isResolved isOutdated path line
                  comments(first: 1) { nodes { fullDatabaseId replyTo { fullDatabaseId } } }
                }
              }
            }
          }
        }";
    let malformed = || format!("review threads for #{number} of {repo} are malformed");
    let (owner, name) = repo.split_once('/').ok_or_else(malformed)?;
    let mut after: Option<String> = None;
    let mut threads = Vec::new();
    loop {
        let body = api.graphql(
            QUERY,
            serde_json::json!({
                "owner": owner, "name": name, "number": number, "after": after,
            }),
        )?;
        if body.get("errors").is_some() {
            return Err(format!(
                "GitHub could not read the review threads for #{number} of {repo}"
            ));
        }
        let page = &body["data"]["repository"]["pullRequest"]["reviewThreads"];
        for node in page["nodes"].as_array().ok_or_else(malformed)? {
            let read = || {
                let first = &node["comments"]["nodes"][0];
                let id = first["replyTo"]
                    .get("fullDatabaseId")
                    .unwrap_or(&first["fullDatabaseId"]);
                Some(ReviewThread {
                    root: id.as_u64().or_else(|| id.as_str()?.parse().ok())?,
                    resolved: node["isResolved"].as_bool()?,
                    outdated: node["isOutdated"].as_bool()?,
                    path: node["path"].as_str()?.to_owned(),
                    line: node["line"].as_u64(),
                })
            };
            threads.push(read().ok_or_else(malformed)?);
        }
        let info = &page["pageInfo"];
        if !info["hasNextPage"].as_bool().ok_or_else(malformed)? {
            return Ok(threads);
        }
        let next = info["endCursor"].as_str().ok_or_else(malformed)?;
        if after.as_deref() == Some(next) {
            return Err(malformed());
        }
        after = Some(next.to_owned());
    }
}

/// Every item of a paged answer that wraps its list in an object, under `key`.
fn items(api: &dyn Get, path: &str, key: &str) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    for page in 1.. {
        let body = api.get(&format!("{path}?per_page=100&page={page}"))?;
        let batch = body[key]
            .as_array()
            .ok_or_else(|| format!("{path}: no list of {key}"))?;
        all.extend(batch.iter().cloned());
        if batch.len() < 100 {
            break;
        }
    }
    Ok(all)
}

/// The newest result of every check run and commit status on `commit`. GitHub keeps one
/// result per check suite, and a workflow started again on the same commit makes a new
/// suite, so of the runs with one app and name only the newest counts; a skipped
/// one only when no other ran, because it says nothing about the commit. An answer that cannot
/// be read is an error, never a missing check.
pub fn checks(api: &dyn Get, repo: &str, commit: &str) -> Result<Vec<Check>, String> {
    let at = format!("/repos/{repo}/commits/{commit}");
    let mut newest: BTreeMap<(String, String), ((bool, u64), Value)> = BTreeMap::new();
    for run in items(api, &format!("{at}/check-runs"), "check_runs")? {
        let (Some(name), Some(app), Some(id)) = (
            run["name"].as_str(),
            run["app"]["slug"].as_str(),
            run["id"].as_u64(),
        ) else {
            return Err(format!("{commit}: a check run is malformed"));
        };
        let key = (app.to_owned(), name.to_owned());
        let rank = (run["conclusion"] != "skipped", id);
        if newest.get(&key).is_none_or(|(other, _)| *other < rank) {
            newest.insert(key, (rank, run));
        }
    }
    let mut found = Vec::new();
    for ((app, name), ((_, id), run)) in newest {
        let state = match (run["status"].as_str(), run["conclusion"].as_str()) {
            (Some("completed"), Some("success" | "neutral")) => State::Passed,
            (Some("completed"), Some("skipped")) => State::Skipped,
            (Some("completed"), Some(_)) => State::Failed(failed_steps(api, repo, &app, id)?),
            (Some("completed") | None, _) => {
                return Err(format!("{commit}: the check run {name} has no result"));
            }
            _ => State::Running,
        };
        found.push(Check { app, name, state });
    }
    for status in items(api, &format!("{at}/status"), "statuses")? {
        let (Some(name), Some(state)) = (status["context"].as_str(), status["state"].as_str())
        else {
            return Err(format!("{commit}: a commit status is malformed"));
        };
        found.push(Check {
            app: "status".into(),
            name: name.to_owned(),
            state: match state {
                "success" => State::Passed,
                "pending" => State::Running,
                _ => State::Failed(Vec::new()),
            },
        });
    }
    Ok(found)
}

/// The failed steps of a GitHub Actions job, whose check run has the job's own id.
fn failed_steps(api: &dyn Get, repo: &str, app: &str, id: u64) -> Result<Vec<String>, String> {
    if app != "github-actions" {
        return Ok(Vec::new());
    }
    let job = api.get(&format!("/repos/{repo}/actions/jobs/{id}"))?;
    Ok(job["steps"]
        .as_array()
        .ok_or_else(|| format!("job {id} has no list of steps"))?
        .iter()
        .filter(|s| {
            !matches!(
                s["conclusion"].as_str(),
                Some("success" | "neutral" | "skipped")
            )
        })
        .filter_map(|s| s["name"].as_str().map(str::to_owned))
        .collect())
}

/// Every comment on the pull request, whoever wrote it. `runtime::follow_up::heard` says
/// which of them count.
pub fn comments(api: &dyn Get, repo: &str, number: u64) -> Result<Vec<Comment>, String> {
    let mut found = Vec::new();
    // GitHub shows the token's owner the review they are still writing, so its text and the
    // line comments in it are left out. Reviews are read first, to know which those are.
    let mut unsent = Vec::new();
    for (place, path) in [
        (
            Place::Review,
            format!("/repos/{repo}/pulls/{number}/reviews"),
        ),
        (
            Place::Line,
            format!("/repos/{repo}/pulls/{number}/comments"),
        ),
        (
            Place::Conversation,
            format!("/repos/{repo}/issues/{number}/comments"),
        ),
    ] {
        for item in pages(api, &path)? {
            if place == Place::Review && item["state"] == "PENDING" {
                unsent.push(item["id"].clone());
                continue;
            }
            if place == Place::Line && unsent.contains(&item["pull_request_review_id"]) {
                continue;
            }
            // A deleted account has no user; nobody can have approved it. GitHub also knows
            // authors that are neither a person nor a bot, such as an imported account.
            let kind = &item["user"]["type"];
            if item["user"].is_null() || (kind.is_string() && kind != "User" && kind != "Bot") {
                continue;
            }
            let read = || {
                Some(Comment {
                    place,
                    id: item["id"].as_u64()?,
                    updated_at: match place {
                        Place::Review => item["submitted_at"].as_str()?,
                        _ => item["updated_at"].as_str()?,
                    }
                    .to_owned(),
                    login: item["user"]["login"].as_str()?.to_owned(),
                    is_bot: item["user"]["type"].as_str()? == "Bot",
                    belongs: matches!(
                        item["author_association"].as_str()?,
                        "OWNER" | "MEMBER" | "COLLABORATOR"
                    ),
                    reply_to: match &item["in_reply_to_id"] {
                        Value::Null => None,
                        id => Some(id.as_u64()?),
                    },
                    commit: match place {
                        // The newest commit the line still stands on, not the first one: a
                        // bot may comment on a candidate while a round replaces it.
                        Place::Line => Some(item["commit_id"].as_str()?.to_owned()),
                        Place::Review => item["commit_id"].as_str().map(str::to_owned),
                        Place::Conversation => None,
                    },
                    path: item["path"].as_str().map(str::to_owned),
                    line: item["line"]
                        .as_u64()
                        .or_else(|| item["original_line"].as_u64()),
                    body: item["body"].as_str().unwrap_or_default().to_owned(),
                })
            };
            found.push(read().ok_or_else(|| format!("{path}: a comment is malformed"))?);
        }
    }
    Ok(found)
}
