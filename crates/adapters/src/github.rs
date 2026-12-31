//! GitHub: the issue poll (spec part 01), walking skeleton slice of M1-01. Reads every
//! page of open issues with the skeleton label, and for each issue who applied each
//! label. A malformed item in a list is quarantined without blocking the rest.
//! Webhooks and Sentry stay in M1-01.

use std::time::Duration;

use github_app::Credential;
use runtime::intake::RawIssue;
use serde_json::Value;

/// A GET against the GitHub REST API, returning JSON. Tests use a fake.
pub trait Get {
    fn get(&self, path: &str) -> Result<Value, String>;

    fn graphql(&self, _query: &str, _variables: Value) -> Result<Value, String> {
        Err("GitHub GraphQL queries are unavailable".into())
    }
}

/// How long one call may take. A stalled connection would otherwise hold the ledger for ever.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The REST API as the factory's GitHub App or with a fine-grained token.
pub struct Api {
    agent: ureq::Agent,
    credential: Credential,
}

impl Api {
    pub fn new(credential: impl Into<Credential>) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .build();
        Self {
            agent: config.into(),
            credential: credential.into(),
        }
    }
}

impl Get for Api {
    fn get(&self, path: &str) -> Result<Value, String> {
        self.agent
            .get(format!("https://api.github.com{path}"))
            .header("accept", "application/vnd.github+json")
            .header(
                "authorization",
                format!("Bearer {}", self.credential.token()?),
            )
            .header("user-agent", "factory")
            .call()
            .map_err(|e| e.to_string())?
            .body_mut()
            .read_json()
            .map_err(|e| e.to_string())
    }

    fn graphql(&self, query: &str, variables: Value) -> Result<Value, String> {
        self.agent
            .post("https://api.github.com/graphql")
            .header(
                "authorization",
                format!("Bearer {}", self.credential.token()?),
            )
            .header("user-agent", "factory")
            .send_json(serde_json::json!({ "query": query, "variables": variables }))
            .map_err(|e| e.to_string())?
            .body_mut()
            .read_json()
            .map_err(|e| e.to_string())
    }
}

#[derive(Debug, Default)]
pub struct Poll {
    pub issues: Vec<RawIssue>,
    /// Items quarantined as malformed, with the reason (`intake.rejected` later).
    pub rejected: Vec<String>,
}

pub(crate) fn pages(api: &dyn Get, path: &str) -> Result<Vec<Value>, String> {
    let mut all = Vec::new();
    for page in 1.. {
        let sep = if path.contains('?') { '&' } else { '?' };
        let batch = api.get(&format!("{path}{sep}per_page=100&page={page}"))?;
        let items = batch
            .as_array()
            .ok_or_else(|| format!("{path}: not a list"))?;
        if items.is_empty() {
            break;
        }
        all.extend(items.iter().cloned());
        if items.len() < 100 {
            break;
        }
    }
    Ok(all)
}

/// Who applied each label that is still on the issue, from its events.
fn label_actors(api: &dyn Get, repo: &str, number: u64) -> Result<Vec<(String, String)>, String> {
    let mut current: Vec<(String, String)> = Vec::new();
    for event in pages(api, &format!("/repos/{repo}/issues/{number}/events"))? {
        let (Some(name), Some(actor)) = (
            event["label"]["name"].as_str(),
            event["actor"]["login"].as_str(),
        ) else {
            continue;
        };
        current.retain(|(l, _)| l != name);
        if event["event"] == "labeled" {
            current.push((name.to_owned(), actor.to_owned()));
        }
    }
    Ok(current)
}

/// An open pull request, as far as it says what it fixes.
#[derive(Debug, Clone)]
pub struct OpenPull {
    pub number: u64,
    pub body: String,
    pub author: String,
    /// GitHub's `author_association`: what the author is to the repository.
    pub association: String,
    /// Whose repository the branch is in, and its name; empty when GitHub does not say.
    pub head_owner: String,
    pub head_branch: String,
}

