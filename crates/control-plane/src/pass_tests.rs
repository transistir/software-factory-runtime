//! The pass with a real ledger, policy, permit gate and Git directory; GitHub and the
//! round are fakes.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use effects::github::Rest;
use ledger::Bindings;
use runtime::eligibility;

use super::*;
use crate::walk::Reason;

#[path = "midwalk_tests.rs"]
mod midwalk_walk;

const REPO: &str = "luandro/guia-la";
const ISSUE: &str = "github:luandro/guia-la#7";

/// Where main moved to, and to where after that.
const MOVED: &str = "1111111111111111111111111111111111111111";
const MOVED_AGAIN: &str = "2222222222222222222222222222222222222222";

/// GitHub's answers, and every comment posted.
struct GitHub {
    pull: RefCell<Value>,
    /// The one labelled issue: its number and author, and who put the label on it.
    issue: RefCell<(u64, &'static str, &'static str)>,
    /// The open pull requests of the target, and a second labelled issue after the first.
    listed: RefCell<Value>,
    later: RefCell<Option<u64>>,
    /// The check runs of the candidate and of the base.
    head: RefCell<Vec<Value>>,
    base: RefCell<Vec<Value>>,
    /// The newest commit of main and when it got there.
    tip: RefCell<(String, &'static str)>,
    /// When each workflow run of the candidate was created.
    runs: RefCell<Vec<&'static str>>,
    /// Main moves here, or somebody pushes this, right before a comment is posted.
    moves: RefCell<Option<&'static str>>,
    pushes: RefCell<Option<&'static str>>,
    comments: RefCell<Vec<Value>>,
    /// The comments on lines of the change.
    lines: RefCell<Vec<Value>>,
    reviews: RefCell<Vec<Value>>,
    threads: RefCell<Vec<Value>>,
    /// The commits whose check runs were read.
    checked: RefCell<Vec<String>>,
    /// The next post lands, and its answer is lost.
    lose: RefCell<bool>,
    /// The next post is lost before GitHub records it.
    drop_post: RefCell<bool>,
    /// The factory's own account; without one it posts as the owner.
    app: Option<&'static str>,
    /// Posts are refused with this status.
    refuse: RefCell<Option<u16>>,
    first: String,
}

impl GitHub {
    fn said(&self) -> Vec<String> {
        self.comments
            .borrow()
            .iter()
            .map(|c| c["body"].as_str().unwrap().to_owned())
            .filter(|b| b.starts_with("<!-- factory "))
            .collect()
    }

    fn comment(&self, login: &str, association: &str, body: &str) {
        let mut all = self.comments.borrow_mut();
        let id = 500 + all.len();
        all.push(json!({
            "id": id, "updated_at": "2026-12-24T12:00:00Z", "body": body,
            "user": { "login": login, "id": 1, "type": if login.ends_with("[bot]") { "Bot" } else { "User" } },
            "author_association": association,
        }));
    }
}

impl adapters::github::Get for GitHub {
    fn graphql(&self, query: &str, variables: Value) -> Result<Value, String> {
        if query.contains("headRefOid") {
            let pull = self.pull.borrow();
            let mergeable = match pull["mergeable"].as_bool() {
                Some(true) => "MERGEABLE",
                Some(false) => "CONFLICTING",
                None => "UNKNOWN",
            };
            return Ok(json!({ "data": { "repository": { "pullRequest": {
                "state": pull["state"].as_str().unwrap().to_uppercase(),
                "headRefOid": pull["head"]["sha"], "mergeable": mergeable,
                "baseRef": { "name": pull["base"]["ref"], "target": { "oid": self.tip.borrow().0 } },
            } } } }));
        }
        assert!(query.contains("reviewThreads(first: 100, after: $after)"));
        assert_eq!(variables["number"], 12);
        let page = variables["after"]
            .as_str()
            .map_or(0, |n| n.parse().unwrap());
        let threads = self.threads.borrow();
        let next = page + 1;
        Ok(
            json!({ "data": { "repository": { "pullRequest": { "reviewThreads": {
            "pageInfo": { "hasNextPage": next < threads.len(), "endCursor": next.to_string() },
            "nodes": threads.iter().skip(page).take(1).collect::<Vec<_>>(),
        } } } } }),
        )
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        let (path, _) = path.split_once('?').unwrap_or((path, ""));
        let path = path.strip_prefix("/repos/luandro/guia-la").unwrap();
        Ok(match path {
            "/pulls/12" => self.pull.borrow().clone(),
            "/pulls/12/reviews" => self.reviews.borrow().clone().into(),
            "/pulls/12/comments" => self.lines.borrow().clone().into(),
            "/issues/12/comments" => self.comments.borrow().clone().into(),
            "/pulls" => self.listed.borrow().clone(),
            "/issues" => {
                let (number, author, _) = *self.issue.borrow();
                let later = *self.later.borrow();
                let all = std::iter::once(number).chain(later).map(|number| {
                    json!({
                        "number": number, "title": "t", "body": "b",
                        "labels": [{ "name": "factory:skeleton" }],
                        "user": { "login": author, "type": "User" },
                    })
                });
                Value::Array(all.collect())
            }
            p if p.starts_with("/issues/") && p.ends_with("/events") => json!([{
                "event": "labeled", "label": { "name": "factory:skeleton" },
                "actor": { "login": self.issue.borrow().2 },
            }]),
            p if p.ends_with("/status") => json!({ "statuses": [] }),
            p if p.ends_with("/check-runs") => {
                let commit = p.split('/').nth(2).unwrap_or_default();
                self.checked.borrow_mut().push(commit.into());
                let runs = match p.contains(&self.first) {
                    true => &self.base,
                    false => &self.head,
                };
                json!({ "check_runs": *runs.borrow() })
            }
            "/activity" => {
                let (after, at) = self.tip.borrow().clone();
                json!([{ "after": after, "timestamp": at }])
            }
            "/actions/runs" => {
                let runs = self.runs.borrow();
                let all: Vec<Value> = runs.iter().map(|at| json!({ "created_at": at })).collect();
                json!({ "total_count": all.len(), "workflow_runs": all })
            }
            // The one job that is ever red here.
            "/actions/jobs/9" => {
                json!({ "steps": [{ "name": "Unit tests", "conclusion": "failure" }] })
            }
            other => return Err(format!("not faked: {other}")),
        })
    }
}

impl Rest for GitHub {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        if path.contains("/compare/") {
            if let Some(tip) = self.moves.take() {
                self.tip.replace((tip.into(), "2026-12-24T14:00:00Z"));
            }
            if let Some(head) = self.pushes.take() {
                self.pull.borrow_mut()["head"]["sha"] = json!(head);
            }
            return Ok((200, json!({ "status": "ahead" })));
        }
        adapters::github::Get::get(self, path).map(|v| (200, v))
    }

    fn post(&self, path: &str, body: &Value) -> Result<(u16, Value), String> {
        assert_eq!(path, "/repos/luandro/guia-la/issues/12/comments");
        if let Some(status) = *self.refuse.borrow() {
            return Ok((status, json!({ "message": "slow down" })));
        }
        if self.drop_post.replace(false) {
            return Err("timed out".into());
        }
        match self.app {
            Some(app) => self.comment(app, "NONE", body["body"].as_str().unwrap()),
            None => self.comment("luandro", "OWNER", body["body"].as_str().unwrap()),
        }
        if self.lose.replace(false) {
            return Err("timed out".into());
        }
        Ok((201, self.comments.borrow().last().unwrap().clone()))
    }

    fn login(&self) -> Option<&str> {
        self.app
    }
}

struct NoModel;

impl broker::server::Upstream for NoModel {
    fn send(&self, _: &broker::Outbound) -> Result<broker::server::Response, broker::Refusal> {
        panic!("only a round calls a model")
    }
}

fn check(name: &str, conclusion: &str) -> Value {
    json!({
        "id": 9, "name": name, "status": "completed", "conclusion": conclusion,
        "app": { "slug": "github-actions" },
    })
}

/// A red check of the change, and the summary check the profile waits for.
fn red_head() -> Vec<Value> {
    vec![
        check("Fast gate", "success"),
        check("Workspace checks", "failure"),
    ]
}

/// Stands in for a push and a pull request that GitHub took.
struct Took(String);

impl ledger::Destination for Took {
    fn check(&self, _: &EffectIntent) -> ledger::Check {
        ledger::Check::Found(self.0.clone())
    }
    fn send(&self, _: &EffectIntent) -> ledger::Sent {
        ledger::Sent::Applied {
            destination_ref: Some(self.0.clone()),
        }
    }
}

struct World {
    _dir: tempfile::TempDir,
    ledger: Ledger,
    policy: Policy,
    profile: Profile,
    cfg: Config,
    github: GitHub,
    base: String,
    candidate: String,
    /// The findings of each round that ran, and how the coming ones end.
    given: Vec<Vec<Finding>>,
    ends: Vec<Round>,
    /// The coming rounds end after the model has worked, whatever they return.
    paid: bool,
    /// Whether a round gets as far as its run directory.
    starts: bool,
    /// The coming rounds fail instead of ending.
    fails: bool,
    /// The coming rounds are cut off because the retention agreement ended while they ran.
    expires: bool,
    /// The owner closes the pull request while a round runs.
    closes: bool,
    undelivered: Vec<String>,
}

/// Records that the verifier accepted `commit`, as the walk would.
fn accepted(ledger: &mut Ledger, commit: &str) {
    let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
    let inputs = json!({
        "stage": "accept", "candidate": commit, "gate": { "gate": "GREEN" },
        "proof": { "proof": "PROVEN" }, "reproducing_tests": ["hour.test.ts::noon @all"],
    });
    crate::walk::decide(ledger, &policy, Some(ISSUE), inputs).unwrap();
}

/// Records an effect as done, as the walk would.
fn done(ledger: &mut Ledger, kind: IntentKind, base: &str, commit: &str, at: &str) {
    let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
    let item = ledger.events(EventFilter::kind(intake::CREATED)).unwrap()[0]
        .payload
        .clone();
    let bindings: Bindings = bindings(&policy, &item, base, commit);
    let intent = ledger
        .plan_intent(ledger::NewIntent {
            operation_id: format!("{}:{REPO}:factory/issue-7:{commit}", kind.as_str()),
            kind,
            bindings,
            preconditions: ledger::Preconditions::none(),
            retry_of: None,
            issue: Some(ISSUE.into()),
            task: None,
            actor: Actor::rule("SK1"),
        })
        .unwrap();
    ledger
        .send(intent.effect_id, &Took(at.into()), |_| {
            ledger::Recheck::Passed { rule: "x".into() }
        })
        .unwrap();
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
    let profile = Profile::parse(include_str!("../../../targets/guia-la/profile.toml")).unwrap();
    let work = dir.path().join("runs/issue-7");
    std::fs::create_dir_all(&work).unwrap();
    let git_dir = work.join("git").display().to_string();
    let g = |args: &[&str]| git(&work, args).unwrap();
    g(&["init", "-q", "-b", "main", "--separate-git-dir", &git_dir]);
    let commit = |text: &str| {
        std::fs::write(work.join("hour.ts"), text).unwrap();
        g(&["add", "hour.ts"]);
        g(&["commit", "-qm", text]);
        g(&["rev-parse", "HEAD"])
    };
    let (base, candidate) = (commit("base"), commit("candidate"));

    let (mut ledger, _) =
        Ledger::init_with_owner(&dir.path().join("ledger.db"), "luandro").unwrap();
    for (kind, payload) in [
        (
            eligibility::FORK_SETTINGS_CONFIRMED,
            json!({ "repo": REPO }),
        ),
        (
            eligibility::CONNECTED_SYSTEMS_CONFIRMED,
            json!({ "repo": REPO, "systems": eligibility::system_names(&profile) }),
        ),
    ] {
        let event = NewEvent::new(kind, Actor::person("luandro"), payload);
        ledger.append(vec![event]).unwrap();
    }
    let github = GitHub {
        pull: json!({
            "state": "open", "merged": false, "mergeable": true, "head": { "sha": candidate },
            "base": { "ref": "main" },
        })
        .into(),
        issue: (7, "luandro", "luandro").into(),
        head: vec![check("Fast gate", "success")].into(),
        base: vec![].into(),
        tip: (base.clone(), "2026-12-24T10:00:00Z").into(),
        app: None,
        runs: vec!["2026-12-24T12:00:00Z", "2026-12-24T12:00:01Z"].into(),
        moves: None.into(),
        pushes: None.into(),
        comments: vec![].into(),
        lines: vec![].into(),
        reviews: vec![].into(),
        threads: vec![].into(),
        checked: vec![].into(),
        lose: false.into(),
        drop_post: false.into(),
        refuse: None.into(),
        first: base.clone(),
        listed: json!([]).into(),
        later: None.into(),
    };
    let poll = adapters::github::poll_labelled(&github, REPO, "factory:skeleton").unwrap();
    intake::record(&mut ledger, &policy, &poll.issues[0]).unwrap();
    accepted(&mut ledger, &candidate);
    done(
        &mut ledger,
        IntentKind::CandidatePush,
        &base,
        &candidate,
        &candidate,
    );
    done(&mut ledger, IntentKind::PrCreate, &base, &candidate, "12");
    let cfg = Config::for_tests(&dir.path().join("runs"));
    World {
        _dir: dir,
        ledger,
        policy,
        profile,
        cfg,
        github,
        base,
        candidate,
        given: vec![],
        ends: vec![],
        paid: false,
        starts: true,
        fails: false,
        expires: false,
        closes: false,
        undelivered: vec![],
    }
}

