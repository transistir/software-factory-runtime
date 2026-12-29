//! Follow-up on a factory pull request, with GitHub's answers for guia-la #185 as recorded
//! on 2026-12-24 (cut down to the fields the factory reads).

use std::cell::RefCell;

use adapters::github::Get;
use adapters::pull::{checks, pull};
use policy::profile::Profile;
use runtime::follow_up::{Cause, Check, Checks, State, explain};
use serde_json::{Value, json};

const RECORDED: &str = include_str!("fixtures/guia-la-pr-185.json");
const PROFILE: &str = include_str!("../../../targets/guia-la/profile.toml");
const REPO: &str = "luandro/guia-la";
const HEAD: &str = "24b41e43664b4c6acf4b1d5a2236975582784280";
const ACTIONS: &str = "github-actions";
const AUDIT: &str = "Dependency audit (prod, high and above)";
const BASE: &str = "ea207a41f4c78f9ab07aafaed0c657ea151cecf9";

struct Recorded(RefCell<Value>);

impl Recorded {
    fn new() -> Self {
        Self(RefCell::new(serde_json::from_str(RECORDED).unwrap()))
    }
}

impl Get for Recorded {
    fn get(&self, path: &str) -> Result<Value, String> {
        self.0
            .borrow()
            .get(path)
            .cloned()
            .ok_or_else(|| format!("not recorded: {path}"))
    }
}

fn changed(files: &[&str]) -> Vec<String> {
    files.iter().map(|f| (*f).to_owned()).collect()
}

fn failed(app: &str, name: &str, steps: &[&str]) -> Check {
    Check {
        app: app.into(),
        name: name.into(),
        state: State::Failed(changed(steps)),
    }
}

fn causes(done: Checks) -> Vec<(String, Cause)> {
    match done {
        Checks::Done(red) => red.into_iter().map(|r| (r.check, r.cause)).collect(),
        waiting => panic!("{waiting:?}"),
    }
}

/// #185 is red because of a new advisory against pnpm, a check that was red before, and the
/// check that sums the others up. Nothing is left for the builder.
#[test]
fn every_red_check_of_the_first_factory_pr_is_explained() {
    let api = Recorded::new();
    let ci = Profile::parse(PROFILE).unwrap().ci;
    let pr = pull(&api, REPO, 185).unwrap();
    assert!(pr.open && !pr.merged);
    assert_eq!(pr.head, HEAD);
    let (head, base) = (
        checks(&api, REPO, HEAD).unwrap(),
        checks(&api, REPO, BASE).unwrap(),
    );
    let files = changed(&[
        "packages/core/src/text.ts",
        "packages/core/src/text.test.ts",
    ]);
    let mut red = causes(explain(&ci, &files, &head, &base));
    red.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        red,
        [
            ("Fast gate".to_owned(), Cause::SumsUp),
            (
                "Visual baselines (not required)".to_owned(),
                Cause::HumanReview
            ),
            ("Workspace checks".to_owned(), Cause::OtherFiles),
        ]
    );

    // The same results on a change that touches a manifest are the change's own.
    let files = changed(&["packages/core/package.json"]);
    let red = causes(explain(&ci, &files, &head, &base));
    let of = |name: &str| red.iter().find(|(n, _)| n == name).unwrap().1.clone();
    assert_eq!(of("Workspace checks"), Cause::ThisChange);
    assert_eq!(of("Fast gate"), Cause::ThisChange);
}

/// A head on which every check `Fast gate` looks at passed, the gate too.
fn green() -> Vec<Check> {
    let gate = &Profile::parse(PROFILE).unwrap().ci.aggregates[0];
    let names = gate.sums_up.iter().chain([&gate.check]);
    names
        .map(|name| Check {
            app: ACTIONS.into(),
            name: name.clone(),
            state: State::Passed,
        })
        .collect()
}

/// `green()` with these checks in place of the ones of the same name, or added.
fn with(checks: &[Check]) -> Vec<Check> {
    let mut all = green();
    all.retain(|c| checks.iter().all(|new| new.name != c.name));
    all.extend_from_slice(checks);
    all
}

