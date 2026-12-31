//! Intake (spec part 01), walking skeleton slice of M1-01: one labelled GitHub issue
//! becomes one work item in the ledger, exactly once.
//!
//! Issue text is data. It is stored, hashed into the revision, and never read by a
//! rule: [`facts`] gives the routers the repository, the number, who wrote it and the
//! labels an owner applied, nothing from the title or body.

use ledger::{Actor, EventFilter, Ledger, LedgerError, NewEvent};
use policy::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const CREATED: &str = "intake.created";
pub const DUPLICATE: &str = "intake.duplicate";
/// The owner asked for another attempt at an issue already taken in. The payload is the
/// work item as the issue reads now.
pub const RETRIED: &str = "intake.retried";

/// An issue as the GitHub adapter read it.
#[derive(Debug, Clone)]
pub struct RawIssue {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub author: String,
    pub author_is_bot: bool,
    /// Each label with the login that applied it.
    pub labels: Vec<(String, String)>,
    /// Every label on the issue now, whoever applied it; `None` when GitHub's answer does
    /// not say. It can only hold an issue back, never let it through.
    pub all_labels: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Created(Value),
    Duplicate {
        existing: String,
        revision_changed: bool,
    },
}

/// The hash of the content as received.
pub fn revision(issue: &RawIssue) -> String {
    let mut hash = Sha256::new();
    for part in [&issue.title, &issue.body] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub fn dedupe_key(issue: &RawIssue) -> String {
    format!("github:{}#{}", issue.repo, issue.number)
}

/// The work item an issue becomes.
pub fn item(policy: &Policy, issue: &RawIssue) -> Value {
    let key = dedupe_key(issue);
    let owners = policy
        .repos
        .get(&issue.repo)
        .map(|r| r.owners.clone())
        .unwrap_or_default();
    json!({
        "id": format!("wi:{key}"),
        "repo": issue.repo,
        "source": "github",
        "external_ref": issue.number,
        "dedupe_key": key,
        "author_kind": if issue.author_is_bot { "machine" } else { "person" },
        "triage": if issue.author_is_bot { "pending" } else { "skipped" },
        "title": issue.title,
        "body": issue.body,
        "owner_labels": issue.labels.iter().filter(|(_, by)| owners.contains(by)).map(|(l, _)| l).collect::<Vec<_>>(),
        "sensitivity": policy.repos.get(&issue.repo).map_or("private", |r| r.data_class.as_str()),
        "revision": revision(issue),
    })
}

/// How many attempts the issue has had: its intake and every retry.
pub fn attempts(ledger: &Ledger, key: &str) -> Result<usize, LedgerError> {
    Ok(ledger
        .events(EventFilter::issue(key))?
        .iter()
        .filter(|e| e.kind == CREATED || e.kind == RETRIED)
        .count())
}

/// Takes an issue in again on the owner's request, as it reads now. The caller checks
/// that no earlier attempt left a pull request behind.
pub fn again(ledger: &mut Ledger, policy: &Policy, issue: &RawIssue) -> Result<Value, LedgerError> {
    let item = item(policy, issue);
    let mut event = NewEvent::new(RETRIED, Actor::system("intake"), item.clone());
    event.issue = Some(dedupe_key(issue));
    event.policy_version = policy.version_label();
    ledger.append(vec![event])?;
    Ok(item)
}

/// Writes the work item, or, when its key is already in the ledger, `intake.duplicate` if it
/// differs from the last one written for the issue.
pub fn record(
    ledger: &mut Ledger,
    policy: &Policy,
    issue: &RawIssue,
) -> Result<Outcome, LedgerError> {
    let key = dedupe_key(issue);
    let rev = revision(issue);
    let existing = ledger
        .events(EventFilter::kind(CREATED))?
        .into_iter()
        .find(|e| e.payload["dedupe_key"] == json!(key));
    let (kind, payload, outcome) = match existing {
        Some(e) => {
            let changed = e.payload["revision"] != json!(rev);
            let existing = e.payload["id"].as_str().unwrap_or_default().to_owned();
            (
                DUPLICATE,
                json!({ "id": existing, "dedupe_key": key, "revision": rev, "revision_changed": changed }),
                Outcome::Duplicate {
                    existing,
                    revision_changed: changed,
                },
            )
        }
        None => {
            let item = item(policy, issue);
            (CREATED, item.clone(), Outcome::Created(item))
        }
    };
    let version = policy.version_label();
    // Every poll sees every taken issue again; only news of one is kept.
    let said = kind == DUPLICATE
        && ledger
            .events(EventFilter::issue(key.clone()))?
            .iter()
            .rfind(|e| e.kind == DUPLICATE)
            .is_some_and(|e| e.payload == payload && e.policy_version == version);
    if !said {
        let mut event = NewEvent::new(kind, Actor::system("intake"), payload);
        event.issue = Some(key);
        event.policy_version = version;
        ledger.append(vec![event])?;
    }
    Ok(outcome)
}

/// The facts a router may read about a work item. Never the title or the body.
pub fn facts(item: &Value) -> Value {
    json!({
        "issue": {
            "repo": item["repo"],
            "number": item["external_ref"],
            "author_kind": item["author_kind"],
            "labels": item["owner_labels"],
        }
    })
}