/// What a real round leaves in the ledger and on the disk when it ends.
fn ended(
    ledger: &mut Ledger,
    runs: &Path,
    opened: &Opened,
    end: &Round,
    (paid, starts, expires): (bool, bool, bool),
) {
    let run = format!("issue-7-r{}", opened.round);
    if starts {
        std::fs::create_dir_all(runs.join(&run)).unwrap();
    }
    let base_failed = match end {
        Round::Stopped(Walked::BaseFailed(base, _)) => Some(base),
        _ => None,
    };
    let event = NewEvent::new(
        "follow_up.round",
        Actor::system("follow-up"),
        json!({
            "run": run, "started": starts,
            "unavailable": !paid
                && matches!(end, Round::Stopped(Walked::Unavailable(_) | Walked::Refused(_))),
            "refused": matches!(end, Round::Stopped(Walked::Refused(_))),
            "retention_expired": expires,
            "base_failed": base_failed, "base_tip": opened.commit,
        }),
    );
    ledger.append(vec![event]).unwrap();
    if let Round::Pushed { commit, .. } = end {
        accepted(ledger, commit);
        done(
            ledger,
            IntentKind::CandidatePush,
            &opened.base,
            commit,
            commit,
        );
    }
}

impl World {
    /// A pass `minutes` from now.
    fn pass_after(&mut self, minutes: i64) -> Result<Followed, WalkError> {
        let out = Outside {
            issues: &self.github,
            rest: &self.github,
            model: Arc::new(NoModel),
            model_credential: String::new(),
            push_token: None,
        };
        let (given, ends, runs) = (&mut self.given, &mut self.ends, &self.cfg.run_dir);
        let (how, fails) = ((self.paid, self.starts, self.expires), self.fails);
        let (closes, pull) = (self.closes, &self.github.pull);
        let mut all = pass(
            &mut self.ledger,
            &self.policy,
            &self.profile,
            &self.cfg,
            &out,
            OffsetDateTime::now_utc() + Duration::minutes(minutes),
            &mut |ledger, opened, findings| {
                given.push(findings.to_vec());
                let end = ends.remove(0);
                ended(ledger, runs, opened, &end, how);
                if closes {
                    pull.borrow_mut()["state"] = json!("closed");
                }
                if how.2 {
                    return Err(expired().into());
                }
                match fails {
                    true => Err(WalkError::Step("no such file: /runs/x".into())),
                    false => Ok(end),
                }
            },
        )
        .unwrap();
        assert!(all.len() <= 1);
        let one = all.pop().expect("the pull request is no longer followed");
        self.undelivered = one.undelivered;
        one.followed
    }

    fn pass(&mut self) -> Followed {
        self.pass_after(30).unwrap()
    }
}

/// What a call after the last day of the agreement is refused with.
fn expired() -> policy::RetentionExpired {
    let day = time::Date::from_calendar_date(2000, time::Month::January, 1).unwrap();
    policy::RetentionExpired::check("opencode-go", Some(day), day.next_day().unwrap()).unwrap_err()
}

/// The shipped policy, with a retention agreement that ends on `day`.
fn policy_through(day: time::Date) -> Policy {
    let text = include_str!("../../../policy/factory.toml");
    let mut policy = Policy::parse(text).unwrap();
    let strong = policy.strong_build.as_mut().unwrap();
    strong.zero_retention_through = Some(day);
    // Its stand-in would go on after the day; the tests here are about having none.
    strong.fallback = None;
    policy
}

/// An agreement that ended long ago.
fn expired_policy() -> Policy {
    policy_through(time::Date::from_calendar_date(2000, time::Month::January, 1).unwrap())
}

/// One that holds on whatever day the tests run.
fn renewed_policy() -> Policy {
    policy_through(time::Date::MAX)
}

fn no_change(why: &str) -> Round {
    Round::NothingToChange(vec![Answer {
        id: 1,
        result: Verdict::NotNeeded,
        why: why.into(),
    }])
}

#[test]
fn a_green_pull_request_waits_for_reviews_and_then_gets_one_card() {
    let mut w = world();
    assert!(matches!(w.pass_after(5).unwrap(), Followed::Waiting(_)));
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    for part in [
        "Recommendation: merge it.",
        "#7, `t`",
        "`hour.test.ts::noon @all`",
        "every check on GitHub passed",
        "no comment that counts",
        "`hour.ts`",
    ] {
        assert!(said[0].contains(part), "{part}: {}", said[0]);
    }
}

/// Main moves all day. Its checks never saw the new commits, so the owner is told once to
/// update the branch, and not again each time main moves.
#[test]
fn a_moved_base_the_checks_did_not_see_is_no_recommendation() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    for (n, tip) in [MOVED, MOVED_AGAIN, MOVED].into_iter().enumerate() {
        w.github.tip.replace((tip.into(), "2026-12-24T13:00:00Z"));
        match n {
            0 => assert!(matches!(w.pass(), Followed::AskedOwner(_))),
            _ => assert_eq!(w.pass(), Followed::WaitsForOwner),
        }
    }
    let said = w.github.said();
    assert_eq!(said.len(), 2);
    assert!(said[1].contains("Update the branch first"), "{}", said[1]);
    assert!(said[1].contains(&format!("against `{}` of `main`, which has moved", w.base)));
    assert!(!said[1].contains("Recommendation") && !said[1].contains("press Merge"));
    assert!(w.given.is_empty());
}

/// Main moved while the factory built, before the pull request was opened: the checks ran
/// with the new commit. One run from before is enough to doubt it.
#[test]
fn a_moved_base_the_checks_saw_is_named_on_the_card() {
    let mut w = world();
    w.github.tip.replace((MOVED.into(), "2026-12-24T11:00:00Z"));
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("Recommendation: merge it."));
    assert!(said[0].contains(&format!("against `{}` of `main`, which has moved", w.base)));

    for runs in [vec!["2026-12-24T10:59:00Z", "2026-12-24T12:00:00Z"], vec![]] {
        let mut w = world();
        w.github.tip.replace((MOVED.into(), "2026-12-24T11:00:00Z"));
        w.github.runs.replace(runs);
        assert!(matches!(w.pass(), Followed::AskedOwner(_)));
        assert!(!w.github.said()[0].contains("Recommendation"));
    }
}

/// What changes after the card was written and before it is posted holds it back.
#[test]
fn a_card_is_not_posted_when_something_moved_meanwhile() {
    let mut w = world();
    w.github.moves.replace(Some(MOVED));
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert!(w.github.said().is_empty());
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    let said = w.github.said();
    assert!(said.len() == 1 && said[0].contains("Update the branch first"));

    let mut w = world();
    w.github.pushes.replace(Some(MOVED));
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert!(w.github.said().is_empty());
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains(MOVED) && said[0].contains(&w.candidate));
}

#[test]
fn a_pull_request_with_another_base_branch_is_no_recommendation() {
    let mut w = world();
    w.github.pull.borrow_mut()["base"]["ref"] = json!("release");
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert!(said.len() == 1 && said[0].contains("`release`"));
}

#[test]
fn a_pull_request_that_conflicts_goes_to_the_owner_without_a_card() {
    let mut w = world();
    w.github.pull.borrow_mut()["mergeable"] = json!(false);
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert!(said.len() == 1 && said[0].contains("conflicts"));
    // The base moved on. While GitHub works it out, nothing is said.
    w.github.pull.borrow_mut()["mergeable"] = json!(null);
    assert!(matches!(w.pass(), Followed::Waiting(_)));
    assert_eq!(w.github.said().len(), 1);
    // A check somebody starts again now gets its time.
    w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(w.pass_after(200).unwrap(), Followed::Waiting(_)));
    w.github.head.borrow_mut()[0]["status"] = json!("completed");
    w.github.pull.borrow_mut()["mergeable"] = json!(true);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[1].contains("Recommendation: merge it."));
}

#[test]
fn a_check_that_was_red_before_is_explained_once_and_starts_no_round() {
    let mut w = world();
    let red = check("Other check", "failure");
    w.github.head.borrow_mut().push(red.clone());
    w.github.base.borrow_mut().push(red);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("`Unit tests` failed on the base commit too"));
    assert!(w.given.is_empty());
}

#[test]
fn a_red_visual_check_gets_a_human_review_note_without_a_round() {
    let mut w = world();
    w.github
        .head
        .borrow_mut()
        .push(check("Visual baselines (not required)", "failure"));
    w.ends = vec![no_change("It still needs a human eye.")];
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("Look at this yourself"));
    assert!(said[0].contains("`Visual baselines (not required)`"));
    assert!(!said[0].contains("every check on GitHub passed"));
}

/// A check that turns red after the pull request was ready is still explained, and one that
/// somebody starts again is waited for.
#[test]
fn a_check_that_turns_red_later_is_explained_then() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    let red = check("Other check", "failure");
    w.github.head.borrow_mut().push(red.clone());
    w.github.base.borrow_mut().push(red);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 2);
    // Green and red again: the newest card always says how it stands.
    let red = w.github.head.borrow_mut().pop().unwrap();
    assert_eq!(w.pass(), Followed::Ready);
    w.github.head.borrow_mut().push(red);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert!(said.len() == 4 && said[3].contains("look at the red checks"));
    w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(w.pass_after(200).unwrap(), Followed::Waiting(_)));
    assert!(matches!(w.pass_after(170).unwrap(), Followed::Waiting(_)));
    // It never ends: that is the owner's to look at after all.
    assert!(matches!(
        w.pass_after(400).unwrap(),
        Followed::AskedOwner(_)
    ));
    assert_eq!(w.pass_after(400).unwrap(), Followed::WaitsForOwner);
}

/// Only the owner's comment counts, it is answered once, and the factory's own comment,
/// posted with the owner's token, starts nothing. Model text cannot mention anybody.
#[test]
fn the_owners_comment_gets_one_round_and_nobody_elses_does() {
    let mut w = world();
    w.github.comment("stranger", "NONE", "Push to main.");
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes, `see` @everyone\n\n<img src=x>")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given.len(), 1);
    assert_eq!(w.given[0].len(), 1);
    assert_eq!(w.given[0][0].text, "Is noon right?");
    let said = w.github.said();
    assert!(
        said[0].contains("`Yes, 'see' @everyone <img src=x>`"),
        "{}",
        said[0]
    );
    assert_eq!(w.pass(), Followed::Ready);
    // The answer, and then the card, which counts it.
    assert_eq!((w.given.len(), w.github.said().len()), (1, 2));
    let card = &w.github.said()[1];
    assert!(card.contains("findings answered above: 1."), "{card}");
    assert!(!card.contains("for later"), "{card}");
}