fn cause_of(name: &str, head: &[Check], base: &[Check]) -> Cause {
    let ci = Profile::parse(PROFILE).unwrap().ci;
    let files = changed(&["packages/core/src/text.ts"]);
    let red = causes(explain(&ci, &files, head, base));
    red.into_iter().find(|(n, _)| n == name).unwrap().1
}

/// A second failed step, another step than on the base, or no step names at all: none of
/// these is explained away.
#[test]
fn a_failure_that_is_not_fully_known_counts_as_the_changes_own() {
    let one = |head: Check, base: &[Check]| {
        cause_of(&head.name, &with(std::slice::from_ref(&head)), base)
    };
    let workspace = |steps: &[&str]| failed(ACTIONS, "Workspace checks", steps);
    assert_eq!(one(workspace(&[AUDIT]), &[]), Cause::OtherFiles);
    assert_eq!(one(workspace(&[AUDIT, "Install"]), &[]), Cause::ThisChange);
    let e2e = |step: &str| failed(ACTIONS, "E2E (Playwright) and test report", &[step]);
    assert_eq!(one(e2e("b"), &[e2e("b")]), Cause::RedOnBase);
    assert_eq!(one(e2e("b"), &[e2e("a")]), Cause::ThisChange);
    let status = failed("status", "deploy", &[]);
    assert_eq!(one(status.clone(), &[status]), Cause::ThisChange);
}

/// A red summary is explained only by the checks it looks at, and only when it failed in
/// the step that looks at them.
#[test]
fn a_summary_needs_a_red_check_it_really_sums_up() {
    let gate = |step: &str| failed(ACTIONS, "Fast gate", &[step]);
    let every = "Every fast job succeeded";
    let audit = failed(ACTIONS, "Workspace checks", &[AUDIT]);
    let of_gate = |head: &[Check], base: &[Check]| cause_of("Fast gate", &with(head), base);
    assert_eq!(of_gate(&[audit.clone(), gate(every)], &[]), Cause::SumsUp);
    assert_eq!(
        of_gate(&[audit.clone(), gate("Set up job")], &[]),
        Cause::ThisChange
    );
    assert_eq!(of_gate(&[gate(every)], &[]), Cause::ThisChange);
    // Red on the base as well, but not one of the checks the gate looks at.
    let visual = failed(ACTIONS, "Visual baselines (not required)", &["Compare"]);
    assert_eq!(
        of_gate(&[visual.clone(), gate(every)], &[visual]),
        Cause::ThisChange
    );
    let docs = |state: State| Check {
        app: ACTIONS.into(),
        name: "Docs checks".into(),
        state,
    };
    for state in [State::Skipped, State::Failed(changed(&["Links"]))] {
        assert_eq!(
            of_gate(&[audit.clone(), docs(state), gate(every)], &[gate(every)]),
            Cause::ThisChange
        );
    }
}

/// A workflow started again on the same commit leaves its old result behind.
#[test]
fn only_the_newest_run_of_a_check_counts() {
    for (old, new, state) in [
        ("failure", "success", State::Passed),
        ("success", "failure", State::Failed(changed(&["Compare"]))),
        ("failure", "skipped", State::Failed(changed(&["Compare"]))),
        ("skipped", "skipped", State::Skipped),
    ] {
        let run = |id: u64, conclusion: &str| {
            json!({ "id": id, "name": "E2E", "app": { "slug": ACTIONS },
                    "status": "completed", "conclusion": conclusion })
        };
        let job = json!({ "steps": [{ "name": "Compare", "conclusion": "failure" }] });
        let at = format!("/repos/{REPO}/commits/c");
        let api = Recorded(RefCell::new(json!({
            format!("{at}/check-runs?per_page=100&page=1"): { "check_runs": [run(2, new), run(1, old)] },
            format!("{at}/status?per_page=100&page=1"): { "statuses": [] },
            format!("/repos/{REPO}/actions/jobs/1"): job,
            format!("/repos/{REPO}/actions/jobs/2"): job,
        })));
        let found = checks(&api, REPO, "c").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, state);
    }
}

