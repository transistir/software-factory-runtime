//! The skeleton's last two effects through the permit gate and `Ledger::send`: push the
//! candidate to the fork (a local bare repository here) and open the PR (a fake API).

use std::cell::RefCell;
use std::path::Path;
use std::process::Command;

use effects::git::ForkPush;
use effects::github::{OpenPr, PrComment, Rest, description, is_marked};
use ledger::{Bindings, Check, Destination, IntentKind, Ledger, LedgerError, SendReport};
use policy::Policy;
use runtime::permit::{self, Live, Proposal};
use serde_json::{Value, json};

const POLICY: &str = include_str!("../../../policy/factory.toml");

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=f", "-c", "user.email=f@f"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct World {
    _dir: tempfile::TempDir,
    checkout: std::path::PathBuf,
    fork: String,
    base: String,
    candidate: String,
    ledger: Ledger,
    policy: Policy,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("checkout");
    let fork = dir.path().join("fork.git");
    std::fs::create_dir(&checkout).unwrap();
    git(
        dir.path(),
        &["init", "-q", "--bare", fork.to_str().unwrap()],
    );
    git(&checkout, &["init", "-q", "-b", "main"]);
    std::fs::write(
        checkout.join("hour.ts"),
        "export const hour = (u: number) => u;\n",
    )
    .unwrap();
    git(&checkout, &["add", "."]);
    git(&checkout, &["commit", "-qm", "base"]);
    let base = git(&checkout, &["rev-parse", "HEAD"]);
    std::fs::write(
        checkout.join("hour.ts"),
        "export const hour = (u: number) => (u + 21) % 24;\n",
    )
    .unwrap();
    git(&checkout, &["commit", "-qam", "fix hour"]);
    let candidate = git(&checkout, &["rev-parse", "HEAD"]);
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    World {
        fork: fork.to_str().unwrap().to_owned(),
        _dir: dir,
        checkout,
        base,
        candidate,
        ledger,
        policy: Policy::parse(POLICY).unwrap(),
    }
}

impl World {
    fn proposal(&self, kind: IntentKind) -> Proposal {
        Proposal {
            repo: "luandro/guia-la".into(),
            issue: "github:luandro/guia-la#7".into(),
            task: "task-7".into(),
            kind,
            operation_id: format!(
                "{}:guia-la:factory/issue-7:{}",
                kind.as_str(),
                self.candidate
            ),
            decided_by: "SK1".into(),
            bindings: Bindings {
                candidate_commit: self.candidate.clone(),
                base_commit: self.base.clone(),
                spec_hash: "spec-7".into(),
                policy_version: "1".into(),
                grant: String::new(),
            },
            changed_paths: vec!["hour.ts".into()],
        }
    }

    fn live(&self) -> Live {
        Live {
            current_decision: Some("SK1".into()),
            candidate_commit: self.candidate.clone(),
            base_commit: self.base.clone(),
            spec_hash: "spec-7".into(),
            policy_version: "1".into(),
            quota_ok: true,
            fence_ok: true,
            eligible: true,
        }
    }

    fn permit(&mut self, kind: IntentKind) -> ledger::EffectIntent {
        let (proposal, live) = (self.proposal(kind), self.live());
        permit::issue(&mut self.ledger, &self.policy, &proposal, &live).unwrap()
    }

    fn push(&self) -> ForkPush {
        ForkPush {
            onto: None,
            git_dir: self.checkout.join(".git"),
            fork_url: self.fork.clone(),
            branch: "factory/issue-7".into(),
            token: None,
        }
    }
}

#[test]
fn candidate_is_pushed_to_the_fork_through_the_permit() {
    let mut w = world();
    let intent = w.permit(IntentKind::CandidatePush);
    assert_eq!(w.push().check(&intent), Check::NotFound);
    let live = w.live();
    let report = w
        .ledger
        .send(intent.effect_id, &w.push(), |i| permit::recheck(i, &live))
        .unwrap();
    assert!(matches!(report, SendReport::Done(_)), "{report:?}");
    assert_eq!(
        git(
            Path::new(&w.fork),
            &["rev-parse", "refs/heads/factory/issue-7"]
        ),
        w.candidate
    );
    assert_eq!(
        w.push().check(&intent),
        Check::Found(w.candidate.clone()),
        "a lost answer reconciles to done"
    );
}