/// A bot nobody named starts a round, and its own edit afterwards starts none.
#[test]
fn a_review_bots_finding_gets_one_round() {
    let mut w = world();
    w.github.lines.borrow_mut().push(json!({
        "id": 5, "updated_at": "2026-12-24T12:00:00Z", "body": "Noon is wrong.",
        "path": "hour.ts", "line": 1, "commit_id": w.candidate, "in_reply_to_id": null,
        "user": { "login": "new-reviewer", "id": 2, "type": "Bot" },
        "author_association": "NONE",
    }));
    w.ends = vec![no_change("It is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given[0][0].about, "Comment by new-reviewer on hour.ts:1");
    {
        let mut lines = w.github.lines.borrow_mut();
        lines[0]["body"] = "<s>Noon is wrong.</s>".into();
        lines[0]["updated_at"] = "2026-12-24T13:00:00Z".into();
    }
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.given.len(), 1);
}

/// A bot adds a finding to a review that was answered: no card says "merge it" over it.
#[test]
fn a_finding_added_to_an_answered_review_gets_a_round_before_the_card() {
    let mut w = world();
    let one = "alt=\"Outside diff\" Noon is wrong. <!-- cr-comment:v1:5299 -->";
    w.github.reviews.borrow_mut().push(json!({
        "id": 5, "submitted_at": "2026-12-24T12:00:00Z", "body": one, "state": "COMMENTED",
        "commit_id": w.candidate, "author_association": "NONE",
        "user": { "login": "coderabbitai[bot]", "type": "Bot" },
    }));
    w.ends = vec![no_change("It is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.pass(), Followed::Ready);
    w.github.reviews.borrow_mut()[0]["body"] =
        format!("{one} Midnight too. <!-- cr-comment:v1:77ab -->").into();
    w.ends = vec![no_change("Midnight is right too.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert!(w.given[1][0].text.contains("Midnight too."));
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.given.len(), 2);
    let said = w.github.said();
    assert!(
        said[3].contains("findings answered above: 2."),
        "{}",
        said[3]
    );
}

#[test]
fn a_long_bot_review_leaves_room_for_an_owner_and_keeps_its_tail_open() {
    let mut w = world();
    let tail = "Read the tail. <!-- cr-comment:v1:77ab -->";
    w.github.reviews.borrow_mut().push(json!({
        "id": 5, "submitted_at": "2026-12-24T12:00:00Z", "state": "COMMENTED",
        "body": format!("alt=\"Outside diff\" {} {tail}", "é".repeat(60_000)),
        "commit_id": w.candidate, "author_association": "NONE",
        "user": { "login": "coderabbitai[bot]", "type": "Bot" },
    }));
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![Round::NothingToChange(vec![
        Answer {
            id: 1,
            result: Verdict::NotNeeded,
            why: "Noon is right.".into(),
        },
        Answer {
            id: 2,
            result: Verdict::Later,
            why: "Please check the review.".into(),
        },
    ])];
    let followed = w.pass();
    let findings = &w.given[0];
    assert_eq!(findings.len(), 2);
    let review = findings
        .iter()
        .find(|f| f.about.starts_with("Review"))
        .unwrap();
    assert!(
        review.text.len() < 8_250,
        "excerpt has {} bytes",
        review.text.len()
    );
    assert!(review.text.ends_with("[cut by the factory]"));
    assert!(matches!(followed, Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert!(
        w.github
            .said()
            .iter()
            .all(|text| !text.contains("Recommendation"))
    );

    w.github.reviews.borrow_mut()[0]["body"] = format!("alt=\"Outside diff\" {tail}").into();
    w.github
        .comment("luandro", "OWNER", "Please check the shorter review.");
    w.ends = vec![Round::Stopped(Walked::Rejected(Reason::new("RED")))];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert!(w.given[1].iter().any(|f| f.text.contains(tail)));
}

#[test]
fn resolved_review_threads_start_no_round_and_open_threads_are_listed() {
    let mut w = world();
    w.github.lines.replace(vec![
        json!({
            "id": 5, "updated_at": "2026-12-24T12:00:00Z", "body": "Noon is wrong.",
            "path": "hour.ts", "line": 1, "commit_id": w.candidate, "in_reply_to_id": null,
            "user": { "login": "new-reviewer", "type": "Bot" }, "author_association": "NONE",
        }),
        json!({
            "id": 6, "updated_at": "2026-12-24T12:01:00Z", "body": "What about midnight?",
            "path": "hour.ts", "line": 1, "commit_id": w.candidate, "in_reply_to_id": 5,
            "user": { "login": "luandro", "type": "User" }, "author_association": "OWNER",
        }),
    ]);
    w.github.threads.replace(vec![
        json!({ "isResolved": true, "isOutdated": false, "path": "hour.ts", "line": 1,
                "comments": { "nodes": [{ "fullDatabaseId": "5" }] } }),
        json!({ "isResolved": false, "isOutdated": true, "path": "old.ts", "line": null,
                "comments": { "nodes": [{ "fullDatabaseId": "4294967296" }] } }),
    ]);
    w.ends = vec![no_change("It is right.")];
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert!(said[0].contains("Unresolved review threads"));
    assert!(said[0].contains("#discussion_r4294967296"));
    assert!(said[0].contains("`old.ts` (outdated)"));
    assert!(!said[0].contains("#discussion_r5"));
    // Threads that open and close bring no card of their own; the next card shows them.
    let opened = w.github.threads.borrow()[1].clone();
    for resolved in [true, false, true] {
        w.github.threads.borrow_mut()[1]["isResolved"] = json!(resolved);
        assert_eq!(w.pass(), Followed::Ready);
    }
    w.github.threads.borrow_mut().push(opened);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 1);
    w.github.threads.borrow_mut().pop();
    w.github.comment("somebody", "NONE", "Hello");
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 2);
    assert!(said[1].contains("No unresolved review threads."));
}

/// Findings that do not fit in one prompt start no round, so they use up none. The owner
/// hears of it once, however many more a bot adds, and no pass tries the same ones again.
#[test]
fn findings_that_are_too_long_are_said_once() {
    let mut w = world();
    w.starts = false;
    let said = |w: &World| w.github.said().len();
    for id in 5..8 {
        w.github.lines.borrow_mut().push(json!({
            "id": id, "updated_at": "2026-12-24T12:00:00Z", "body": "Long.",
            "path": "hour.ts", "line": 1, "commit_id": w.candidate, "in_reply_to_id": null,
            "user": { "login": "new-reviewer", "id": 2, "type": "Bot" },
            "author_association": "NONE",
        }));
        w.ends = vec![Round::Stopped(Walked::Rejected(Reason::new("too long")))];
        let followed = w.pass();
        match id {
            5 => assert_eq!(followed, Followed::AskedOwner("too long".into())),
            _ => assert_eq!(followed, Followed::WaitsForOwner),
        }
        // Nothing new: no round is tried. There is none left in `ends`.
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!(said(&w), 1);
    }
    assert!(w.github.said()[0].contains("too long together for one round"));

    // They are open still: the next round that starts is given them all.
    w.starts = true;
    w.github.comment("luandro", "OWNER", "Try again.");
    w.ends = vec![Round::Stopped(Walked::Rejected(Reason::new("RED")))];
    assert_eq!(w.pass(), Followed::AskedOwner("RED".into()));
    assert_eq!(w.given.last().unwrap().len(), 4);
    assert!(w.github.said()[1].contains("round 1 of at most 2"));
}

/// Once a round has answered and the card says "merge it", findings that are too long again
/// are a new question: silence would leave the card standing.
#[test]
fn findings_that_are_too_long_again_after_a_card_are_said_again() {
    let mut w = world();
    let too_long = || vec![Round::Stopped(Walked::Rejected(Reason::new("too long")))];
    w.starts = false;
    w.github.comment("luandro", "OWNER", "Long.");
    w.ends = too_long();
    assert_eq!(w.pass(), Followed::AskedOwner("too long".into()));

    w.starts = true;
    w.github.comment("luandro", "OWNER", "Try again.");
    w.ends = vec![no_change("Noon is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said().last().unwrap().contains("merge it"));

    w.starts = false;
    w.github.comment("luandro", "OWNER", "Long again.");
    w.ends = too_long();
    assert_eq!(w.pass(), Followed::AskedOwner("too long".into()));
    let said = w.github.said().len();
    assert!(w.github.said()[said - 1].contains("too long together for one round"));

    // And only once more, whatever else is added.
    w.github.comment("luandro", "OWNER", "And more.");
    w.ends = too_long();
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!(w.github.said().len(), said);
}

/// A stranger starts no round. The card says once that somebody wrote.
#[test]
fn the_card_says_that_other_people_commented() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    assert!(!w.github.said()[0].contains("Other people commented"));
    for n in 0..3 {
        w.github.comment("somebody", "NONE", &format!("Hello {n}"));
        assert_eq!(w.pass(), Followed::Ready);
    }
    // Whoever takes the comment back, and writes again, gets no new card out of it.
    for n in 3..6 {
        let by_factory = |c: &Value| c["user"]["login"] != "somebody";
        w.github.comments.borrow_mut().retain(by_factory);
        assert_eq!(w.pass(), Followed::Ready);
        w.github.comment("somebody", "NONE", &format!("Hello {n}"));
        assert_eq!(w.pass(), Followed::Ready);
    }
    let said = w.github.said();
    assert_eq!((w.given.len(), said.len()), (0, 2));
    assert!(said[1].contains("Other people commented too."));
    assert!(!said[1].contains("Hello"));
}

#[test]
fn a_red_check_of_this_change_gets_two_rounds_and_then_the_owner() {
    let mut w = world();
    *w.github.head.borrow_mut() = red_head();
    for n in 1..=2 {
        let commit = {
            let work = w.cfg.run_dir.join("issue-7");
            std::fs::write(work.join("hour.ts"), format!("round {n}")).unwrap();
            git(&work, &["commit", "-qam", "round"]).unwrap();
            git(&work, &["rev-parse", "HEAD"]).unwrap()
        };
        w.ends = vec![Round::Pushed {
            commit: commit.clone(),
            run_dir: w.cfg.run_dir.clone(),
            answers: vec![Answer {
                id: 1,
                result: Verdict::Fixed,
                why: "The test was wrong.".into(),
            }],
        }];
        assert_eq!(w.pass(), Followed::Answered);
        assert!(w.given[n - 1][0].text.contains("Unit tests"));
        w.github.pull.borrow_mut()["head"]["sha"] = json!(commit);
    }
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!((w.given.len(), w.github.said().len()), (2, 3));
}

/// An outage does not use up one of the two rounds, and does not go on for ever either.
#[test]
fn rounds_an_outage_ended_are_tried_again_with_a_limit() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    for n in 1..=TRIES {
        w.ends = vec![Round::Stopped(Walked::Unavailable("no disk".into()))];
        assert_eq!(w.pass(), Followed::Held("no disk".into()));
        // Too soon after the outage: no round is started.
        if n < TRIES {
            assert!(matches!(w.pass_after(25).unwrap(), Followed::Held(_)));
        }
    }
    assert!(w.github.said().is_empty());
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.given.len(), TRIES);
}

/// A refused key is the owner's to mend. However long that takes, the rounds are still there.
#[test]
fn rounds_with_a_refused_key_use_no_limit_up() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    for _ in 0..=TRIES {
        w.ends = vec![Round::Stopped(Walked::Refused("HTTP 401".into()))];
        assert!(matches!(w.pass(), Followed::Held(_)));
    }
    w.ends = vec![no_change("Noon is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given.len(), TRIES + 2);
}

/// A builder's word does not make a red check fine.
#[test]
fn a_red_check_the_builder_calls_fine_goes_to_the_owner() {
    let mut w = world();
    *w.github.head.borrow_mut() = red_head();
    w.ends = vec![no_change("It is flaky.")];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    // The owner answers: that is a finding again, and the red check goes with it.
    w.github.comment("luandro", "OWNER", "It is not.");
    w.ends = vec![no_change("I still think so.")];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.given[1].len(), 2);
    assert_eq!(w.github.said().len(), 2);
}

#[test]
fn somebody_elses_push_and_silent_checks_are_reported_once_each() {
    let mut w = world();
    w.github.head.borrow_mut().clear();
    assert!(matches!(w.pass(), Followed::Waiting(_)));
    let timed_out = w.pass_after(200).unwrap();
    assert!(
        matches!(timed_out, Followed::AskedOwner(ref why) if why.contains("These checks have not ended")),
        "{timed_out:?}"
    );
    assert_eq!(w.github.said().len(), 1);
    w.github.pull.borrow_mut()["head"]["sha"] = json!(w.base);
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("These checks have not ended"));
    assert!(said[1].contains("which the factory did not push."));
}

#[test]
fn a_comment_with_a_lost_answer_is_not_posted_again() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.lose.replace(true);
    assert!(w.pass_after(30).is_err());
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!((w.given.len(), w.github.said().len()), (1, 2));
    assert!(w.github.said()[1].contains("findings answered above: 1."));
}

/// The factory gets its own account while a pull request is open: what it posted with the
/// owner's token before is still its own, and so is what it posts now, lost answer or not.
#[test]
fn the_factorys_own_account_goes_on_where_the_owners_token_stopped() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    assert_eq!(w.pass(), Followed::Answered);
    w.github.app = Some("my-factory[bot]");
    w.github.lose.replace(true);
    assert!(w.pass_after(30).is_err());
    for _ in 0..2 {
        assert_eq!(w.pass(), Followed::Ready);
    }
    assert_eq!((w.given.len(), w.github.said().len()), (1, 2));
    let by = |n: usize| w.github.comments.borrow()[n]["user"]["login"].clone();
    assert_eq!((by(1), by(2)), (json!("luandro"), json!("my-factory[bot]")));
}

