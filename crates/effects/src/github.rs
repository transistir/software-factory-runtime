//! Opening the PR from the factory fork into the target repository (M2-10, skeleton
//! slice). The description carries the rule that decided it and the verifier's
//! reports; the owner reviews and merges by hand.

use std::time::Duration;

use github_app::Credential;
use ledger::{Check, Destination, EffectIntent, Sent};
use serde_json::{Value, json};

/// The GitHub REST calls this needs. Tests use a fake.
pub trait Rest {
    /// Status and JSON body.
    fn get(&self, path: &str) -> Result<(u16, Value), String>;
    fn post(&self, path: &str, body: &Value) -> Result<(u16, Value), String>;
    /// The login GitHub shows on what this writes, when that is the factory's own account
    /// and not one of the owner's.
    fn login(&self) -> Option<&str> {
        None
    }
}

/// How long one call may take. A stalled connection would otherwise hold the ledger for ever.
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Api {
    agent: ureq::Agent,
    credential: Option<Credential>,
    login: Option<String>,
}

impl Api {
    /// `login` is the factory's own account, or `None` with a token of the owner's.
    pub fn new(credential: impl Into<Credential>, login: Option<String>) -> Self {
        Self::with(Some(credential.into()), login)
    }

    /// Without a token: it reads what is public, and GitHub refuses every write.
    pub fn public() -> Self {
        Self::with(None, None)
    }

    fn with(credential: Option<Credential>, login: Option<String>) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .build();
        Self {
            agent: config.into(),
            credential,
            login,
        }
    }

    fn headers<B>(
        &self,
        request: ureq::RequestBuilder<B>,
    ) -> Result<ureq::RequestBuilder<B>, String> {
        let request = request
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "factory");
        Ok(match &self.credential {
            Some(c) => request.header("authorization", format!("Bearer {}", c.token()?)),
            None => request,
        })
    }

    fn answer(
        r: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<(u16, Value), String> {
        let mut r = r.map_err(|e| e.to_string())?;
        let status = r.status().as_u16();
        Ok((status, r.body_mut().read_json().unwrap_or(Value::Null)))
    }
}

impl Rest for Api {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        Self::answer(
            self.headers(self.agent.get(format!("https://api.github.com{path}")))?
                .call(),
        )
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, Value), String> {
        Self::answer(
            self.headers(self.agent.post(format!("https://api.github.com{path}")))?
                .send_json(body),
        )
    }

    fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }
}

pub struct OpenPr<'a> {
    pub rest: &'a dyn Rest,
    /// `owner/name` of the target repository.
    pub target: String,
    pub base: String,
    pub fork_owner: String,
    pub branch: String,
    pub title: String,
    pub body: String,
}

impl OpenPr<'_> {
    fn head(&self) -> String {
        format!("{}:{}", self.fork_owner, self.branch)
    }
}

impl Destination for OpenPr<'_> {
    fn check(&self, _: &EffectIntent) -> Check {
        let path = format!(
            "/repos/{}/pulls?state=all&head={}&per_page=100",
            self.target,
            self.head()
        );
        match self.rest.get(&path) {
            Ok((200, Value::Array(prs))) => match prs.first().map(|p| p["number"].as_u64()) {
                Some(Some(n)) => Check::Found(n.to_string()),
                Some(None) => Check::Unreadable("a pull request has no number".into()),
                None => Check::NotFound,
            },
            Ok((status, _)) => Check::Unreadable(format!("listing pull requests: HTTP {status}")),
            Err(e) => Check::Unreadable(e),
        }
    }

    fn send(&self, _: &EffectIntent) -> Sent {
        let body = json!({
            "title": self.title,
            "head": self.head(),
            "base": self.base,
            "body": self.body,
            "maintainer_can_modify": false,
            "draft": false,
        });
        match self
            .rest
            .post(&format!("/repos/{}/pulls", self.target), &body)
        {
            Ok((201, pr)) => match pr["number"].as_u64() {
                Some(n) => Sent::Applied {
                    destination_ref: Some(n.to_string()),
                },
                // Without its number the factory would never follow it up.
                None => Sent::Unknown("the new pull request has no number".into()),
            },
            Ok((status @ (403 | 404 | 422 | 429), answer)) => {
                Sent::DefiniteFailure(format!("HTTP {status}: {}", answer["message"]))
            }
            Ok((status, _)) => Sent::Unknown(format!("HTTP {status}")),
            Err(e) => Sent::Unknown(e),
        }
    }
}