#[test]
fn a_push_the_fork_rejects_is_a_definite_failure() {
    let w = world();
    // The fork's branch already holds unrelated history, so a fast-forward is impossible.
    let other = tempfile::tempdir().unwrap();
    git(other.path(), &["init", "-q", "-b", "x"]);
    std::fs::write(other.path().join("x"), "x").unwrap();
    git(other.path(), &["add", "."]);
    git(other.path(), &["commit", "-qm", "unrelated"]);
    git(
        other.path(),
        &["push", "-q", &w.fork, "x:refs/heads/factory/issue-7"],
    );
    let mut w = w;
    let intent = w.permit(IntentKind::CandidatePush);
    let live = w.live();
    let report = w
        .ledger
        .send(intent.effect_id, &w.push(), |i| permit::recheck(i, &live))
        .unwrap();
    assert!(matches!(report, SendReport::Failed(_)), "{report:?}");
}

#[derive(Default)]
struct FakeGitHub {
    prs: RefCell<Vec<Value>>,
}

impl Rest for FakeGitHub {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        assert!(path.contains("head=factory-fork:factory/issue-7"), "{path}");
        Ok((200, Value::Array(self.prs.borrow().clone())))
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, Value), String> {
        assert_eq!(path, "/repos/luandro/guia-la/pulls");
        let pr = json!({ "number": 12, "body": body["body"], "head": body["head"] });
        self.prs.borrow_mut().push(pr.clone());
        Ok((201, pr))
    }
}

#[test]
fn pr_is_opened_with_the_rule_id_and_found_again() {
    let mut w = world();
    let api = FakeGitHub::default();
    let pr = OpenPr {
        rest: &api,
        target: "luandro/guia-la".into(),
        base: "main".into(),
        fork_owner: "factory-fork".into(),
        branch: "factory/issue-7".into(),
        title: "Show dates in Belem time".into(),
        body: description(
            "luandro/guia-la#7",
            "SK1",
            "1",
            "main at abc",
            "GREEN",
            "PROVEN",
        ),
    };
    let intent = w.permit(IntentKind::PrCreate);
    let live = w.live();
    let report = w
        .ledger
        .send(intent.effect_id, &pr, |i| permit::recheck(i, &live))
        .unwrap();
    let SendReport::Done(done) = report else {
        panic!("{report:?}")
    };
    assert_eq!(done.destination_ref.as_deref(), Some("12"));
    assert!(
        api.prs.borrow()[0]["body"]
            .as_str()
            .unwrap()
            .contains("rule `SK1`")
    );
    assert_eq!(pr.check(&done), Check::Found("12".into()));
}

/// A pull request's conversation. `lost` drops the answer to a post that landed.
#[derive(Default)]
struct Conversation {
    comments: RefCell<Vec<Value>>,
    lost: bool,
    /// The factory's own account; without one it posts as the owner.
    login: Option<&'static str>,
}

impl Conversation {
    fn write(&self, login: &str, body: &str) -> Value {
        let mut all = self.comments.borrow_mut();
        let comment = json!({ "id": 100 + all.len(), "user": { "login": login }, "body": body });
        all.push(comment.clone());
        comment
    }
}

impl Rest for Conversation {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        let (path, page) = path.split_once("?per_page=100&page=").unwrap();
        assert_eq!(path, "/repos/luandro/guia-la/issues/12/comments");
        let page: usize = page.parse().unwrap();
        let all = self.comments.borrow();
        let batch: Vec<Value> = all
            .iter()
            .skip(100 * (page - 1))
            .take(100)
            .cloned()
            .collect();
        Ok((200, batch.into()))
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, Value), String> {
        assert_eq!(path, "/repos/luandro/guia-la/issues/12/comments");
        let comment = self.write(
            self.login.unwrap_or("luandro"),
            body["body"].as_str().unwrap(),
        );
        if self.lost {
            return Err("timed out".into());
        }
        Ok((201, comment))
    }

    fn login(&self) -> Option<&str> {
        self.login
    }
}

/// With its own account the factory finds what it posted as itself, and still what it
/// posted with the owner's token before. Another app that copies the marker is a stranger.
#[test]
fn a_comment_of_the_factorys_own_account_is_found_too() {
    let mut w = world();
    let intent = w.permit(IntentKind::Comment);
    let marker = format!(
        "<!-- factory {} {} -->",
        intent.operation_id, intent.effect_id
    );
    let look = |by: &str| {
        let api = Conversation {
            login: Some("my-factory[bot]"),
            ..Conversation::default()
        };
        api.write("other-app[bot]", &marker);
        api.write(by, &marker);
        PrComment {
            rest: &api,
            target: "luandro/guia-la".into(),
            pr: 12,
            authors: vec!["luandro".into()],
            body: "Round 1".into(),
        }
        .check(&intent)
    };
    assert_eq!(look("my-factory[bot]"), Check::Found("101".into()));
    assert_eq!(look("luandro"), Check::Found("101".into()));
    assert_eq!(look("somebody"), Check::NotFound);
}