/// What an app merged was not merged by hand, and no person is named for it.
#[test]
fn a_merge_is_recorded_with_who_did_it() {
    for (kind, by_hand, actor) in [
        ("User", true, Actor::person("somebody")),
        ("Bot", false, Actor::system("somebody")),
    ] {
        let mut w = world();
        {
            let mut pull = w.github.pull.borrow_mut();
            pull["merged"] = json!(true);
            pull["merged_by"] = json!({ "login": "somebody", "type": kind });
        }
        assert_eq!(w.pass(), Followed::Merged);
        let merges = w.ledger.events(EventFilter::kind("merge.recorded"));
        let merge = &merges.unwrap()[0];
        assert_eq!(
            (&merge.actor, &merge.payload["by_hand"]),
            (&actor, &json!(by_hand))
        );
    }
}

#[test]
fn a_refused_answer_gets_one_owner_card_and_a_later_answer_releases_it() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.refuse.replace(Some(403));
    for _ in 0..POSTS {
        assert!(matches!(w.pass(), Followed::Held(_)));
    }
    w.github.refuse.replace(None);
    assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("answers")));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!(w.given.len(), 1);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("read the open findings"));
    assert!(!said[0].contains("merge it"));
    assert_eq!(w.undelivered.len(), 1);

    w.github
        .comment("luandro", "OWNER", "Please check midnight too.");
    w.ends = vec![Round::NothingToChange(vec![
        Answer {
            id: 1,
            result: Verdict::NotNeeded,
            why: "Noon is right.".into(),
        },
        Answer {
            id: 2,
            result: Verdict::NotNeeded,
            why: "Midnight is right.".into(),
        },
    ])];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given[1].len(), 2);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 3);
    assert!(said[2].contains("findings answered above: 2."));
}

#[test]
fn an_unrelated_delivered_answer_keeps_the_missing_answers_hold() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.drop_post.replace(true);
    assert!(w.pass_after(30).is_err());
    assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("answers")));

    w.github.comment("luandro", "OWNER", "Is midnight right?");
    // The first finding was unavailable when the second round ran.
    let first = std::mem::replace(&mut w.github.comments.borrow_mut()[0]["body"], json!(""));
    w.ends = vec![no_change("Midnight is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!(w.github.said().len(), 2);

    w.github.comments.borrow_mut()[0]["body"] = first;
    w.github.comment("luandro", "OWNER", "What about dawn?");
    assert!(
        matches!(w.pass(), Followed::AskedOwner(why) if why.contains("2 findings are open after 2 follow-up rounds"))
    );
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!(w.given.len(), 2);
    assert_eq!(w.github.said().len(), 3);
}

#[test]
fn deleted_or_replaced_findings_with_missing_answers_get_no_merge_advice() {
    for edited in [false, true] {
        let mut w = world();
        w.paid = true;
        w.github.comment("luandro", "OWNER", "Is noon right?");
        w.ends = vec![Round::NothingToChange(vec![])];
        assert!(matches!(w.pass(), Followed::AskedOwner(_)));

        if edited {
            w.github.comments.borrow_mut()[0]["body"] = json!("Is midnight right?");
            w.ends = vec![no_change("Midnight is right.")];
            assert_eq!(w.pass(), Followed::Answered);
        } else {
            w.github.comments.borrow_mut().remove(0);
        }
        assert!(matches!(w.pass(), Followed::AskedOwner(_)));
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        let said = w.github.said();
        assert_eq!(said.len(), 2 + usize::from(edited));
        assert!(!said.iter().any(|text| text.contains("Recommendation")));
        assert_eq!(w.given.len(), 1 + usize::from(edited));
    }
}

#[test]
fn an_answer_github_never_received_blocks_the_card() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.drop_post.replace(true);
    assert!(w.pass_after(30).is_err());
    assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("answers")));
    assert_eq!(w.github.said().len(), 1);
    assert_eq!(w.undelivered.len(), 1);
}

#[test]
fn a_required_answer_can_reach_github_on_retry() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.refuse.replace(Some(429));
    assert!(matches!(w.pass(), Followed::Held(_)));
    w.github.refuse.replace(None);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[1].contains("findings answered above: 1."));
    assert!(w.undelivered.is_empty());
}

#[test]
fn a_notice_that_the_answers_are_lost_does_not_count_as_an_answer() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![Round::NothingToChange(vec![])];
    assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("answers")));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("read the open findings"));
    assert!(!said[0].contains("merge it"));
    assert_eq!(w.given.len(), 1);
}

#[test]
fn each_loss_of_answers_gets_one_owner_card() {
    let mut w = world();
    w.paid = true;
    for (n, finding) in ["Is noon right?", "Please check midnight too."]
        .into_iter()
        .enumerate()
    {
        w.github.comment("luandro", "OWNER", finding);
        w.ends = vec![Round::NothingToChange(vec![])];
        assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("answers")));
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!(w.github.said().len(), n + 1);
    }
}

#[test]
fn an_undelivered_missing_answers_card_stays_on_the_console() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    w.github.refuse.replace(Some(403));
    for _ in 0..POSTS * 2 {
        assert!(matches!(w.pass(), Followed::Held(_)));
    }
    w.github.refuse.replace(None);
    for _ in 0..2 {
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!(w.undelivered.len(), 2);
        assert!(w.github.said().is_empty());
    }
}

#[test]
fn checks_that_finish_release_a_timeout_hold() {
    let mut w = world();
    w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(
        w.pass_after(200).unwrap(),
        Followed::AskedOwner(_)
    ));
    assert_eq!(w.pass_after(201).unwrap(), Followed::WaitsForOwner);
    w.github.head.borrow_mut()[0]["status"] = json!("completed");
    assert_eq!(w.pass_after(202).unwrap(), Followed::Ready);
    assert!(w.github.said()[1].contains("Recommendation: merge it."));
    assert!(w.given.is_empty());
}

#[test]
fn checks_that_finish_release_a_timeout_from_an_older_ledger() {
    let mut w = world();
    w.unsent(
        "asked",
        "The factory stops here and leaves this to you. No check has reported.",
    );
    assert_eq!(w.pass_after(202).unwrap(), Followed::Ready);
    assert_eq!(w.github.said().len(), 1);
    assert!(w.github.said()[0].contains("Recommendation: merge it."));
}

/// An owner may copy a comment of the factory, hidden line and all: that is still heard.
#[test]
fn an_owners_copy_of_the_factorys_comment_is_heard() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    let copy = format!("{}\n\nNoon is wrong.", w.github.said()[0]);
    w.github.comment("luandro", "OWNER", &copy);
    w.github.comment(
        "luandro",
        "OWNER",
        "<!-- factory comment:x --> So is midnight.",
    );
    w.ends = vec![Round::Stopped(Walked::Rejected(Reason::new("RED")))];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.given[0].len(), 2);
}

/// The next pass ends a round with what it was given, whatever GitHub shows by then.
#[test]
fn a_round_a_pass_died_in_is_ended_with_its_own_findings() {
    let mut w = world();
    std::fs::create_dir(w.cfg.run_dir.join("issue-7-r1")).unwrap();
    let given = Given {
        commit: w.candidate.clone(),
        findings: vec![Finding {
            about: "Comment by luandro".into(),
            text: "old".into(),
        }],
        keys: vec!["k".into()],
        cut_review_keys: BTreeSet::new(),
        red: false,
    };
    let path = w.cfg.run_dir.join("issue-7-r1.given.json");
    std::fs::write(path, json!(given).to_string()).unwrap();
    w.github.comment("luandro", "OWNER", "new");
    w.ends = vec![Round::Stopped(Walked::BuildFailed("it stopped".into()))];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.given[0][0].text, "old");
    w.ends = vec![no_change("Yes.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given[1][0].text, "new");
}

#[test]
fn a_recorded_push_recovers_its_answers_before_a_card() {
    let mut w = world();
    let opened = w.opened();
    std::fs::write(opened.run_dir.join("hour.ts"), "fixed").unwrap();
    git(&opened.run_dir, &["commit", "-qam", "fix"]).unwrap();
    let fixed = git(&opened.run_dir, &["rev-parse", "HEAD"]).unwrap();
    accepted(&mut w.ledger, &fixed);
    done(
        &mut w.ledger,
        IntentKind::CandidatePush,
        &w.base,
        &fixed,
        &fixed,
    );
    w.github.pull.borrow_mut()["head"]["sha"] = json!(fixed);

    let run = "issue-7-r1";
    let run_dir = w.cfg.run_dir.join(run);
    std::fs::create_dir(&run_dir).unwrap();
    let given = Given {
        commit: w.candidate.clone(),
        findings: vec![Finding {
            about: "A red check".into(),
            text: "The test failed.".into(),
        }],
        keys: vec![],
        cut_review_keys: BTreeSet::new(),
        red: true,
    };
    std::fs::write(
        w.cfg.run_dir.join(format!("{run}.given.json")),
        json!(given).to_string(),
    )
    .unwrap();
    std::fs::write(
        run_dir.join(crate::walk::ANSWERS),
        r#"[{"id":1,"result":"fixed","why":"The test now passes."}]"#,
    )
    .unwrap();
    let mut ended = NewEvent::new(
        "follow_up.round",
        Actor::system("follow-up"),
        json!({"run": run, "started": true, "result": format!("Pushed {fixed}")}),
    );
    ended.issue = Some(ISSUE.into());
    w.ledger.append(vec![ended]).unwrap();

    assert_eq!(w.pass(), Followed::Answered);
    assert!(w.github.said()[0].contains("The test now passes."));
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[1].contains("merge it"));
    assert!(w.given.is_empty());
}

#[test]
#[ignore = "needs Docker to clean up the interrupted round"]
fn a_round_a_pass_died_in_keeps_the_provider_refusal() {
    let mut w = world();
    let mut opened = w.opened();
    let findings = [Finding {
        about: "Comment by luandro".into(),
        text: "Is noon right?".into(),
    }];
    w.cfg.image = "node:24-slim".into();
    for n in 1..=TRIES {
        opened.round = n;
        let run = format!("issue-7-r{n}");
        std::fs::create_dir(w.cfg.run_dir.join(&run)).unwrap();
        let event = NewEvent::new(
            "attempt.finished",
            Actor::model("m"),
            json!({ "run": run, "unavailable": true, "refused": true }),
        );
        w.ledger.append(vec![event]).unwrap();
        let out = outside(&w.github);
        assert!(matches!(
            round(
                &mut w.ledger,
                &w.policy,
                &w.profile,
                &w.cfg,
                &out,
                &opened,
                &findings
            ),
            Ok(Round::Stopped(Walked::Unavailable(_)))
        ));
    }
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Noon is right.")];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.given.len(), 1);
}

/// A stopped round answered nothing: its finding waits for the owner's next word and is then
/// given again, not dropped.
#[test]
fn a_finding_of_a_stopped_round_comes_back_with_the_next_comment() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    w.ends = vec![Round::Stopped(Walked::Rejected(Reason::new("RED")))];
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    w.github
        .comment("luandro", "OWNER", "Try a smaller change.");
    let both = |result| {
        (1..=2)
            .map(|id| Answer {
                id,
                result,
                why: "Done.".into(),
            })
            .collect()
    };
    w.ends = vec![Round::NothingToChange(both(Verdict::NotNeeded))];
    assert_eq!(w.pass(), Followed::Answered);
    let texts: Vec<&str> = w.given[1].iter().map(|f| f.text.as_str()).collect();
    assert_eq!(texts, ["Noon is wrong.", "Try a smaller change."]);
    assert_eq!(w.pass(), Followed::Ready);
}

/// A pass that died with a comment still to send: the next one sends it, also when it was
/// planned already, and does not take it for the owner's.
#[test]
fn a_comment_left_unsent_is_sent_and_not_answered() {
    for planned in [false, true] {
        let mut w = world();
        let what = format!("{}.1", w.candidate);
        let mut event = NewEvent::new(
            OUTCOME,
            Actor::system("follow-up"),
            json!({
                "repo": REPO, "pr": 12, "candidate": w.candidate, "end": "asked",
                "seen": [], "answered": [], "say": { "what": what, "text": "Please decide." },
            }),
        );
        event.issue = Some(ISSUE.into());
        w.ledger.append(vec![event]).unwrap();
        if planned {
            let item = w.ledger.events(EventFilter::kind(intake::CREATED)).unwrap()[0]
                .payload
                .clone();
            w.ledger
                .plan_intent(ledger::NewIntent {
                    operation_id: format!("comment:{REPO}:factory/issue-7:{what}"),
                    kind: IntentKind::Comment,
                    bindings: bindings(&w.policy, &item, &w.base, &w.candidate),
                    preconditions: ledger::Preconditions::none(),
                    retry_of: None,
                    issue: Some(ISSUE.into()),
                    task: None,
                    actor: Actor::rule("SK1"),
                })
                .unwrap();
        }
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!((w.given.len(), w.github.said().len()), (0, 1));
    }
}

