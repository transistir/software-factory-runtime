//! The look a walk takes at the pull requests, in the world of the pass.

use super::super::midwalk;
use super::*;

const WALKING: &str = "github:luandro/guia-la#8";

impl World {
    /// The look of a walk on another issue, half an hour from now.
    fn look(&mut self) -> Vec<Stands> {
        self.look_from(WALKING)
    }

    fn look_from(&mut self, walking: &str) -> Vec<Stands> {
        midwalk::tell(
            &mut self.ledger,
            &self.policy,
            &self.profile,
            &self.cfg,
            &outside(&self.github),
            walking,
            OffsetDateTime::now_utc() + Duration::minutes(30),
        )
        .unwrap()
    }

    fn looked(&mut self) -> Followed {
        let mut all = self.look();
        assert_eq!(all.len(), 1);
        all.pop().unwrap().followed.unwrap()
    }

    fn merges(&self) -> usize {
        let merged = self.ledger.events(EventFilter::kind("merge.recorded"));
        merged.unwrap().len()
    }

    /// A walk that reaches a safe point.
    fn safe_point(&mut self, earlier: Option<&crate::walk::Earlier>) {
        self.can_build();
        let build = crate::smoke::chosen(&self.policy, &self.cfg).unwrap();
        let role = crate::smoke::builder_role(&self.cfg).unwrap();
        let entry = crate::smoke::entry(&self.cfg, &build, &role, &NoModel).unwrap();
        let job = crate::walk::Job {
            policy: &self.policy,
            profile: &self.profile,
            cfg: &self.cfg,
            out: &outside(&self.github),
            build: &build,
            role: &role,
            entry: &entry,
            item: &json!({}),
            issue_key: WALKING,
            run: "issue-8",
            run_dir: &self.cfg.run_dir.join("issue-8"),
            prompt: String::new(),
            earlier,
        };
        midwalk::look(&mut self.ledger, &job);
    }
}

#[test]
fn a_walk_posts_the_card_of_a_pull_request_that_became_ready() {
    let mut w = world();
    assert_eq!(w.looked(), Followed::Ready);
    let said = w.github.said();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("Recommendation: merge it."), "{}", said[0]);
    // The next pass finds it said.
    assert_eq!(w.pass(), Followed::Ready);
    assert_eq!(w.github.said().len(), 1);
}

#[test]
fn a_walk_records_a_merge() {
    let mut w = world();
    w.github.pull.borrow_mut()["merged"] = json!(true);
    assert_eq!(w.looked(), Followed::Merged);
    assert_eq!(w.merges(), 1);
}

#[test]
fn a_walk_leaves_a_round_that_is_due_to_the_next_pass() {
    let mut w = world();
    w.github.comment("luandro", "OWNER", "Is noon right?");
    assert!(matches!(w.looked(), Followed::Waiting(_)));
    assert!(w.github.said().is_empty());
    assert!(!w.cfg.run_dir.join("issue-7-r1.given.json").exists());
    assert!(!w.cfg.run_dir.join("issue-7-r1").exists());
    w.ends = vec![no_change("Yes.")];
    assert_eq!(w.pass(), Followed::Answered);
}

/// A round an earlier process died in is ended by a pass, never by a walk. Were its merge
/// recorded here, no pass would look at the pull request again to end it.
#[test]
fn a_walk_leaves_an_unfinished_round_alone() {
    for merged in [false, true] {
        let mut w = world();
        std::fs::create_dir(w.cfg.run_dir.join("issue-7-r1")).unwrap();
        w.github.pull.borrow_mut()["merged"] = json!(merged);
        assert!(matches!(w.looked(), Followed::Waiting(_)));
        assert_eq!(w.merges(), 0);
        assert!(w.github.said().is_empty());
        let rounds = w.ledger.events(EventFilter::kind("follow_up.round"));
        assert!(rounds.unwrap().is_empty());
    }
}

#[test]
fn a_walk_ends_no_walk_and_settles_no_effect() {
    let mut w = world();
    let mut taken = NewEvent::new(
        intake::CREATED,
        Actor::system("intake"),
        json!({ "repo": REPO, "external_ref": 8 }),
    );
    taken.issue = Some(WALKING.into());
    w.ledger.append(vec![taken]).unwrap();
    let pushed = w.ledger.intents().unwrap().remove(0);
    let intent = w
        .ledger
        .plan_intent(ledger::NewIntent {
            operation_id: format!("candidate_push:{REPO}:factory/issue-8:abc"),
            kind: IntentKind::CandidatePush,
            bindings: pushed.bindings,
            preconditions: ledger::Preconditions::none(),
            retry_of: None,
            issue: Some(WALKING.into()),
            task: None,
            actor: Actor::rule("SK1"),
        })
        .unwrap();
    w.ledger
        .authorize(intent.effect_id, |_| ledger::Recheck::Passed {
            rule: "x".into(),
        })
        .unwrap();
    w.ledger.mark_sent(intent.effect_id).unwrap();
    assert_eq!(w.looked(), Followed::Ready);
    let state = w.ledger.intent(intent.effect_id).unwrap().state;
    assert_eq!(state, IntentState::Sent);
    let ends = w.ledger.events(EventFilter::kind("walk.stopped"));
    assert!(ends.unwrap().is_empty());
}

#[test]
fn a_walk_leaves_the_pull_request_of_its_own_issue() {
    let mut w = world();
    assert!(w.look_from(ISSUE).is_empty());
    assert!(w.github.said().is_empty());
}

#[test]
fn a_walk_looks_only_when_asked_and_at_most_every_ten_minutes() {
    let mut w = world();
    w.github.pull.borrow_mut()["merged"] = json!(true);
    // `factory run`: nobody asked.
    midwalk::overdue();
    w.safe_point(None);
    assert_eq!(w.merges(), 0);

    let watch = midwalk::watch();
    w.safe_point(None);
    assert_eq!(w.merges(), 0, "the pass before the walk has just looked");
    // A repair round is a part of a pass: no pass runs inside it.
    midwalk::overdue();
    let earlier = crate::walk::Earlier {
        commit: w.candidate.clone(),
        base: w.base.clone(),
        git_dir: w.cfg.run_dir.join("issue-7/git"),
    };
    w.safe_point(Some(&earlier));
    assert_eq!(w.merges(), 0);
    w.safe_point(None);
    assert_eq!(w.merges(), 1);

    let mut other = world();
    other.github.pull.borrow_mut()["merged"] = json!(true);
    other.safe_point(None);
    assert_eq!(other.merges(), 0, "too soon after the last look");
    drop(watch);
    midwalk::overdue();
    other.safe_point(None);
    assert_eq!(other.merges(), 0);
}