/// Whether a comment starts with the hidden line of this intent's comment. Its random id is
/// not known before the factory posts it, so the oldest comment that has it is the factory's
/// and a later one is a copy.
pub fn is_marked(body: &str, intent: &EffectIntent) -> bool {
    body.lines().next() == Some(PrComment::marker(intent).as_str())
}

/// One comment in the conversation of a pull request the factory opened. A hidden first
/// line names the operation and this attempt's random id, so a comment whose answer was lost
/// is found again and nobody can write the line in advance.
pub struct PrComment<'a> {
    pub rest: &'a dyn Rest,
    /// `owner/name` of the target repository.
    pub target: String,
    pub pr: u64,
    /// Who else the factory may have written as: the repository's owners in the policy, one
    /// of whom may hold its token, now or before it had its own account ([`Rest::login`]).
    /// Anybody can copy the hidden line, so a comment by somebody else is not the factory's.
    pub authors: Vec<String>,
    pub body: String,
}

impl PrComment<'_> {
    fn marker(intent: &EffectIntent) -> String {
        format!(
            "<!-- factory {} {} -->",
            intent.operation_id, intent.effect_id
        )
    }

    fn path(&self) -> String {
        format!("/repos/{}/issues/{}/comments", self.target, self.pr)
    }
}

impl Destination for PrComment<'_> {
    fn check(&self, intent: &EffectIntent) -> Check {
        for page in 1.. {
            let path = format!("{}?per_page=100&page={page}", self.path());
            let comments = match self.rest.get(&path) {
                Ok((200, Value::Array(comments))) => comments,
                Ok((status, _)) => {
                    return Check::Unreadable(format!("listing comments: HTTP {status}"));
                }
                Err(e) => return Check::Unreadable(e),
            };
            let own = comments.iter().find(|c| {
                c["body"].as_str().is_some_and(|b| is_marked(b, intent))
                    && c["user"]["login"].as_str().is_some_and(|login| {
                        self.rest.login() == Some(login) || self.authors.iter().any(|a| a == login)
                    })
            });
            if let Some(own) = own {
                return match own["id"].as_u64() {
                    Some(id) => Check::Found(id.to_string()),
                    None => Check::Unreadable("a comment has no id".into()),
                };
            }
            if comments.len() < 100 {
                break;
            }
        }
        Check::NotFound
    }

    fn send(&self, intent: &EffectIntent) -> Sent {
        let body = json!({ "body": format!("{}\n{}", Self::marker(intent), self.body) });
        match self.rest.post(&self.path(), &body) {
            Ok((201, comment)) => match comment["id"].as_u64() {
                Some(id) => Sent::Applied {
                    destination_ref: Some(id.to_string()),
                },
                // Without its id the factory would later read it as the owner's.
                None => Sent::Unknown("the new comment has no id".into()),
            },
            Ok((status @ (403 | 404 | 410 | 422 | 429), answer)) => {
                Sent::DefiniteFailure(format!("HTTP {status}: {}", answer["message"]))
            }
            Ok((status, _)) => Sent::Unknown(format!("HTTP {status}")),
            Err(e) => Sent::Unknown(e),
        }
    }
}

/// The PR description: the rule that decided it, the gate and proof reports, and a note
/// that the owner merges by hand.
pub fn description(
    issue: &str,
    rule: &str,
    policy_version: &str,
    base: &str,
    gate: &str,
    proof: &str,
) -> String {
    format!(
        "Fixes {issue}\n\n\
         Built by the software factory (walking skeleton).\n\n\
         - Decided by rule `{rule}` under policy version {policy_version}\n\
         - Verified on {base}; update the branch before merging if it has moved\n\
         - Verifier gate report: {gate}\n\
         - Proof report: {proof}\n\n\
         The owner reviews and merges this by hand. The factory records the merge."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_call_waits_for_ever() {
        let timeouts = Api::public().agent.config().timeouts();
        assert_eq!(timeouts.global, Some(TIMEOUT));
    }
}