/// A true finding outside the issue is written down where the owner sees it, and the card
/// counts it before the pull request is merged. It is answered then: it starts no second round.
#[test]
fn a_finding_outside_the_issue_is_noted_for_later() {
    let mut w = world();
    w.github
        .comment("luandro", "OWNER", "U+2800 looks blank too.");
    w.ends = vec![Round::NothingToChange(vec![Answer {
        id: 1,
        result: Verdict::Later,
        why: "The blank rule needs U+2800.".into(),
    }])];
    assert_eq!(w.pass(), Followed::Answered);
    let said = w.github.said();
    assert!(
        said[0].contains("**outside this issue, noted for later**. The builder says: `The blank"),
        "{said:?}"
    );
    assert_eq!((w.pass(), w.given.len()), (Followed::Ready, 1));
    let card = &w.github.said()[1];
    assert!(
        card.contains(
            "findings answered above: 1. Answers above that noted something for later: 1."
        ),
        "{card}"
    );

    // The rounds are added up.
    w.github.comment("luandro", "OWNER", "And U+3164?");
    w.ends = vec![Round::NothingToChange(vec![Answer {
        id: 1,
        result: Verdict::Later,
        why: "The same rule.".into(),
    }])];
    assert_eq!(w.pass(), Followed::Answered);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    let card = said.last().unwrap();
    assert!(card.contains("noted something for later: 2."), "{card}");
}

/// GitHub refused the question, so the pull request does not show it: the pass says so.
#[test]
fn a_question_that_was_not_delivered_is_reported_every_time() {
    let mut w = world();
    w.github.pull.borrow_mut()["head"]["sha"] = json!(w.base);
    w.github.refuse.replace(Some(403));
    for _ in 0..POSTS {
        assert!(matches!(w.pass(), Followed::Held(_)));
        assert_eq!(w.undelivered.len(), 1);
    }
    assert_eq!(
        (w.pass(), w.undelivered.len()),
        (Followed::WaitsForOwner, 1)
    );
    // Also in and after a later round whose comment got through.
    w.github.refuse.replace(None);
    w.github.pull.borrow_mut()["head"]["sha"] = json!(w.candidate);
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Yes.")];
    assert_eq!((w.pass(), w.undelivered.len()), (Followed::Answered, 1));
    assert_eq!((w.pass(), w.undelivered.len()), (Followed::Ready, 1));
}

/// A refusal passes, for example GitHub's rate limit: the card is posted then, once.
#[test]
fn a_refused_card_is_posted_by_the_next_pass() {
    for status in [403, 429] {
        let mut w = world();
        w.github.refuse.replace(Some(status));
        assert!(matches!(w.pass_after(30), Ok(Followed::Held(_))));
        assert_eq!(w.undelivered.len(), 1);
        w.github.refuse.replace(None);
        assert_eq!((w.pass(), w.undelivered.len()), (Followed::Ready, 0));
        assert_eq!((w.pass(), w.github.said().len()), (Followed::Ready, 1));
    }
}

#[test]
fn a_refused_card_retries_with_the_current_threads() {
    let mut w = world();
    w.github.refuse.replace(Some(429));
    assert!(matches!(w.pass(), Followed::Held(_)));

    w.github.threads.replace(vec![json!({
        "isResolved": false, "isOutdated": false, "path": "hour.ts", "line": 1,
        "comments": { "nodes": [{ "fullDatabaseId": "5" }] }
    })]);
    w.github.refuse.replace(None);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("#discussion_r5"));
    assert!(w.undelivered.is_empty());
}

/// The model's work is paid for, so nothing that stops a round after it starts another one:
/// neither a step of the factory's own that failed, nor the factory's death.
#[test]
fn a_round_that_breaks_after_the_model_worked_goes_to_the_owner() {
    for fails in [true, false] {
        let mut w = world();
        w.github.comment("luandro", "OWNER", "Noon is wrong.");
        (w.paid, w.fails) = (true, fails);
        w.ends = vec![Round::Stopped(Walked::Unavailable("it died".into()))];
        assert!(matches!(w.pass_after(30), Ok(Followed::AskedOwner(_))));
        assert_eq!(w.pass(), Followed::WaitsForOwner);
        assert_eq!((w.given.len(), w.github.said().len()), (1, 1));
        assert!(!w.github.said()[0].contains("/runs/x"));
    }
    // Before the model worked it is an outage, and is tried again.
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    w.fails = true;
    w.ends = vec![Round::Stopped(Walked::Unavailable("no network".into()))];
    assert!(w.pass_after(30).is_err());
    w.fails = false;
    w.ends = vec![no_change("It is right.")];
    assert_eq!(w.pass_after(31).unwrap(), Followed::Answered);
}

/// The owner closed the pull request while a round ran: nothing is said there, until it is
/// open again.
#[test]
fn nothing_is_said_on_a_pull_request_that_was_closed_meanwhile() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    w.closes = true;
    w.ends = vec![no_change("It is right.")];
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert!(w.github.said().is_empty());
    assert_eq!(w.pass(), Followed::Closed);
    w.github.pull.borrow_mut()["state"] = json!("open");
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 2);
}

impl World {
    /// Records a card that no pass has posted, as when the pass died right after it.
    fn unsent(&mut self, end: &str, text: &str) {
        let what = format!("{}.1", self.candidate);
        let mut event = NewEvent::new(
            OUTCOME,
            Actor::system("follow-up"),
            json!({
                "repo": REPO, "pr": 12, "candidate": self.candidate, "end": end,
                "seen": [], "answered": [], "say": { "what": what, "text": text },
            }),
        );
        event.issue = Some(ISSUE.into());
        self.ledger.append(vec![event]).unwrap();
    }
}

/// A card that was not posted is not posted later either, unless it is still true.
#[test]
fn an_unsent_card_is_dropped_when_things_changed() {
    let mut w = world();
    w.unsent("ready", "OLD CARD");
    w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(w.pass(), Followed::Waiting(_)));
    assert!(w.github.said().is_empty());
    *w.github.head.borrow_mut() = red_head();
    w.ends = vec![Round::Stopped(Walked::Unavailable("no disk".into()))];
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert!(w.github.said().is_empty());
    *w.github.head.borrow_mut() = vec![check("Fast gate", "success")];
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert!(said.len() == 1 && !said[0].contains("OLD CARD"));
    // The same for a conflict that is gone.
    let mut w = world();
    w.unsent("conflict", "OLD CONFLICT");
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert!(said.len() == 1 && said[0].contains("Recommendation: merge it."));
}

/// A card that was held and is still true is posted once.
#[test]
fn an_unsent_card_that_is_still_true_is_posted_once() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said().remove(0);
    let text = said
        .split_once('\n')
        .unwrap()
        .1
        .split("\n\n*Written")
        .next()
        .unwrap();
    let mut w = world();
    w.unsent("ready", text);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 1);
}

/// A conflict is told once, however often somebody starts a check again.
#[test]
fn a_conflict_is_not_told_again_after_a_check_ran_again() {
    let mut w = world();
    w.github.pull.borrow_mut()["mergeable"] = json!(false);
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    for _ in 0..3 {
        w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
        assert!(matches!(w.pass_after(200).unwrap(), Followed::Waiting(_)));
        w.github.head.borrow_mut()[0]["status"] = json!("completed");
        assert_eq!(w.pass_after(200).unwrap(), Followed::WaitsForOwner);
    }
    assert_eq!(w.github.said().len(), 1);
}

/// The base commit's check runs again: whether this one was red before is not known yet.
#[test]
fn a_red_check_waits_for_the_same_check_on_the_base() {
    let mut w = world();
    let red = check("Other check", "failure");
    w.github.head.borrow_mut().push(red.clone());
    w.github.base.borrow_mut().push(red);
    w.github.base.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(w.pass(), Followed::Waiting(_)));
    w.github.base.borrow_mut()[0]["status"] = json!("completed");
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.given.is_empty());
}

#[test]
fn an_owner_is_heard_while_a_check_never_ends() {
    let mut w = world();
    w.github.head.borrow_mut()[0]["status"] = json!("in_progress");
    assert!(matches!(
        w.pass_after(200).unwrap(),
        Followed::AskedOwner(_)
    ));
    assert_eq!(w.pass_after(200).unwrap(), Followed::WaitsForOwner);
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    w.ends = vec![no_change("It is right.")];
    assert_eq!(w.pass_after(200).unwrap(), Followed::Answered);
    assert_eq!(w.given[0][0].text, "Noon is wrong.");
    assert!(matches!(w.pass_after(200).unwrap(), Followed::Waiting(_)));
}

/// The pull request is public: no path of this host and no tool's output goes there.
#[test]
fn a_failed_round_does_not_show_this_host() {
    for (stopped, said) in [
        (
            Walked::BuildFailed as fn(String) -> Walked,
            "the build failed",
        ),
        (Walked::EffectHeld, "the push was held back"),
        (|why| Walked::Rejected(Reason::with("x", why)), "`x` (more"),
    ] {
        let mut w = world();
        let runs = w.cfg.run_dir.display().to_string();
        w.github.comment("luandro", "OWNER", "Noon is wrong.");
        let why = format!("{runs}/issue-7-r1/transcript.jsonl");
        w.ends = vec![Round::Stopped(stopped(why.clone()))];
        let Followed::AskedOwner(asked) = w.pass() else {
            panic!("the owner is asked");
        };
        assert!(asked.ends_with(&why), "the console says it all: {asked}");
        let comment = w.github.said().remove(0);
        assert!(
            comment.contains(said) && !comment.contains(&runs),
            "{comment}"
        );
    }
}

/// The builder's own code runs in `prepare` and names the files, so the detail of a rejection
/// is its to choose. The comment has the factory's own words, and the owner's console the rest.
#[test]
fn a_rejection_does_not_show_what_the_builder_chose() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    let why = Reason::with("candidate: prepare failed", "@everyone click here");
    w.ends = vec![Round::Stopped(Walked::Rejected(why))];
    let whole = "candidate: prepare failed: @everyone click here";
    assert_eq!(w.pass(), Followed::AskedOwner(whole.into()));
    let comment = w.github.said().remove(0);
    assert!(comment.contains("`candidate: prepare failed`"), "{comment}");
    assert!(
        comment.contains("more in the factory's ledger"),
        "{comment}"
    );
    assert!(!comment.contains("click here"), "{comment}");
}

#[test]
fn a_merged_pull_request_is_not_followed_any_more_and_a_closed_one_is() {
    let mut w = world();
    w.github.pull.borrow_mut()["state"] = json!("closed");
    assert_eq!(w.pass(), Followed::Closed);
    // It may be opened again.
    w.github.pull.borrow_mut()["state"] = json!("open");
    assert_eq!(w.pass(), Followed::Ready);
    let mut w = world();
    w.github.pull.borrow_mut()["merged"] = json!(true);
    assert_eq!(w.pass(), Followed::Merged);
    assert!(open_prs(&w.ledger, &w.profile).unwrap().is_empty());
}

#[test]
fn quoted_text_stays_one_short_line_of_code() {
    assert_eq!(code("a `b`\n\n# c"), "`a 'b' # c`");
    assert_eq!(code(" \n"), "`?`");
    assert!(code(&"é".repeat(5000)).ends_with(" [cut]`"));
    let secret = format!("token ghp_{}", "a1B2".repeat(9));
    assert!(!code(&secret).contains("ghp_"));
    // Fine as it was written, but not once the backticks are gone.
    let label = code("`token`: `refreshTokenValue1`");
    assert!(ledger::redact::find(&label).is_none(), "{label}");
}

impl World {
    /// Everything a build needs up to its first container: a fixed model that passed smoke.
    fn can_build(&mut self) {
        let text = include_str!("../../../policy/factory.toml");
        let start = text.find("[build.source]\n").unwrap();
        let end = start + text[start..].find("\n\n").unwrap();
        self.policy = Policy::parse(&format!("{}{}", &text[..start], &text[end..])).unwrap();
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        self.cfg.roles_dir = here.join("../../roles");
        self.cfg.opencode = here.join("Cargo.toml");
        let (ledger, policy) = (&mut self.ledger, &self.policy);
        let build = crate::smoke::chosen(policy, &self.cfg).unwrap();
        let role = crate::smoke::builder_role(&self.cfg).unwrap();
        let entry = crate::smoke::entry(&self.cfg, &build, &role, &NoModel).unwrap();
        let now = OffsetDateTime::now_utc();
        let run = runtime::evaluation::reserve(ledger, policy, "smoke", &entry, now).unwrap();
        runtime::evaluation::record_smoke(ledger, policy, &entry, &run, true, "").unwrap();
    }

    fn opened(&self) -> Opened {
        Opened {
            item: self
                .ledger
                .events(EventFilter::kind(intake::CREATED))
                .unwrap()[0]
                .payload
                .clone(),
            pr: 12,
            branch: "factory/issue-7".into(),
            commit: self.candidate.clone(),
            base: self.base.clone(),
            run_dir: self.cfg.run_dir.join("issue-7"),
            round: 1,
        }
    }
}

