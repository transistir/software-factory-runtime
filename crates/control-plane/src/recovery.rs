//! What an earlier process left open (spec part 11, "Retries of an effect"). A walk can
//! stop between sending an effect and recording its answer. Before the next walk does
//! anything, GitHub is asked whether each such push or pull request is there.

use std::collections::BTreeMap;

use effects::git::ForkPush;
use effects::github::{OpenPr, PrComment};
use ledger::{Check, Destination, EffectIntent, IntentKind, IntentState, Ledger, Sent};
use policy::Policy;
use policy::profile::Profile;

use crate::walk::{Config, Outside, WalkError};

/// The destination of any earlier intent, worked out from the intent itself. It only reads.
struct Earlier<'a> {
    profile: &'a Profile,
    cfg: &'a Config,
    out: &'a Outside<'a>,
    /// The repository's owners: one of them holds the token the factory comments with.
    owners: Vec<String>,
    /// The factory's pull request of each branch that has one.
    prs: BTreeMap<String, u64>,
}

impl Destination for Earlier<'_> {
    fn check(&self, intent: &EffectIntent) -> Check {
        // `kind:repo:branch:what`, as the walk and the follow-up name their operations.
        let parts: Vec<&str> = intent.operation_id.split(':').collect();
        let [_, repo, branch, _] = parts[..] else {
            return Check::Unreadable(format!("unknown operation {}", intent.operation_id));
        };
        if repo != self.profile.repo {
            return Check::Unreadable(format!("{repo} is not the repository of this run"));
        }
        match intent.kind {
            IntentKind::CandidatePush => ForkPush {
                onto: None,
                git_dir: self
                    .cfg
                    .run_dir
                    .join(branch.trim_start_matches("factory/"))
                    .join("git"),
                fork_url: self.cfg.fork_url.clone(),
                branch: branch.to_owned(),
                token: self.out.push_token.clone(),
            }
            .check(intent),
            IntentKind::PrCreate => OpenPr {
                rest: self.out.rest,
                target: repo.to_owned(),
                base: self.profile.base_branch.clone(),
                fork_owner: self.cfg.fork_owner.clone(),
                branch: branch.to_owned(),
                title: String::new(),
                body: String::new(),
            }
            .check(intent),
            IntentKind::Comment => match self.prs.get(branch) {
                Some(pr) => PrComment {
                    rest: self.out.rest,
                    target: repo.to_owned(),
                    pr: *pr,
                    authors: self.owners.clone(),
                    body: String::new(),
                }
                .check(intent),
                None => Check::Unreadable(format!("{branch} has no pull request")),
            },
            other => Check::Unreadable(format!("the factory never sends {}", other.as_str())),
        }
    }

    fn send(&self, _: &EffectIntent) -> Sent {
        Sent::DefiniteFailure("recovery never sends".into())
    }
}

/// Settles what GitHub can answer. Never sends anything.
pub(crate) fn recover(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
) -> Result<(), WalkError> {
    let prs = ledger
        .intents()?
        .into_iter()
        .filter(|i| i.kind == IntentKind::PrCreate && i.state == IntentState::Done)
        .filter_map(|i| {
            let [_, repo, branch, _] = i.operation_id.split(':').collect::<Vec<_>>()[..] else {
                return None;
            };
            let pr = i.destination_ref.as_ref()?.parse().ok()?;
            (repo == profile.repo).then(|| (branch.to_owned(), pr))
        })
        .collect();
    let owners = policy
        .repos
        .get(&profile.repo)
        .map(|r| r.owners.clone())
        .unwrap_or_default();
    ledger.recover(&Earlier {
        profile,
        cfg,
        out,
        owners,
        prs,
    })?;
    Ok(())
}