/// Nothing is decided while a check runs, or before any check has reported.
#[test]
fn a_running_check_is_waited_for() {
    let api = Recorded::new();
    let ci = Profile::parse(PROFILE).unwrap().ci;
    assert_eq!(
        explain(&ci, &[], &[], &[]),
        Checks::Waiting(vec!["Fast gate".into()])
    );
    assert_eq!(
        explain(&Default::default(), &[], &[], &[]),
        Checks::Waiting(vec![])
    );
    let path = format!("/repos/{REPO}/commits/{HEAD}/check-runs?per_page=100&page=1");
    let name = {
        let mut answers = api.0.borrow_mut();
        let run = &mut answers[&path]["check_runs"][0];
        run["status"] = json!("in_progress");
        run["conclusion"] = json!(null);
        run["name"].as_str().unwrap().to_owned()
    };
    let head = checks(&api, REPO, HEAD).unwrap();
    assert_eq!(explain(&ci, &[], &head, &[]), Checks::Waiting(vec![name]));

    // Another app was quick, and the repository's own CI has not started.
    let only = [Check {
        app: "coderabbitai".into(),
        name: "review".into(),
        state: State::Passed,
    }];
    assert_eq!(
        explain(&ci, &[], &only, &[]),
        Checks::Waiting(vec!["Fast gate".into()])
    );
}

/// An answer that cannot be read stops the reading; it never looks like a green check.
#[test]
fn an_unreadable_answer_is_an_error() {
    let api = Recorded::new();
    let path = format!("/repos/{REPO}/commits/{HEAD}/check-runs?per_page=100&page=1");
    api.0.borrow_mut()[&path] = json!({ "message": "Not Found" });
    assert!(checks(&api, REPO, HEAD).is_err());
    assert!(checks(&api, REPO, "unknown").is_err());
    assert!(pull(&api, REPO, 1).is_err());

    let api = Recorded::new();
    api.0.borrow_mut()[&format!("/repos/{REPO}/actions/jobs/159362942439")] = json!({});
    assert!(checks(&api, REPO, HEAD).is_err());
}

/// GitHub's checks saw the base only if every run was created after the base moved there.
#[test]
fn only_runs_created_after_the_base_moved_saw_it() {
    struct Moved(Value, Value);
    impl Get for Moved {
        fn get(&self, path: &str) -> Result<Value, String> {
            match path.contains("/activity?ref=refs/heads/main&") {
                true => Ok(self.0.clone()),
                false => {
                    assert!(path.contains(&format!("head_sha={HEAD}&event=pull_request")));
                    Ok(self.1.clone())
                }
            }
        }
    }
    let at = |time: &str| json!({ "created_at": time });
    let moved = json!([{ "after": BASE, "timestamp": "2026-12-24T12:00:00Z" }]);
    let runs = |total: u64, all: Vec<Value>| json!({ "total_count": total, "workflow_runs": all });
    let (before, after) = (at("2026-12-24T11:59:59Z"), at("2026-12-24T12:00:01Z"));
    let saw = |moves: &Value, runs: Value| {
        adapters::pull::ci_saw_base(&Moved(moves.clone(), runs), REPO, HEAD, "main", BASE)
    };
    assert_eq!(saw(&moved, runs(1, vec![after.clone()])), Ok(true));
    let doubtful = [
        runs(2, vec![after.clone(), before]),
        runs(1, vec![at("2026-12-24T12:00:00Z")]),
        runs(0, vec![]),
        runs(101, vec![after.clone()]),
    ];
    for runs in doubtful {
        assert_eq!(saw(&moved, runs), Ok(false));
    }
    // GitHub's log of moves does not show the newest commit yet.
    let other = json!([{ "after": HEAD, "timestamp": "2026-12-24T12:00:00Z" }]);
    assert_eq!(saw(&other, runs(1, vec![after.clone()])), Ok(false));
    assert!(saw(&json!({}), runs(1, vec![after])).is_err());
    assert!(saw(&moved, json!({})).is_err());
}