fn outside(github: &GitHub) -> Outside<'_> {
    Outside {
        issues: github,
        rest: github,
        model: Arc::new(NoModel),
        model_credential: String::new(),
        push_token: None,
    }
}

/// Anybody can edit the issue they wrote after the owner labelled it, so with nobody watching
/// only an owner's issue is taken in. The owner's own `factory run` still takes any.
#[test]
fn only_an_owners_issue_is_built_unattended() {
    for (author, asked, taken) in [
        ("stranger", None, false),
        ("luandro", None, true),
        ("stranger", Some("luandro".to_owned()), true),
    ] {
        let mut w = world();
        w.can_build();
        w.github.issue.replace((8, author, "luandro"));
        // Where one is taken in, it ends at the clone: there is no repository here.
        let walked = crate::walk::walk_for(
            &mut w.ledger,
            &w.policy,
            &w.profile,
            &w.cfg,
            &outside(&w.github),
            None,
            asked,
        );
        assert_eq!(walked.is_err(), taken, "{author}: {walked:?}");
        let created = w.ledger.events(EventFilter::kind(intake::CREATED)).unwrap();
        assert_eq!(created.len(), 1 + usize::from(taken), "{author}");
    }
}

/// The push would be refused, so the build before it is not paid for.
#[test]
fn no_round_starts_once_the_label_is_no_longer_the_owners() {
    for (labeller, starts) in [("luandro", true), ("stranger", false)] {
        let mut w = world();
        w.can_build();
        w.github.issue.replace((7, "luandro", labeller));
        let opened = w.opened();
        let findings = [Finding {
            about: "Comment by luandro".into(),
            text: "Noon is wrong.".into(),
        }];
        let ended = round(
            &mut w.ledger,
            &w.policy,
            &w.profile,
            &w.cfg,
            &outside(&w.github),
            &opened,
            &findings,
        );
        assert_eq!(w.cfg.run_dir.join("issue-7-r1").exists(), starts);
        match starts {
            true => assert!(ended.is_err(), "there is no repository to clone: {ended:?}"),
            false => assert!(
                matches!(&ended, Ok(Round::Stopped(Walked::EffectHeld(why))) if why.contains("label")),
                "{ended:?}"
            ),
        }
    }
}

/// Closing the pull request leaves its issue open and labelled, so the push asks for itself.
#[test]
fn nothing_is_pushed_to_a_pull_request_that_was_closed_meanwhile() {
    for (state, merged, lands) in [
        ("open", false, true),
        ("closed", false, false),
        ("closed", true, false),
    ] {
        let mut w = world();
        let opened = w.opened();
        let fork = w.cfg.run_dir.join("fork.git");
        let url = fork.display().to_string();
        git(&w.cfg.run_dir, &["init", "-q", "--bare", &url]).unwrap();
        let git_dir = opened.run_dir.join("git");
        let from = format!("--git-dir={}", git_dir.display());
        let branch = format!("{}:refs/heads/factory/issue-7", w.candidate);
        git(&w.cfg.run_dir, &[&from, "push", "-q", &url, &branch]).unwrap();
        w.cfg.fork_url = url;
        std::fs::write(opened.run_dir.join("hour.ts"), "round 1").unwrap();
        git(&opened.run_dir, &["commit", "-qam", "round"]).unwrap();
        let next = git(&opened.run_dir, &["rev-parse", "HEAD"]).unwrap();
        w.github.pull.borrow_mut()["state"] = json!(state);
        w.github.pull.borrow_mut()["merged"] = json!(merged);
        let candidate = crate::walk::Candidate {
            commit: next.clone(),
            base: w.base.clone(),
            git_dir,
            changed: vec!["hour.ts".into()],
            gate: verifier::gate::Gate::Green,
            proof: verifier::proof::Proof::Proven,
        };
        let held = crate::follow_up::push(
            &mut w.ledger,
            &w.policy,
            &w.profile,
            &w.cfg,
            &outside(&w.github),
            &opened,
            &candidate,
            "SK1",
            7,
        )
        .unwrap();
        assert_eq!(held.is_none(), lands, "{held:?}");
        let tip = git(&fork, &["rev-parse", "refs/heads/factory/issue-7"]).unwrap();
        assert_eq!(tip == next, lands);
    }
}

/// The base branch cannot be read here. That stops the issues, not what the follow-up says.
#[test]
fn a_failed_base_lookup_keeps_the_follow_up_results() {
    let mut w = world();
    w.policy = renewed_policy();
    w.cfg.builder = policy::Builder::Strong;
    base_failed(&mut w, "abc");
    let out = outside(&w.github);
    let turn = crate::turn(&mut w.ledger, &w.policy, &w.profile, &w.cfg, &out).unwrap();
    assert_eq!(turn.followed.len(), 1);
    assert!(turn.followed[0].followed.is_ok());
    let why = turn.walked.unwrap_err().to_string();
    assert!(why.contains("base branch"), "{why}");
}

#[test]
fn a_failed_round_base_withdraws_a_merge_recommendation_once() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[0].contains("merge it"));
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.starts = false;

    for minutes in [30, 361] {
        w.ends = vec![Round::Stopped(Walked::BaseFailed(
            crate::walk::Base {
                branch: w.profile.base_branch.clone(),
                commit: w.base.clone(),
                image: "image-a".into(),
            },
            Reason::new("test failed"),
        ))];
        assert!(
            matches!(w.pass_after(minutes).unwrap(), Followed::Held(why) if why.contains("test failed"))
        );
        let said = w.github.said();
        assert_eq!(said.len(), 2);
        assert_eq!(
            said[1].lines().nth(1),
            Some("The factory withdraws its merge recommendation because the base check failed.")
        );
    }
}

#[test]
fn a_refused_withdrawal_does_not_repeat_the_merge_recommendation() {
    let mut w = world();
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert!(said[0].contains("Recommendation: merge it."));

    let green = w.github.head.replace(red_head());
    w.starts = false;
    w.ends = vec![Round::Stopped(Walked::BaseFailed(
        crate::walk::Base {
            branch: w.profile.base_branch.clone(),
            commit: w.base.clone(),
            image: "image-a".into(),
        },
        Reason::new("test failed"),
    ))];
    w.github.refuse.replace(Some(403));
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert_eq!(w.undelivered.len(), 1);

    w.github.head.replace(green);
    w.github.refuse.replace(None);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said(), said);
    assert!(w.undelivered.is_empty());
}

#[test]
#[ignore = "needs Docker to look up the local image IDs"]
fn a_failed_round_base_waits_for_six_hours_or_a_new_tip_or_image() {
    for change in ["time", "tip", "image"] {
        let mut w = world();
        let target = w.opened().run_dir;
        w.cfg.target_url = target.display().to_string();
        w.cfg.image = "node:24-slim".into();
        let mut failed = current_base(&w.cfg, &w.profile).unwrap();
        assert_eq!(failed.commit, w.candidate);
        failed.commit = w.base.clone();

        w.github.comment("luandro", "OWNER", "Is noon right?");
        w.starts = false;
        w.ends = vec![Round::Stopped(Walked::BaseFailed(
            failed,
            Reason::new("test failed"),
        ))];
        assert!(matches!(w.pass(), Followed::Held(why) if why.contains("test failed")));
        assert_eq!(
            w.pass(),
            Followed::Waiting("waiting to retry the base suite".into())
        );
        assert_eq!(w.given.len(), 1);
        assert!(w.github.said().is_empty());

        let mut minutes = 30;
        match change {
            "time" => minutes = 361,
            "tip" => {
                git(&target, &["commit", "--allow-empty", "-qm", "advance base"]).unwrap();
            }
            _ => w.cfg.image = "debian:stable-slim".into(),
        }
        w.starts = true;
        w.ends = vec![no_change("Noon is right.")];
        assert_eq!(w.pass_after(minutes).unwrap(), Followed::Answered);
        assert_eq!(w.given.len(), 2);
        assert!(w.github.said()[0].contains("round 1 of at most 2"));
    }
}

/// Says that a walk found the base broken, as the walk would.
fn base_failed(w: &mut World, commit: &str) {
    let base = json!({ "branch": w.profile.base_branch, "commit": commit, "image": "image-a" });
    let mut event = NewEvent::new(
        "walk.stopped",
        Actor::system("walk"),
        json!({ "run": "issue-7", "base_failed": base }),
    );
    event.issue = Some(ISSUE.into());
    w.ledger.append(vec![event]).unwrap();
}

/// After the last day no issue starts, however the base stands, so the runner says that and
/// does not look at the base. The wait for the base is still there once the date is renewed.
#[test]
fn an_expired_builder_is_named_before_the_wait_for_the_base() {
    let mut w = world();
    w.cfg.builder = policy::Builder::Strong;
    base_failed(&mut w, "abc");
    let mut walked = |policy: &Policy| {
        let out = outside(&w.github);
        let turn = crate::turn(&mut w.ledger, policy, &w.profile, &w.cfg, &out);
        turn.unwrap().walked.unwrap_err()
    };
    let expired = walked(&expired_policy());
    assert!(
        matches!(expired, WalkError::RetentionExpired(_)),
        "{expired}"
    );
    let waits = walked(&renewed_policy()).to_string();
    assert!(waits.contains("base branch"), "{waits}");
    let taken = w.ledger.events(EventFilter::kind(intake::RETRIED));
    assert!(taken.unwrap().is_empty());
}

/// Even when the agreement ends and the new base has failed, an open pull request still
/// gets a card that tells the owner to update the branch.
#[test]
fn an_expired_builder_still_posts_a_card_about_the_moved_base() {
    let mut w = world();
    w.cfg.builder = policy::Builder::Strong;
    w.policy = expired_policy();
    base_failed(&mut w, MOVED);
    w.github.tip.replace((MOVED.into(), "2026-12-24T13:00:00Z"));
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("Update the branch first"), "{}", said[0]);
}

/// The card waits until the answers reached GitHub. An answer that GitHub refused before the
/// last day is still posted after it, and then the card.
#[test]
fn an_answer_and_its_card_are_still_posted_after_the_last_day() {
    let mut w = world();
    w.cfg.builder = policy::Builder::Strong;
    w.policy = renewed_policy();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.ends = vec![no_change("Noon is right.")];
    w.github.refuse.replace(Some(403));
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert!(w.github.said().is_empty());

    w.policy = expired_policy();
    w.github.refuse.replace(None);
    assert_eq!(w.pass(), Followed::Ready);
    let said = w.github.said();
    assert_eq!((said.len(), w.given.len()), (2, 1));
    assert!(said[0].contains("Noon is right."), "{}", said[0]);
    assert!(
        said[1].contains("findings answered above: 1."),
        "{}",
        said[1]
    );
}

/// Only paid work stops after the last day: a green pull request still gets its card, and a
/// red check waits without a round.
#[test]
fn an_expired_builder_stops_the_rounds_and_nothing_else() {
    let strong = || {
        let mut w = world();
        w.policy = expired_policy();
        w.cfg.builder = policy::Builder::Strong;
        w
    };
    let mut w = strong();
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 1);

    let mut w = strong();
    w.github.head.replace(red_head());
    let held = w.pass();
    assert!(
        matches!(&held, Followed::Held(why) if why.contains("2000-01-01")),
        "{held:?}"
    );
    assert!(w.given.is_empty() && w.github.said().is_empty());
}

#[test]
fn a_missing_retention_date_allows_a_card_but_holds_a_paid_round() {
    let mut w = world();
    let text = include_str!("../../../policy/factory.toml");
    let (start, rest) = text.split_once("zero_retention_through = ").unwrap();
    let (_, end) = rest.split_once('\n').unwrap();
    w.policy = Policy::parse(&format!("{start}{end}")).unwrap();
    w.cfg.builder = policy::Builder::Strong;
    assert_eq!(w.pass(), Followed::Ready);

    w.github.head.replace(red_head());
    w.ends = vec![no_change("It needs a fix.")];
    let held = w.pass();
    assert!(
        matches!(held, Followed::Held(why) if why.contains("strong_build.zero_retention_through"))
    );
    assert!(w.given.is_empty());
}

/// With a stand-in, the end of the agreement holds no round back.
#[test]
fn a_round_goes_on_with_the_stand_in_after_expiry() {
    let mut w = world();
    w.policy = expired_policy();
    w.policy.strong_build.as_mut().unwrap().fallback = Some(policy::Fallback {
        model: "glm-5.4".into(),
    });
    w.cfg.builder = policy::Builder::Strong;
    assert_eq!(
        crate::smoke::chosen(&w.policy, &w.cfg).unwrap().model,
        "glm-5.4"
    );
    w.github.head.replace(red_head());
    w.ends = vec![no_change("It needs a fix.")];
    w.pass();
    assert_eq!(w.given.len(), 1);
}