/// Before another attempt at `issue`: `Some` says which earlier effect may still have
/// happened. One that GitHub was read for and does not have is closed instead, in the
/// name of the owner, whose `--retry` asks for a new attempt in its place.
pub(crate) fn settle(
    ledger: &mut Ledger,
    issue: &str,
    owner: Option<&str>,
) -> Result<Option<String>, WalkError> {
    for intent in ledger.intents()? {
        if intent.issue.as_deref() != Some(issue) {
            continue;
        }
        match intent.state {
            // `held` was never sent, and only the walk that planned it could send it.
            IntentState::Done
            | IntentState::Failed
            | IntentState::Cancelled
            | IntentState::Held => {}
            IntentState::Reconciled => {
                let Some(owner) = owner else {
                    return Ok(Some(format!(
                        "GitHub does not have {}; only the owner can start over with --retry",
                        intent.operation_id
                    )));
                };
                ledger.decline(
                    intent.effect_id,
                    owner,
                    &format!("factory run --retry for {issue}"),
                    "GitHub does not have it; a new attempt replaces it",
                )?;
            }
            _ => {
                return Ok(Some(format!(
                    "GitHub could not be read to see whether {} happened; try again later",
                    intent.operation_id
                )));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use effects::github::Rest;
    use ledger::{Actor, Bindings, NewIntent, Preconditions, Recheck};
    use runtime::eligibility::Observed;
    use serde_json::{Value, json};

    use super::*;

    const ISSUE: &str = "github:luandro/guia-la#7";

    /// Answers every listing of pull requests the same way.
    struct GitHub(Result<(u16, Value), String>);

    impl Rest for GitHub {
        fn get(&self, _: &str) -> Result<(u16, Value), String> {
            self.0.clone()
        }
        fn post(&self, _: &str, _: &Value) -> Result<(u16, Value), String> {
            panic!("recovery never sends")
        }
    }

    impl adapters::github::Get for GitHub {
        fn get(&self, _: &str) -> Result<Value, String> {
            panic!("recovery reads no issue")
        }
    }

    struct NoModel;

    impl broker::server::Upstream for NoModel {
        fn send(&self, _: &broker::Outbound) -> Result<broker::server::Response, broker::Refusal> {
            panic!("recovery calls no model")
        }
    }

    /// A ledger whose last walk died between sending a pull request and its answer, then
    /// recovery with GitHub answering `answer`.
    fn after_a_crash(
        dir: &Path,
        answer: Result<(u16, Value), String>,
    ) -> (Ledger, Option<String>, IntentState) {
        let (mut ledger, _) = Ledger::init_with_owner(&dir.join("ledger.db"), "luandro").unwrap();
        let intent = ledger
            .plan_intent(NewIntent {
                operation_id: "pr_create:luandro/guia-la:factory/issue-7:abc".into(),
                kind: IntentKind::PrCreate,
                bindings: Bindings {
                    candidate_commit: "abc".into(),
                    base_commit: "def".into(),
                    spec_hash: "h".into(),
                    policy_version: "2".into(),
                    grant: String::new(),
                },
                preconditions: Preconditions::none(),
                retry_of: None,
                issue: Some(ISSUE.into()),
                task: None,
                actor: Actor::rule("SK1"),
            })
            .unwrap();
        ledger
            .authorize(intent.effect_id, |_| Recheck::Passed { rule: "EX5".into() })
            .unwrap();
        ledger.mark_sent(intent.effect_id).unwrap();

        let github = GitHub(answer);
        let out = Outside {
            issues: &github,
            rest: &github,
            model: Arc::new(NoModel),
            model_credential: String::new(),
            push_token: None,
        };
        let cfg = Config {
            label: String::new(),
            target_url: String::new(),
            fork_url: String::new(),
            fork_owner: "factory-fork".into(),
            run_dir: dir.into(),
            image: String::new(),
            opencode: "/nonexistent".into(),
            forwarder: "/nonexistent".into(),
            toolchain_files: vec![],
            observed: Observed {
                workflows: vec![],
                default_token_read_only: true,
                secret_environments_need_reviewer: true,
                connected_systems: vec![],
                builds_fork_with_secrets: vec![],
            },
            require_rootless: false,
            verify_timeout: Duration::from_secs(1),
            disk: 64 << 20,
            roles_dir: dir.into(),
            free_models: None,
            builder: policy::Builder::Default,
            offer: Some(ledger::Amount {
                cpu_milli: 64_000,
                memory: 256 << 30,
                disk: 1024 << 30,
            }),
        };
        let profile =
            Profile::parse(include_str!("../../../targets/guia-la/profile.toml")).unwrap();
        let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
        recover(&mut ledger, &policy, &profile, &cfg, &out).unwrap();
        let why = settle(&mut ledger, ISSUE, Some("luandro")).unwrap();
        let state = ledger.intent(intent.effect_id).unwrap().state;
        (ledger, why, state)
    }

    #[test]
    fn a_pull_request_github_has_is_recorded_as_done() {
        let dir = tempfile::tempdir().unwrap();
        let found = Ok((200, json!([{ "number": 12 }])));
        let (_, why, state) = after_a_crash(dir.path(), found);
        assert_eq!((why, state), (None, IntentState::Done));
    }

    #[test]
    fn one_github_does_not_have_is_closed_by_the_owners_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (_, why, state) = after_a_crash(dir.path(), Ok((200, json!([]))));
        assert_eq!((why, state), (None, IntentState::Cancelled));
    }

    #[test]
    fn an_unreadable_github_refuses_the_retry_and_other_issues_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let (mut ledger, why, state) = after_a_crash(dir.path(), Err("offline".into()));
        assert!(why.unwrap().contains("could not be read"));
        assert_eq!(state, IntentState::Unknown);
        let other = "github:luandro/guia-la#8";
        assert_eq!(settle(&mut ledger, other, Some("luandro")).unwrap(), None);
    }
}