#[test]
fn a_comment_whose_answer_was_lost_is_found_by_its_marker_and_author() {
    let mut w = world();
    let api = Conversation {
        lost: true,
        ..Conversation::default()
    };
    let comment = PrComment {
        rest: &api,
        target: "luandro/guia-la".into(),
        pr: 12,
        authors: vec!["luandro".into()],
        body: "Round 1".into(),
    };
    let intent = w.permit(IntentKind::Comment);
    let marker = format!(
        "<!-- factory {} {} -->",
        intent.operation_id, intent.effect_id
    );
    assert!(is_marked(&marker, &intent) && !is_marked(&format!("> {marker}"), &intent));
    // A stranger who copies the marker, the owner quoting it, and more than one page.
    api.write("stranger", &marker);
    api.write("luandro", &format!("> {marker}"));
    for _ in 0..100 {
        api.write("luandro", "hello");
    }
    assert_eq!(comment.check(&intent), Check::NotFound);
    let live = w.live();
    let sent = w
        .ledger
        .send(intent.effect_id, &comment, |i| permit::recheck(i, &live));
    assert!(
        matches!(sent, Err(LedgerError::OutcomeUnknown { .. })),
        "{sent:?}"
    );
    assert_eq!(comment.check(&intent), Check::Found("202".into()));
    let body = api.comments.borrow()[102]["body"].clone();
    assert_eq!(body, format!("{marker}\nRound 1"));
}

/// GitHub did not take it, so it may be sent again. As a lost answer it never would be.
#[test]
fn a_rate_limit_is_a_refusal_and_no_lost_answer() {
    struct Limited;
    impl Rest for Limited {
        fn get(&self, _: &str) -> Result<(u16, Value), String> {
            panic!("a refusal needs no look")
        }
        fn post(&self, _: &str, _: &Value) -> Result<(u16, Value), String> {
            Ok((429, json!({ "message": "slow down" })))
        }
    }
    let mut w = world();
    let comment = PrComment {
        rest: &Limited,
        target: "luandro/guia-la".into(),
        pr: 12,
        authors: vec!["luandro".into()],
        body: "Round 1".into(),
    };
    let pr = OpenPr {
        rest: &Limited,
        target: "luandro/guia-la".into(),
        base: "main".into(),
        fork_owner: "factory-fork".into(),
        branch: "factory/issue-7".into(),
        title: "t".into(),
        body: "b".into(),
    };
    let to: [(IntentKind, &dyn Destination); 2] =
        [(IntentKind::Comment, &comment), (IntentKind::PrCreate, &pr)];
    for (kind, destination) in to {
        let intent = w.permit(kind);
        let live = w.live();
        let report = w
            .ledger
            .send(intent.effect_id, destination, |i| permit::recheck(i, &live))
            .unwrap();
        assert!(matches!(report, SendReport::Failed(_)), "{report:?}");
    }
}

/// Without its number the factory would never follow the pull request up, so it is asked for.
#[test]
fn a_new_pull_request_without_a_number_is_looked_up() {
    struct Garbled(RefCell<Value>);
    impl Rest for Garbled {
        fn get(&self, _: &str) -> Result<(u16, Value), String> {
            Ok((200, json!([*self.0.borrow()])))
        }
        fn post(&self, _: &str, _: &Value) -> Result<(u16, Value), String> {
            Ok((201, Value::Null))
        }
    }
    let mut w = world();
    let api = Garbled(RefCell::new(json!({ "title": "t" })));
    let pr = OpenPr {
        rest: &api,
        target: "luandro/guia-la".into(),
        base: "main".into(),
        fork_owner: "factory-fork".into(),
        branch: "factory/issue-7".into(),
        title: "t".into(),
        body: "b".into(),
    };
    let intent = w.permit(IntentKind::PrCreate);
    let live = w.live();
    let sent = w
        .ledger
        .send(intent.effect_id, &pr, |i| permit::recheck(i, &live));
    assert!(
        matches!(sent, Err(LedgerError::OutcomeUnknown { .. })),
        "{sent:?}"
    );
    // One is there, whichever it is: never a reason to open another.
    assert!(matches!(pr.check(&intent), Check::Unreadable(_)));
    *api.0.borrow_mut() = json!({ "number": 12 });
    assert_eq!(pr.check(&intent), Check::Found("12".into()));
}