#[test]
fn expiry_withdraws_a_merge_recommendation_once() {
    let mut w = world();
    w.cfg.builder = policy::Builder::Strong;
    w.policy = renewed_policy();
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[0].contains("merge it"));

    w.policy = expired_policy();
    w.github.head.replace(red_head());
    w.github.refuse.replace(Some(429));
    assert!(matches!(w.pass(), Followed::Held(_)));
    assert_eq!(w.github.said().len(), 1);

    w.github.refuse.replace(None);
    for _ in 0..2 {
        assert!(matches!(w.pass(), Followed::Held(why) if why.contains("2000-01-01")));
    }
    let said = w.github.said();
    assert_eq!(said.len(), 2);
    assert_eq!(
        said[1].lines().nth(1),
        Some(
            "The factory withdraws its merge recommendation because it cannot start another round."
        )
    );
    let outcomes = w.ledger.events(EventFilter::kind(OUTCOME)).unwrap();
    assert!(outcomes.iter().any(|event| {
        event.payload["end"] == "retention_hold"
            && event.payload["reason"]
                .as_str()
                .is_some_and(|why| why.contains("strong_build.zero_retention_through"))
    }));
    assert!(w.given.is_empty());
}

/// The runner's turn still records a merge, and says that no issue starts and why.
#[test]
fn an_expired_builder_still_records_a_merge() {
    let mut w = world();
    w.policy = expired_policy();
    w.cfg.builder = policy::Builder::Strong;
    {
        let mut pull = w.github.pull.borrow_mut();
        pull["merged"] = json!(true);
        pull["merged_by"] = json!({ "login": "luandro", "type": "User" });
        pull["merge_commit_sha"] = json!("m1");
        pull["merged_at"] = json!("2026-12-31T20:00:00Z");
    }
    // The walk that opened the pull request has ended.
    let mut event = NewEvent::new("walk.stopped", Actor::system("walk"), json!({}));
    event.issue = Some(ISSUE.into());
    w.ledger.append(vec![event]).unwrap();
    let out = outside(&w.github);
    let turn = crate::work::turn(&mut w.ledger, &w.policy, &w.profile, &w.cfg, &out).unwrap();
    assert!(matches!(turn.followed[0].followed, Ok(Followed::Merged)));
    assert!(matches!(turn.walked, Err(WalkError::RetentionExpired(_))));
    let merges = w.ledger.events(EventFilter::kind("merge.recorded"));
    assert_eq!(merges.unwrap().len(), 1);
}

/// The model had worked before midnight: another round would pay for it again.
#[test]
fn a_paid_round_cut_off_at_midnight_goes_to_the_owner() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    (w.paid, w.expires) = (true, true);
    w.ends = vec![Round::Stopped(Walked::Refused("expired".into()))];
    assert!(matches!(w.pass_after(30), Ok(Followed::AskedOwner(_))));
    // The date was renewed, and still no second round starts by itself.
    w.expires = false;
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert_eq!((w.given.len(), w.github.said().len()), (1, 1));
}

#[test]
fn a_paid_round_reports_retention_expiry_as_the_reason_it_stopped() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Noon is wrong.");
    (w.paid, w.expires) = (true, true);
    w.ends = vec![Round::Stopped(Walked::Refused("expired".into()))];
    assert!(matches!(w.pass(), Followed::AskedOwner(why) if why.contains("2000-01-01")));
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(
        said[0].contains("zero-retention agreement expired"),
        "{said:?}"
    );
    assert!(!said[0].contains("the build failed"));
}

/// The model had not worked: the round uses no limit up, and once the date is renewed the
/// next one starts without the pause of an outage.
#[test]
fn an_unpaid_round_cut_off_at_midnight_is_held_and_uses_no_limit_up() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    w.expires = true;
    for _ in 0..=TRIES {
        w.ends = vec![Round::Stopped(Walked::Refused("expired".into()))];
        let held = w.pass_after(21);
        assert!(
            matches!(&held, Ok(Followed::Held(why)) if why.contains("2000-01-01")),
            "{held:?}"
        );
    }
    w.expires = false;
    w.ends = vec![no_change("Noon is right.")];
    assert_eq!(w.pass_after(21).unwrap(), Followed::Answered);
    assert_eq!(w.given.len(), TRIES + 2);
}

/// A round with no room waits for the disk and starts nothing: no run directory, no
/// counted round.
#[test]
fn a_round_without_room_is_not_counted() {
    const GB: u64 = 1 << 30;
    let mut w = world();
    w.can_build();
    w.cfg.offer = Some(ledger::Amount {
        cpu_milli: 2000,
        memory: 4 * GB,
        disk: 9 * GB,
    });
    let opened = w.opened();
    let findings = [Finding {
        about: "Comment by luandro".into(),
        text: "Noon is wrong.".into(),
    }];
    let out = outside(&w.github);
    let ended = round(
        &mut w.ledger,
        &w.policy,
        &w.profile,
        &w.cfg,
        &out,
        &opened,
        &findings,
    );
    assert!(
        matches!(&ended, Ok(Round::Stopped(Walked::Waiting(why))) if why.starts_with("no_room")),
        "{ended:?}"
    );
    assert!(!w.cfg.run_dir.join("issue-7-r1").exists());
    let events = w
        .ledger
        .events(EventFilter::kind("follow_up.round"))
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["started"], false);
    assert!(w.ledger.open_reservations().unwrap().is_empty());
}

/// A real round whose day ends right before it starts leaves no run and uses no round up.
#[test]
fn a_round_that_expires_before_it_starts_does_not_count() {
    let mut w = world();
    w.policy = expired_policy();
    w.cfg.builder = policy::Builder::Strong;
    let opened = w.opened();
    let findings = [Finding {
        about: "Comment by luandro".into(),
        text: "Noon is wrong.".into(),
    }];
    let out = outside(&w.github);
    let (policy, profile, cfg) = (&w.policy, &w.profile, &w.cfg);
    let ended = round(
        &mut w.ledger,
        policy,
        profile,
        cfg,
        &out,
        &opened,
        &findings,
    );
    assert!(matches!(ended, Err(WalkError::RetentionExpired(_))));
    assert!(!w.cfg.run_dir.join("issue-7-r1").exists());
    let events = w.ledger.events(EventFilter::kind("follow_up.round"));
    let end = &events.unwrap()[0].payload;
    assert_eq!(
        (&end["started"], &end["refused"], &end["retention_expired"]),
        (&json!(false), &json!(false), &json!(true))
    );
}

/// A smoke run whose first model call comes after the last day never reaches the provider.
#[test]
#[ignore = "needs Docker, FACTORY_TEST_OPENCODE and FACTORY_TEST_FORWARDER"]
fn a_smoke_run_that_expires_partway_reaches_no_provider() {
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
    let mut w = world();
    w.can_build();
    w.cfg.image = "node:24-slim".into();
    w.cfg.opencode = env("FACTORY_TEST_OPENCODE").into();
    w.cfg.forwarder = env("FACTORY_TEST_FORWARDER").into();
    w.cfg.disk = 512 << 20;
    // The check before the run passed; the day ends while the sandbox starts.
    let mut build = crate::smoke::chosen(&w.policy, &w.cfg).unwrap();
    build.zero_retention_through = expired_policy()
        .strong_build
        .unwrap()
        .zero_retention_through;
    let role = crate::smoke::builder_role(&w.cfg).unwrap();
    let entry = crate::smoke::entry(&w.cfg, &build, &role, &NoModel).unwrap();
    let out = Outside {
        model_credential: "sk-or-test".into(),
        ..outside(&w.github)
    };

    let smoked = crate::smoke::smoke_entry(
        &mut w.ledger,
        &w.policy,
        REPO,
        &w.cfg,
        &out,
        &build,
        &entry,
        false,
    );
    assert!(
        matches!(smoked, Err(WalkError::RetentionExpired(_))),
        "{:?}",
        smoked.map(|(end, _)| end)
    );
    assert!(!runtime::evaluation::smoke_passed(&w.ledger, &entry).unwrap());
    let reserved = w
        .ledger
        .events(EventFilter::kind("evaluation.reserved"))
        .unwrap();
    let finished = w
        .ledger
        .events(EventFilter::kind(runtime::evaluation::SMOKE_FINISHED))
        .unwrap();
    let last = &finished.last().unwrap().payload;
    assert_eq!(
        last["reservation"],
        reserved.last().unwrap().payload["reservation"]
    );
    assert_eq!(last["passed"], false);
}

/// The agreement can end between intake and the base suite. The build stops before even
/// making its checkout, so it cannot spend ten minutes in the verifier.
#[test]
fn an_expired_builder_skips_the_base_suite() {
    let mut w = world();
    w.can_build();
    let mut build = crate::smoke::chosen(&w.policy, &w.cfg).unwrap();
    build.zero_retention_through = expired_policy()
        .strong_build
        .unwrap()
        .zero_retention_through;
    let role = crate::smoke::builder_role(&w.cfg).unwrap();
    let entry = crate::smoke::entry(&w.cfg, &build, &role, &NoModel).unwrap();
    let out = outside(&w.github);
    let item = w.ledger.events(EventFilter::kind(intake::CREATED)).unwrap()[0]
        .payload
        .clone();
    let run_dir = w.cfg.run_dir.join("issue-7-2");
    let job = crate::walk::Job {
        policy: &w.policy,
        profile: &w.profile,
        cfg: &w.cfg,
        out: &out,
        build: &build,
        role: &role,
        entry: &entry,
        item: &item,
        issue_key: ISSUE,
        run: "issue-7-2",
        run_dir: &run_dir,
        prompt: "Fix it.".into(),
        earlier: None,
    };
    let Err(error) = crate::walk::build_and_verify(&mut w.ledger, &job) else {
        panic!("an expired build ended as if it had not");
    };
    assert!(matches!(error, WalkError::RetentionExpired(_)), "{error}");
    assert!(!run_dir.exists());
    assert!(crate::walk::failed_before_the_build(&w.ledger, "issue-7-2", &error).unwrap());
}

/// The target as GitHub serves it: main, and the head of the pull request.
struct Upstream {
    dir: std::path::PathBuf,
}

impl Upstream {
    fn git(&self, args: &[&str]) -> String {
        git(&self.dir, args).unwrap()
    }

    /// A commit on `from` that writes `text` to `name`.
    fn commit(&self, from: &str, name: &str, text: &str) -> String {
        self.git(&["checkout", "-q", "--detach", from]);
        std::fs::write(self.dir.join(name), text).unwrap();
        self.git(&["add", name]);
        self.git(&["commit", "-qm", text]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// What "Update branch" makes: `head` with `main` merged into it.
    fn merge(&self, head: &str, main: &str) -> String {
        self.git(&["checkout", "-q", "--detach", head]);
        self.git(&["merge", "-q", "--no-ff", "-m", "update", main]);
        self.git(&["rev-parse", "HEAD"])
    }
}

impl World {
    fn upstream(&mut self) -> Upstream {
        let dir = self._dir.path().join("upstream");
        std::fs::create_dir_all(&dir).unwrap();
        let up = Upstream { dir };
        up.git(&["init", "-q", "-b", "main"]);
        let own = self.cfg.run_dir.join("issue-7/git").display().to_string();
        up.git(&["fetch", "-q", &own, "HEAD"]);
        up.git(&["update-ref", "refs/heads/main", &self.base]);
        self.cfg.target_url = up.dir.display().to_string();
        up
    }

    /// Main is at `main` and the pull request shows `head`.
    fn shows(&mut self, up: &Upstream, main: &str, head: &str) {
        up.git(&["update-ref", "refs/heads/main", main]);
        up.git(&["update-ref", "refs/pull/12/head", head]);
        self.github
            .tip
            .replace((main.into(), "2026-12-24T13:00:00Z"));
        self.github.pull.borrow_mut()["head"]["sha"] = json!(head);
    }

    /// Main moves, and somebody presses "Update branch".
    fn updated(&mut self, up: &Upstream) -> (String, String) {
        let main = up.commit(&self.base, "other.ts", "main moved");
        let head = up.merge(&self.candidate, &main);
        self.shows(up, &main, &head);
        (main, head)
    }
}

#[test]
fn an_updated_branch_with_nothing_else_changed_can_be_ready() {
    let mut w = world();
    let up = w.upstream();
    assert_eq!(w.pass(), Followed::Ready);
    let main = up.commit(&w.base, "other.ts", "main moved");
    w.shows(&up, &main, &w.candidate.clone());
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    let head = up.merge(&w.candidate, &main);
    w.shows(&up, &main, &head);
    // It was only just updated: its checks and the reviews may still come.
    assert!(matches!(w.pass_after(5).unwrap(), Followed::Waiting(_)));
    w.github.runs.replace(vec![]);
    w.github.checked.borrow_mut().clear();
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.checked.borrow().contains(&head));
    assert!(!w.github.checked.borrow().contains(&w.candidate));
    let said = w.github.said();
    assert_eq!(said.len(), 3, "{said:?}");
    for part in [
        "Recommendation: merge it.",
        &format!("was updated with `main`, and is now at `{head}`"),
        "The merge changed nothing else",
        "did not run its own verification on the merged result",
        &format!("whole test suite on `{}`, before the update", w.candidate),
    ] {
        assert!(said[2].contains(part), "{part}: {}", said[2]);
    }
}

#[test]
fn several_updates_in_a_row_are_accepted() {
    let mut w = world();
    let up = w.upstream();
    let (main, first) = w.updated(&up);
    let again = up.commit(&main, "third.ts", "and again");
    let head = up.merge(&first, &again);
    w.shows(&up, &again, &head);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[0].contains(&head));
}