/// The most pages of open pull requests that are read, 100 to a page.
const PULL_PAGES: usize = 30;

/// Every open pull request of `repo`. More than [`PULL_PAGES`] pages is an error, not a
/// shorter list.
pub fn open_pulls(api: &dyn Get, repo: &str) -> Result<Vec<OpenPull>, String> {
    let path = format!("/repos/{repo}/pulls?state=open");
    let mut all = Vec::new();
    for page in 1..=PULL_PAGES {
        let batch = api.get(&format!("{path}&per_page=100&page={page}"))?;
        let items = batch
            .as_array()
            .ok_or_else(|| format!("{path}: not a list"))?;
        for item in items {
            let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
            all.push(OpenPull {
                number: item["number"]
                    .as_u64()
                    .ok_or_else(|| format!("{path}: a pull request has no number"))?,
                body: text(&item["body"]),
                author: text(&item["user"]["login"]),
                association: text(&item["author_association"]),
                head_owner: text(&item["head"]["repo"]["owner"]["login"]),
                head_branch: text(&item["head"]["ref"]),
            });
        }
        if items.len() < 100 {
            return Ok(all);
        }
    }
    Err(format!(
        "{path}: more than {} pull requests",
        PULL_PAGES * 100
    ))
}

/// Whether a pull request's text says that merging it closes issue `number` of `repo`: one
/// of GitHub's closing keywords, then `#N`, `owner/repo#N` or the issue's URL.
pub fn closes(body: &str, repo: &str, number: u64) -> bool {
    const KEYWORDS: [&str; 9] = [
        "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
    ];
    let (body, repo) = (body.to_lowercase(), repo.to_lowercase());
    let wanted = [
        format!("#{number}"),
        format!("{repo}#{number}"),
        format!("https://github.com/{repo}/issues/{number}"),
    ];
    // Punctuation and Markdown around a word are not part of it.
    let bare = |c: char| !c.is_alphanumeric() && c != '#';
    let words: Vec<&str> = body.split_whitespace().collect();
    words.windows(2).any(|pair| {
        let keyword = pair[0].trim_matches(|c: char| !c.is_alphanumeric());
        KEYWORDS.contains(&keyword) && wanted.iter().any(|w| w == pair[1].trim_matches(bare))
    })
}

/// Every open issue in `repo` carrying `label`, with who applied its labels.
pub fn poll_labelled(api: &dyn Get, repo: &str, label: &str) -> Result<Poll, String> {
    let mut poll = Poll::default();
    for item in pages(
        api,
        &format!("/repos/{repo}/issues?state=open&labels={label}"),
    )? {
        if item.get("pull_request").is_some() {
            continue;
        }
        let parsed = (|| {
            Some(RawIssue {
                repo: repo.to_owned(),
                number: item["number"].as_u64()?,
                title: item["title"].as_str()?.to_owned(),
                body: item["body"].as_str().unwrap_or_default().to_owned(),
                author: item["user"]["login"].as_str()?.to_owned(),
                author_is_bot: item["user"]["type"] == "Bot",
                labels: Vec::new(),
                all_labels: item["labels"].as_array().and_then(|labels| {
                    let name = |l: &Value| l["name"].as_str().or(l.as_str()).map(str::to_owned);
                    labels.iter().map(name).collect()
                }),
            })
        })();
        match parsed {
            Some(mut issue) => {
                issue.labels = label_actors(api, repo, issue.number)?;
                poll.issues.push(issue);
            }
            None => poll
                .rejected
                .push(format!("malformed issue in {repo}: {}", item["number"])),
        }
    }
    Ok(poll)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_call_waits_for_ever() {
        let timeouts = Api::new("t").agent.config().timeouts();
        assert_eq!(timeouts.global, Some(TIMEOUT));
    }
}