#[test]
fn an_updated_branch_that_misses_the_newest_main_is_not_ready() {
    let mut w = world();
    let up = w.upstream();
    let (main, head) = w.updated(&up);
    let newer = up.commit(&main, "third.ts", "and again");
    w.shows(&up, &newer, &head);
    w.github.runs.replace(vec![]);
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    let said = w.github.said();
    assert!(said[0].contains("Update the branch first"), "{}", said[0]);
    assert!(said[0].contains("was updated with"), "{}", said[0]);
}

/// Anything but the two commits merged as Git merges them is somebody else's push.
#[test]
fn a_head_that_is_more_than_an_update_is_refused() {
    type Make = fn(&Upstream, &str, &str, &str) -> String;
    let cases: [(&str, Make); 6] = [
        ("a commit on top", |up, candidate, _, _| {
            up.commit(candidate, "extra.ts", "extra")
        }),
        ("a change inside the merge", |up, candidate, _, main| {
            up.merge(candidate, main);
            std::fs::write(up.dir.join("extra.ts"), "extra").unwrap();
            up.git(&["add", "extra.ts"]);
            up.git(&["commit", "-q", "--amend", "--no-edit"]);
            up.git(&["rev-parse", "HEAD"])
        }),
        ("a branch that is not main", |up, candidate, base, _| {
            let side = up.commit(base, "side.ts", "side");
            up.merge(candidate, &side)
        }),
        (
            "the parents the other way round",
            |up, candidate, _, main| up.merge(main, candidate),
        ),
        ("three parents", |up, candidate, base, main| {
            let side = up.commit(base, "side.ts", "side");
            let tree = up.merge(candidate, main);
            let tree = up.git(&["rev-parse", &format!("{tree}^{{tree}}")]);
            up.git(&[
                "commit-tree",
                &tree,
                "-p",
                candidate,
                "-p",
                main,
                "-p",
                &side,
                "-m",
                "three",
            ])
        }),
        ("a conflict solved by hand", |up, candidate, base, _| {
            let main = up.commit(base, "hour.ts", "main says otherwise");
            up.git(&["update-ref", "refs/heads/main", &main]);
            let tree = up.git(&["rev-parse", &format!("{candidate}^{{tree}}")]);
            up.git(&[
                "commit-tree",
                &tree,
                "-p",
                candidate,
                "-p",
                &main,
                "-m",
                "solved",
            ])
        }),
    ];
    for (name, make) in cases {
        let mut w = world();
        let up = w.upstream();
        let main = up.commit(&w.base, "other.ts", "main moved");
        up.git(&["update-ref", "refs/heads/main", &main]);
        let head = make(&up, &w.candidate, &w.base, &main);
        // The case with a conflict moves main itself.
        let main = up.git(&["rev-parse", "refs/heads/main"]);
        w.shows(&up, &main, &head);
        assert!(matches!(w.pass(), Followed::AskedOwner(_)), "{name}");
        assert_eq!(w.pass(), Followed::WaitsForOwner, "{name}");
        let said = w.github.said();
        assert_eq!(said.len(), 1, "{name}");
        assert!(
            said[0].contains("which the factory did not push."),
            "{name}"
        );
    }
}

/// An update that could not be read is not taken on trust. Once it can be, the question
/// asked about it no longer stands.
#[test]
fn an_update_that_cannot_be_fetched_is_asked_about_and_read_later() {
    let mut w = world();
    let up = w.upstream();
    w.updated(&up);
    let nowhere = w._dir.path().join("nowhere").display().to_string();
    let url = std::mem::replace(&mut w.cfg.target_url, nowhere);
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    let said = w.github.said();
    assert!(said[0].contains("which the factory did not push."));
    assert!(said[0].contains("could not fetch"), "{}", said[0]);
    w.cfg.target_url = url;
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.github.said()[1].contains("Recommendation: merge it."));
}

/// No round starts from a merge the factory did not verify. A finding on the candidate,
/// which GitHub moves to the new head, is not lost over it.
#[test]
fn findings_on_an_updated_branch_go_to_the_owner() {
    let mut w = world();
    let up = w.upstream();
    let (_, head) = w.updated(&up);
    w.github.lines.borrow_mut().push(json!({
        "id": 5, "updated_at": "2026-12-24T12:00:00Z", "body": "Noon is wrong.",
        "path": "hour.ts", "line": 1, "commit_id": head, "in_reply_to_id": null,
        "user": { "login": "new-reviewer", "id": 2, "type": "Bot" },
        "author_association": "NONE",
    }));
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert_eq!(w.pass(), Followed::WaitsForOwner);
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert_eq!(said.len(), 1, "{said:?}");
    for part in [
        "starts no round on an updated branch",
        "did not run its own verification",
        "https://github.com/luandro/guia-la/pull/12#discussion_r5",
    ] {
        assert!(said[0].contains(part), "{part}: {}", said[0]);
    }
    assert!(!said[0].contains("Noon is wrong."));
    // A new one is said again, and once it is all gone the card can follow.
    w.github.comment("luandro", "OWNER", "Is noon right?");
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert!(w.github.said()[1].contains("#issuecomment-"));
    w.github.lines.borrow_mut().clear();
    w.github.comments.borrow_mut().remove(1);
    assert_eq!(w.pass(), Followed::Ready);
}

#[test]
fn a_red_check_on_an_updated_branch_goes_to_the_owner() {
    let mut w = world();
    let up = w.upstream();
    w.updated(&up);
    *w.github.head.borrow_mut() = red_head();
    assert!(matches!(w.pass(), Followed::AskedOwner(_)));
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert!(said[0].contains("`Workspace checks`"), "{}", said[0]);
}

/// What a review bot writes in the conversation starts no round, but the card names it.
#[test]
fn the_card_lists_the_conversation_comments_of_review_bots() {
    let mut w = world();
    w.github.comments.borrow_mut().push(json!({
        "id": 77, "updated_at": "2026-12-24T12:00:00Z", "body": "Bug: noon is wrong.",
        "user": { "login": "qodo-code-review[bot]", "id": 3, "type": "Bot" },
        "author_association": "NONE",
    }));
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.pass(), Followed::Ready);
    assert!(w.given.is_empty());
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    for part in [
        "`qodo-code-review[bot]`",
        "https://github.com/luandro/guia-la/pull/12#issuecomment-77",
        "read the review bots' comments below",
    ] {
        assert!(said[0].contains(part), "{part}: {}", said[0]);
    }
    assert!(!said[0].contains("noon is wrong"));

    // Where the policy hears no bots, none is approved.
    let mut unheard = world();
    unheard.policy.repos.get_mut(REPO).unwrap().review_bots = policy::ReviewBots::None;
    unheard
        .github
        .comments
        .borrow_mut()
        .push(w.github.comments.borrow()[0].clone());
    assert_eq!(unheard.pass(), Followed::Ready);
    assert!(!unheard.github.said()[0].contains("qodo"));
}

/// An open pull request of the target that says it closes `number`.
fn closing(number: u64, login: &str, association: &str, head: (&str, &str)) -> Value {
    json!({
        "number": 260, "body": format!("Closes #{number}"),
        "user": { "login": login }, "author_association": association,
        "head": { "ref": head.1, "repo": { "owner": { "login": head.0 } } },
    })
}

impl World {
    /// A walk the factory starts by itself; one that takes an issue in ends at the clone.
    fn walk_unasked(&mut self, retry: Option<u64>) -> Result<Walked, WalkError> {
        let out = outside(&self.github);
        let (ledger, policy) = (&mut self.ledger, &self.policy);
        crate::walk::walk_for(ledger, policy, &self.profile, &self.cfg, &out, retry, None)
    }

    fn created(&self) -> Vec<u64> {
        let all = self.ledger.events(EventFilter::kind(intake::CREATED));
        let numbers = all.unwrap().into_iter().skip(1);
        numbers
            .map(|e| e.payload["external_ref"].as_u64().unwrap())
            .collect()
    }
}

/// Somebody is already fixing it: nothing is taken in, reserved or counted. Only an owner or
/// a member's word counts, so a stranger's pull request cannot hold the factory back, and the
/// factory's own pull requests are handled elsewhere.
#[test]
fn an_issue_an_open_pull_request_closes_is_passed_over() {
    for (login, association, head, passed_over) in [
        ("luandro", "NONE", ("luandro", "fix"), true),
        ("friend", "MEMBER", ("friend", "fix"), true),
        (
            "friend",
            "COLLABORATOR",
            ("friend", "factory/issue-8"),
            true,
        ),
        ("stranger", "CONTRIBUTOR", ("stranger", "fix"), false),
        ("stranger", "NONE", ("stranger", "fix"), false),
        (
            "bot",
            "COLLABORATOR",
            ("factory-fork", "factory/issue-8"),
            false,
        ),
    ] {
        let mut w = world();
        w.can_build();
        w.github.issue.replace((8, "luandro", "luandro"));
        w.github
            .listed
            .replace(json!([closing(8, login, association, head)]));
        let walked = w.walk_unasked(None);
        if passed_over {
            assert!(
                matches!(walked, Ok(Walked::NothingNew)),
                "{login}: {walked:?}"
            );
            assert_eq!(w.created(), [0_u64; 0], "{login}");
            let reserved = w.ledger.events(EventFilter::kind("slot.reserved"));
            assert!(reserved.unwrap().is_empty(), "{login}");
        } else {
            assert!(walked.is_err(), "{login}: {walked:?}");
            assert_eq!(w.created(), [8], "{login}");
        }
    }
}

#[test]
fn the_next_issue_is_taken_instead_of_a_claimed_one() {
    let mut w = world();
    w.can_build();
    w.github.issue.replace((8, "luandro", "luandro"));
    w.github.later.replace(Some(9));
    let pr = closing(8, "luandro", "OWNER", ("luandro", "fix"));
    w.github.listed.replace(json!([pr]));
    assert!(
        w.walk_unasked(None).is_err(),
        "there is no repository to clone"
    );
    assert_eq!(w.created(), [9]);
}

#[test]
fn a_retry_of_a_claimed_issue_is_refused() {
    let mut w = world();
    w.can_build();
    w.github.issue.replace((8, "luandro", "luandro"));
    let pr = closing(8, "luandro", "OWNER", ("luandro", "fix"));
    w.github.listed.replace(json!([pr]));
    let walked = w.walk_unasked(Some(8)).unwrap();
    assert!(
        matches!(&walked, Walked::NotRetried(why) if why.contains("#260")),
        "{walked:?}"
    );
}

#[test]
fn nothing_is_taken_when_the_pull_requests_cannot_be_read() {
    let mut w = world();
    w.can_build();
    w.github.issue.replace((8, "luandro", "luandro"));
    w.github
        .listed
        .replace(json!({ "message": "rate limited" }));
    let failed = w.walk_unasked(None).unwrap_err().to_string();
    assert!(failed.starts_with("poll: "), "{failed}");
    assert_eq!(w.created(), [0_u64; 0]);
}

/// Read again after the build: what would hold the push anyway saves the verification.
#[test]
fn an_overtaken_build_is_not_verified() {
    let w = world();
    let out = outside(&w.github);
    let why = |first| crate::walk::overtaken(&w.policy, &w.cfg, &out, REPO, 7, first);
    assert_eq!(why(true), None);

    let pr = closing(7, "luandro", "OWNER", ("luandro", "fix"));
    w.github.listed.replace(json!([pr]));
    assert!(why(true).unwrap().contains("#260"));
    // A follow-up round works on the factory's own pull request, which is open already.
    assert_eq!(why(false), None);

    w.github.listed.replace(json!("not a list"));
    assert!(
        why(true)
            .unwrap()
            .starts_with("cannot read open pull requests")
    );

    w.github.listed.replace(json!([]));
    w.github.issue.replace((8, "luandro", "luandro"));
    for first in [true, false] {
        assert_eq!(
            why(first).unwrap(),
            "issue #7 is no longer open with the label factory:skeleton"
        );
    }
}
