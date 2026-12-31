//! The default builder resolved from the free-model source, through the ledger: which model
//! is smoked and used, what a wait leaves behind, and the replay. The rules themselves are
//! tested next to them, in `selection.rs` and `source.rs`.
//!
//! Smoke runs are scripted: they reserve and record as real ones do, without a sandbox.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adapters::github::Get;
use broker::server::{Response, Upstream};
use broker::{Outbound, Refusal};
use control_plane::selection::{STAGE, Selection, SmokeEnd};
use control_plane::{Config, Outside, Smoked, WalkError, Walked, replay, rules, walk};
use effects::github::Rest;
use ledger::{
    Actor, Amount, DecisionContext, EventFilter, Ledger, LedgerError, NewEvent, NewReservation,
};
use policy::profile::Profile;
use policy::role::Role;
use policy::{Build, Builder, Policy};
use runtime::eligibility::{self, Observed};
use runtime::evaluation::{self, Entry, EvaluationError};
use serde_json::{Value, json};
use time::OffsetDateTime;

const POLICY: &str = include_str!("../../../policy/factory.toml");
const PROFILE: &str = include_str!("../../../targets/guia-la/profile.toml");
const SAMPLE: &str = include_str!("fixtures/free_models_junior_v2.json");
const REPO: &str = "luandro/guia-la";
const PINNED: &str = "z-ai/glm-5.3:free";

/// The provider: its price list, or an error, and what it was asked.
struct Provider {
    status: u16,
    models: Vec<Value>,
    asked: Mutex<Vec<String>>,
}

impl Upstream for Provider {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        assert!(out.headers.iter().all(|(k, _)| k != "authorization"));
        self.asked.lock().unwrap().push(out.url.clone());
        Ok(Response {
            status: self.status,
            headers: vec![],
            body: json!({ "data": self.models }).to_string().into_bytes(),
        })
    }
}

fn at_price(id: &str, price: &str) -> Value {
    let slug = format!("{}-20261201", id.trim_end_matches(":free"));
    json!({ "id": id, "canonical_slug": slug, "pricing": { "prompt": price, "completion": "0" } })
}

fn lists(ids: &[&str]) -> Arc<Provider> {
    Arc::new(Provider {
        status: 200,
        models: ids.iter().map(|id| at_price(id, "0")).collect(),
        asked: Mutex::default(),
    })
}

fn unreadable() -> Arc<Provider> {
    Arc::new(Provider {
        status: 500,
        models: vec![],
        asked: Mutex::default(),
    })
}

/// Issue 7, with these labels, the skeleton label applied by `by`.
struct Issues {
    labels: Vec<&'static str>,
    by: &'static str,
}

impl Get for Issues {
    fn get(&self, path: &str) -> Result<Value, String> {
        let labels: Vec<_> = self.labels.iter().map(|l| json!({ "name": l })).collect();
        Ok(if path.contains("/issues?state=open") {
            json!([{ "number": 7, "title": "t", "body": "b", "labels": labels, "user": { "login": "luandro", "type": "User" } }])
        } else if path.contains("/pulls?state=open") {
            json!([])
        } else {
            json!([{ "event": "labeled", "label": { "name": "factory:skeleton" }, "actor": { "login": self.by } }])
        })
    }
}

const LABELLED: Issues = Issues {
    labels: vec![],
    by: "luandro",
};

/// What each read of the open issues finds, a list or an `error`; the last one stays. The owner applied the
/// skeleton label to all of them, unless its first issue is `labelled_by` a stranger.
struct Reads {
    lists: RefCell<Vec<Value>>,
    by: Cell<&'static str>,
}

impl Reads {
    fn new(reads: impl IntoIterator<Item = Value>) -> Self {
        Self {
            lists: RefCell::new(reads.into_iter().collect()),
            by: Cell::new("luandro"),
        }
    }
}

impl Get for Reads {
    fn get(&self, path: &str) -> Result<Value, String> {
        if !path.contains("/issues?state=open") {
            let by = self.by.get();
            return Issues { labels: vec![], by }.get(path);
        }
        let mut lists = self.lists.borrow_mut();
        let list = if lists.len() > 1 {
            lists.remove(0)
        } else {
            lists[0].clone()
        };
        if let Some(why) = list["error"].as_str() {
            return Err(why.to_owned());
        }
        let stranger = list[0]["labelled_by"] == "stranger";
        self.by.set(if stranger { "stranger" } else { "luandro" });
        Ok(list)
    }
}

/// An open issue whose complete labels GitHub gives as `labels`.
fn issue(number: u64, labels: Value) -> Value {
    json!({ "number": number, "title": "t", "body": "b", "labels": labels, "user": { "login": "luandro", "type": "User" } })
}

/// GitHub with no pull request on the first read and an open one after it.
struct PrAppears(Cell<bool>);

impl Rest for PrAppears {
    fn get(&self, _: &str) -> Result<(u16, Value), String> {
        let prs = if self.0.replace(true) {
            json!([{ "number": 12, "state": "open" }])
        } else {
            json!([])
        };
        Ok((200, prs))
    }
    fn post(&self, _: &str, _: &Value) -> Result<(u16, Value), String> {
        panic!("nothing is sent")
    }
}

struct NoRest;

impl Rest for NoRest {
    fn get(&self, _: &str) -> Result<(u16, Value), String> {
        Ok((200, json!([])))
    }
    fn post(&self, _: &str, _: &Value) -> Result<(u16, Value), String> {
        panic!("nothing is sent")
    }
}

struct World {
    dir: tempfile::TempDir,
    ledger: Ledger,
    policy: Policy,
    cfg: Config,
}

impl World {
    /// The shipped policy, an eligible repository and a report of ranked models, best first.
    fn new(ranked: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (mut ledger, _) =
            Ledger::init_with_owner(&dir.path().join("ledger.db"), "luandro").unwrap();
        let systems = eligibility::system_names(&Profile::parse(PROFILE).unwrap());
        for (kind, payload) in [
            (
                eligibility::FORK_SETTINGS_CONFIRMED,
                json!({ "repo": REPO }),
            ),
            (
                eligibility::CONNECTED_SYSTEMS_CONFIRMED,
                json!({ "repo": REPO, "systems": systems }),
            ),
        ] {
            let event = NewEvent::new(kind, Actor::person("luandro"), payload);
            ledger.append(vec![event]).unwrap();
        }
        // Not a directory, so a walk that takes the issue in ends right after, without Docker.
        std::fs::create_dir(dir.path().join("runs")).unwrap();
        for issue in ["issue-7", "issue-8"] {
            std::fs::write(dir.path().join("runs").join(issue), "").unwrap();
        }
        let roles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../roles");
        let cfg = Config {
            label: "factory:skeleton".into(),
            target_url: String::new(),
            fork_url: String::new(),
            fork_owner: String::new(),
            run_dir: dir.path().join("runs"),
            image: "none".into(),
            opencode: roles.join("builder/role.toml"),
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
            disk: 1 << 20,
            roles_dir: roles,
            builder: Builder::Default,
            free_models: Some(dir.path().join("report.json")),
            // Far more than any run asks for, so no test depends on the machine.
            offer: Some(Amount {
                cpu_milli: 64_000,
                memory: 256 * GB,
                disk: 1024 * GB,
            }),
        };
        let world = Self {
            dir,
            ledger,
            policy: Policy::parse(POLICY).unwrap(),
            cfg,
        };
        world.report(ranked, |_| {});
        world
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("report.json")
    }

    /// The shared sample's shape, written now, with one ranked model per id.
    fn report(&self, ranked: &[&str], change: fn(&mut Value)) {
        let mut doc: Value = serde_json::from_str(SAMPLE).unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        doc["generated_unix"] = json!(now);
        doc["catalogue_generated_unix"] = json!(now);
        let row = doc["models"][2].clone();
        let rows = ranked.iter().enumerate().map(|(n, id)| {
            let mut row = row.clone();
            row["lane"] = json!("ranked");
            row["intelligence"] = json!(50.5 - n as f64);
            row["routes"][0]["route_model"] = json!(id);
            row
        });
        doc["models"] = rows.collect();
        change(&mut doc);
        std::fs::write(self.path(), doc.to_string()).unwrap();
    }

    fn role(&self) -> Role {
        control_plane::smoke::builder_role(&self.cfg).unwrap()
    }

    fn entry(&self, model: &str) -> Entry {
        let build = Build {
            model: model.into(),
            ..self.policy.build.clone().unwrap()
        };
        let nobody = unreadable();
        let entry =
            control_plane::smoke::entry(&self.cfg, &build, &self.role(), nobody.as_ref()).unwrap();
        let listed = at_price(model, "0");
        Entry {
            canonical_model: listed["canonical_slug"].as_str().map(str::to_owned),
            ..entry
        }
    }

    fn smoked(&mut self, model: &str, passed: bool) {
        let entry = self.entry(model);
        run_smoke(&mut self.ledger, &self.policy, &entry, passed, None).unwrap();
    }

    fn walk(&mut self, model: &Arc<Provider>, issues: &dyn Get) -> Result<Walked, WalkError> {
        self.walk_with(model, issues, &NoRest, None)
    }

    fn walk_with(
        &mut self,
        model: &Arc<Provider>,
        issues: &dyn Get,
        rest: &dyn Rest,
        retry: Option<u64>,
    ) -> Result<Walked, WalkError> {
        let outside = Outside {
            issues,
            rest,
            model: model.clone(),
            model_credential: "key".into(),
            push_token: None,
        };
        let profile = Profile::parse(PROFILE).unwrap();
        walk(
            &mut self.ledger,
            &self.policy,
            &profile,
            &self.cfg,
            &outside,
            retry,
        )
    }

    /// The numbers of the issues taken in.
    fn taken(&self) -> Vec<u64> {
        let events = self.ledger.events(EventFilter::kind("intake.created"));
        let numbers = events.unwrap().into_iter();
        numbers
            .map(|e| e.payload["external_ref"].as_u64().unwrap())
            .collect()
    }

    /// One selection whose smoke runs end as `script` says, by model; a model it does not
    /// name must not be smoked. Gives the models smoked and the outcome.
    fn select(
        &mut self,
        model: &Provider,
        script: &[(&str, bool, Option<u16>)],
    ) -> (Vec<String>, Result<(Build, Entry), String>) {
        let build = self.policy.build.clone().unwrap();
        let role = self.role();
        let mut selection = Selection::gather(
            &self.ledger,
            &self.policy,
            REPO,
            &self.cfg,
            &build,
            &role,
            model,
            None,
        )
        .unwrap();
        let mut runs = Vec::new();
        let policy = &self.policy;
        selection
            .qualify(&mut self.ledger, &mut |ledger, build, entry| {
                let (_, passed, denied) = script
                    .iter()
                    .find(|(model, ..)| *model == build.model)
                    .unwrap_or_else(|| panic!("{} was smoked", build.model));
                assert_eq!(entry.model, build.model);
                let end = run_smoke(ledger, policy, entry, *passed, *denied)?;
                if !matches!(end.0, Smoked::Waiting(_)) {
                    runs.push(build.model.clone());
                }
                Ok(end)
            })
            .unwrap();
        let chosen = selection.conclude(&mut self.ledger, &self.policy).unwrap();
        (runs, chosen)
    }

    fn count(&self, kind: &str) -> usize {
        self.ledger.events(EventFilter::kind(kind)).unwrap().len()
    }

    /// The action of the newest decision, without its hash.
    fn decided(&self) -> String {
        let events = self.ledger.events(EventFilter::kind("decision.recorded"));
        let events = events.unwrap();
        let mut selections = events.iter().filter(|e| e.payload["rule_id"] == STAGE);
        let action = selections.next_back().unwrap().payload["action"].clone();
        let (action, hash) = action.as_str().unwrap().split_once('#').unwrap();
        assert_eq!(hash.len(), 64);
        action.to_owned()
    }
}

fn run_smoke(
    ledger: &mut Ledger,
    policy: &Policy,
    entry: &Entry,
    passed: bool,
    denied: Option<u16>,
) -> SmokeEnd {
    let now = OffsetDateTime::now_utc();
    let reservation = match evaluation::reserve(ledger, policy, "smoke", entry, now) {
        Ok(reservation) => reservation,
        Err(EvaluationError::AllowanceUsed { day, .. }) => return Ok((Smoked::Waiting(day), None)),
        Err(EvaluationError::Ledger(e)) => return Err(e.into()),
    };
    evaluation::record_smoke(ledger, policy, entry, &reservation, passed, "scripted")?;
    let end = if passed {
        Smoked::Passed
    } else {
        Smoked::Failed("scripted".into())
    };
    Ok((end, denied))
}

const FOUR: [&str; 4] = ["v/a:free", "v/b:free", "v/c:free", "v/d:free"];

fn all() -> Arc<Provider> {
    lists(&[&FOUR[..], &[PINNED]].concat())
}

#[test]
fn a_failed_smoke_run_moves_on_to_the_next_model() {
    let mut w = World::new(&FOUR);
    let provider = all();
    let (runs, chosen) = w.select(&provider, &[(FOUR[0], false, None), (FOUR[1], true, None)]);
    assert_eq!(runs, FOUR[..2]);
    let (build, entry) = chosen.unwrap();
    assert_eq!(
        (build.model.as_str(), &build.route[..]),
        (FOUR[1], "openrouter")
    );
    assert_eq!(entry, w.entry(FOUR[1]));
    assert_eq!(w.decided(), "select:v/b:free");
    assert_eq!(
        provider.asked.lock().unwrap().len(),
        1,
        "one list per selection"
    );

    // Right after, the failed one is skipped and the other needs no new run.
    let (runs, chosen) = w.select(&provider, &[]);
    assert!(runs.is_empty());
    assert_eq!(chosen.unwrap().0.model, FOUR[1]);
}

#[test]
fn a_selection_stops_at_the_candidate_limit() {
    let mut w = World::new(&FOUR);
    let script = FOUR.map(|model| (model, false, None));
    let (runs, chosen) = w.select(&all(), &script);
    assert_eq!(runs, FOUR[..3]);
    assert!(chosen.unwrap_err().starts_with("max_candidates"));
    assert_eq!(w.decided(), "wait");
    assert_eq!(w.count("evaluation.reserved"), 3);
}

#[test]
fn a_refused_account_stops_the_selection() {
    let mut w = World::new(&FOUR);
    let (runs, chosen) = w.select(&all(), &[(FOUR[0], false, Some(402))]);
    assert_eq!(runs, FOUR[..1]);
    assert!(chosen.unwrap_err().starts_with("provider_denied"));
}

#[test]
fn a_used_up_allowance_takes_a_ready_model_or_waits() {
    for ready in [true, false] {
        let mut w = World::new(&FOUR);
        w.policy = Policy::parse(&POLICY.replace("runs_per_day = 20", "runs_per_day = 1")).unwrap();
        w.smoked(FOUR[2], ready);
        let script = FOUR.map(|model| (model, true, None));
        let (runs, chosen) = w.select(&all(), &script);
        assert!(runs.is_empty());
        assert_eq!(w.count("evaluation.reserved"), 1);
        match chosen {
            Ok((build, _)) => assert!(ready && build.model == FOUR[2]),
            Err(why) => assert!(!ready && why.starts_with("allowance_used"), "{why}"),
        }
    }
}

/// Without a usable report only the policy's own model is left, and its price is checked
/// like any other.
#[test]
fn an_unusable_report_leaves_the_pinned_model_if_it_is_free() {
    let changes: [fn(&mut Value); 3] = [
        |doc| doc["schema_version"] = json!(3),
        |doc| doc["generated_unix"] = json!(1_000),
        |doc| doc["models"] = json!("x".repeat(5 << 20)),
    ];
    for change in changes {
        let mut w = World::new(&[]);
        w.report(&FOUR, change);
        let (_, chosen) = w.select(&all(), &[(PINNED, true, None)]);
        assert_eq!(chosen.unwrap().0.model, PINNED);
    }
    let mut w = World::new(&FOUR);
    w.cfg.free_models = None;
    let (_, chosen) = w.select(&all(), &[(PINNED, true, None)]);
    assert_eq!(chosen.unwrap().0.model, PINNED);

    // Even with a passed smoke run, a price or a missing row rules it out.
    let priced = Provider {
        status: 200,
        models: vec![at_price(PINNED, "0.00000001")],
        asked: Mutex::default(),
    };
    for provider in [&priced, lists(&[]).as_ref()] {
        let (runs, chosen) = w.select(provider, &[]);
        assert!(runs.is_empty());
        assert!(chosen.unwrap_err().starts_with("no_candidate"));
    }
}

/// A wait takes nothing in, so the next run finds the same issue. The decision then replays
/// from the ledger alone, after the report is gone and the policy names no source.
#[test]
fn a_wait_leaves_the_issue_and_the_choice_replays() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    let walked = w.walk(&unreadable(), &LABELLED).unwrap();
    assert!(
        matches!(&walked, Walked::Waiting(why) if why.starts_with("price_list_unreadable")),
        "{walked:?}"
    );
    assert_eq!(w.count("intake.created") + w.count("walk.stopped"), 0);
    assert_eq!(w.decided(), "wait");

    let walked = w.walk(&all(), &LABELLED);
    assert!(
        matches!(&walked, Err(e) if e.to_string().starts_with("run dir")),
        "{walked:?}"
    );
    assert_eq!(w.count("intake.created"), 1);
    assert_eq!(w.decided(), "select:v/a:free");

    std::fs::remove_file(w.path()).unwrap();
    let start = POLICY.find("[build.source]\n").unwrap();
    let end = start + POLICY[start..].find("\n\n").unwrap();
    let later = format!("{}{}", &POLICY[..start], &POLICY[end..]);
    let mut later = Policy::parse(&later).unwrap();
    later.version += 1;
    assert_eq!(replay(&w.ledger, &later).unwrap(), 3);
}

#[test]
fn a_security_issue_waits_before_anything_is_read_or_run() {
    for labels in [
        vec!["factory:skeleton", "type:Security"],
        vec!["SECURITY", "factory:skeleton"],
    ] {
        let mut w = World::new(&FOUR);
        w.smoked(FOUR[0], true);
        let provider = all();
        // Whoever applied it: the issue's events name nobody for this label.
        let issue = Issues {
            labels,
            by: "luandro",
        };
        let walked = w.walk(&provider, &issue).unwrap();
        assert!(
            matches!(&walked, Walked::Waiting(why) if why.starts_with("security_label")),
            "{walked:?}"
        );
        assert!(provider.asked.lock().unwrap().is_empty());
        assert_eq!(w.count("intake.created"), 0);
        assert_eq!(
            w.count("evaluation.reserved"),
            1,
            "only the one set up here"
        );
    }
}

/// Security work, or an issue whose labels cannot be read, does not hold up the next issue.
/// It is never taken in, and waits once nothing else is new.
#[test]
fn a_security_issue_is_passed_over_for_the_next_one() {
    for (labels, code) in [
        (json!([{ "name": "security" }]), "security_label"),
        (json!(null), "labels_unreadable"),
    ] {
        let mut w = World::new(&FOUR);
        w.smoked(FOUR[0], true);
        let issues = Reads::new([json!([issue(7, labels), issue(8, json!([]))])]);
        let walked = w.walk(&all(), &issues);
        assert!(
            matches!(&walked, Err(e) if e.to_string().starts_with("run dir")),
            "{walked:?}"
        );
        assert_eq!(w.taken(), [8]);
        for retry in [None, Some(7)] {
            let walked = w.walk_with(&all(), &issues, &NoRest, retry).unwrap();
            assert!(
                matches!(&walked, Walked::Waiting(why) if why.starts_with(code)),
                "{walked:?}"
            );
        }
        let key = EventFilter::issue(format!("github:{REPO}#7"));
        let events = w.ledger.events(key).unwrap();
        assert!(events.iter().all(|e| !e.kind.starts_with("intake.")));
        assert_eq!(w.taken(), [8]);
    }
}

/// The issue is read again right before intake, also when nothing had to be smoked.
#[test]
fn an_issue_that_changed_during_the_selection_waits() {
    let before = || json!([issue(7, json!([]))]);
    let mut edited = before();
    edited[0]["body"] = json!("something else");
    let mut relabelled = before();
    relabelled[0]["labelled_by"] = json!("stranger");
    for (after, code) in [
        (edited, "issue_changed"),
        (relabelled, "issue_changed"),
        (json!([]), "issue_changed"),
        (json!([issue(8, json!([]))]), "issue_changed"),
        (json!([issue(7, json!(["Security"]))]), "security_label"),
        (json!([issue(7, json!(null))]), "labels_unreadable"),
    ] {
        let mut w = World::new(&FOUR);
        w.smoked(FOUR[0], true);
        let walked = w.walk(&all(), &Reads::new([before(), after])).unwrap();
        assert!(
            matches!(&walked, Walked::Waiting(why) if why.starts_with(code)),
            "{code}: {walked:?}"
        );
        assert!(w.taken().is_empty());
        assert_eq!(w.decided(), "wait");
        assert_eq!(replay(&w.ledger, &w.policy).unwrap(), 1);
    }
}

/// When the issue cannot be read again, it stays where it is, and what the selection's smoke
/// runs led to is on record.
#[test]
fn a_failed_second_read_keeps_the_decision_and_takes_nothing_in() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    let issues = Reads::new([json!([issue(7, json!([]))]), json!({ "error": "HTTP 502" })]);
    let failed = w.walk(&all(), &issues).unwrap_err().to_string();
    assert!(failed.contains("HTTP 502"), "{failed}");
    assert!(w.taken().is_empty());
    assert_eq!(w.decided(), format!("select:{}", FOUR[0]));
    assert_eq!(replay(&w.ledger, &w.policy).unwrap(), 1);
}

/// An issue that shows up in between is not the one the model was selected for.
#[test]
fn intake_takes_the_issue_the_selection_was_made_for() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    let (seven, eight) = (issue(7, json!([])), issue(8, json!([])));
    let issues = Reads::new([json!([eight]), json!([seven, eight])]);
    assert!(w.walk(&all(), &issues).is_err());
    assert_eq!(w.taken(), [8]);
}

#[test]
fn a_pull_request_that_appears_during_the_selection_stops_a_retry() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    assert!(w.walk(&all(), &LABELLED).is_err());
    let decisions = w.count("decision.recorded");
    let rest = PrAppears(Cell::new(false));
    let walked = w.walk_with(&all(), &LABELLED, &rest, Some(7)).unwrap();
    assert!(
        matches!(&walked, Walked::NotRetried(why) if why.contains("#12")),
        "{walked:?}"
    );
    assert_eq!(w.count("intake.retried"), 0);
    // The selection may have cost smoke runs, so it is on record all the same.
    assert_eq!(w.count("decision.recorded"), decisions + 1);
    assert_eq!(w.decided(), format!("select:{}", FOUR[0]));
    replay(&w.ledger, &w.policy).unwrap();
}

/// A label that is not the owner's sends nothing to the build, so no model is chosen for it.
#[test]
fn an_issue_no_rule_builds_costs_no_smoke_run() {
    let mut w = World::new(&FOUR);
    let provider = all();
    let issue = Issues {
        labels: vec!["factory:skeleton"],
        by: "stranger",
    };
    let walked = w.walk(&provider, &issue).unwrap();
    assert!(matches!(walked, Walked::NotRouted(_)), "{walked:?}");
    assert!(provider.asked.lock().unwrap().is_empty());
}

/// A result changed after the fact, in its hash or in its readable form, fails the replay.
#[test]
fn a_tampered_result_fails_the_replay() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    w.select(&all(), &[]).1.unwrap();
    assert_eq!(replay(&w.ledger, &w.policy).unwrap(), 1);
    let snapshot = w.ledger.events(EventFilter::kind("snapshot.recorded"));
    let inputs = snapshot.unwrap()[0].payload["inputs"].clone();
    // The last one hides behind an honest decision on the same facts.
    for (in_action, after_honest) in [(true, false), (false, false), (false, true)] {
        // The ledger is append-only, so the forged decision goes into one of its own.
        let dir = tempfile::tempdir().unwrap();
        let (mut ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
        let context = DecisionContext {
            issue: None,
            task: None,
            actor: Actor::rule("skeleton"),
            policy_version: "4".into(),
        };
        let forge = |inputs: &Value| {
            let mut verdict = rules(&w.policy, inputs);
            let field = if in_action {
                &mut verdict.action
            } else {
                &mut verdict.reason
            };
            let forged = field.replacen("v/a:free", "v/b:free", 1);
            assert_ne!(*field, forged);
            *field = forged;
            verdict
        };
        if after_honest {
            let honest = |inputs: &Value| rules(&w.policy, inputs);
            ledger.decide(&inputs, honest, context.clone()).unwrap();
        }
        ledger.decide(&inputs, forge, context).unwrap();
        assert!(matches!(
            replay(&ledger, &w.policy),
            Err(LedgerError::ReplayMismatch { .. })
        ));
    }
}

/// Without a source the walk is the old one: it asks nobody and wants the owner's smoke run.
#[test]
fn without_a_source_nothing_is_selected() {
    let mut w = World::new(&FOUR);
    w.policy.build.as_mut().unwrap().source = None;
    let provider = all();
    let walked = w.walk(&provider, &LABELLED).unwrap();
    assert!(matches!(walked, Walked::NeedsSmoke(_)), "{walked:?}");
    assert!(provider.asked.lock().unwrap().is_empty());
    assert_eq!(w.count("decision.recorded"), 0);
}

const GB: u64 = 1 << 30;
const BUILD: Amount = Amount {
    cpu_milli: 500,
    memory: 4 * GB,
    disk: 4 * GB,
};
const VERIFY: Amount = Amount {
    cpu_milli: 2000,
    memory: 4 * GB,
    disk: 6 * GB,
};
const ONE_RUN: Amount = Amount {
    cpu_milli: 2000,
    memory: 4 * GB,
    disk: 10 * GB,
};

/// ND4: a run needs 10 GB of disk and only 9 GB is free. It waits before any model is
/// called, and takes nothing in or spends anything.
#[test]
fn nd4_a_run_with_no_room_waits_and_calls_no_model() {
    let mut w = World::new(&FOUR);
    w.cfg.offer = Some(Amount {
        disk: 9 * GB,
        ..ONE_RUN
    });
    let provider = all();
    let walked = w.walk(&provider, &LABELLED).unwrap();
    assert!(
        matches!(&walked, Walked::Waiting(why) if why.starts_with("no_room")),
        "{walked:?}"
    );
    assert!(provider.asked.lock().unwrap().is_empty());
    assert_eq!(w.count("evaluation.reserved"), 0);
    assert_eq!(w.count("intake.created"), 0);
    assert_eq!(w.count("walk.stopped"), 0);
    assert!(w.ledger.open_reservations().unwrap().is_empty());
}

/// A reservation left by a run that died is released before the next run asks for room;
/// without that the dead run would hold the whole machine forever.
#[test]
fn a_dead_runs_reservation_is_released_before_the_next_one() {
    let mut w = World::new(&FOUR);
    w.smoked(FOUR[0], true);
    w.cfg.offer = Some(ONE_RUN);
    let offers = [("lead".to_owned(), ONE_RUN)].into_iter().collect();
    let dead_dir = w.cfg.run_dir.join("issue-0");
    let version = w.policy.version_label();
    let dead = w
        .ledger
        .transact(|tx| {
            tx.reserve_run(
                &NewReservation {
                    repo: REPO.into(),
                    run: "issue-0".into(),
                    run_dir: dead_dir.display().to_string(),
                    policy_version: version.clone(),
                    build: ("lead".into(), BUILD),
                    verify: ("lead".into(), VERIFY),
                },
                &offers,
            )
        })
        .unwrap();
    let walked = w.walk(&all(), &LABELLED);
    assert!(
        matches!(&walked, Err(e) if e.to_string().starts_with("run dir")),
        "{walked:?}"
    );
    let released = w.ledger.events(EventFilter::kind("slot.released")).unwrap();
    let event = released
        .iter()
        .find(|e| e.payload["reservation"] == dead.to_string())
        .unwrap();
    assert_eq!(event.payload["why"], "the factory stopped");
    assert!(w.ledger.open_reservations().unwrap().is_empty());
}

/// Every way a walk ends releases its reservation: a wait before intake and a failure
/// after it. The release comes before the walk
/// records where it stopped.
#[test]
fn every_end_of_a_walk_releases_its_reservation() {
    let mut w = World::new(&FOUR);
    w.cfg.offer = Some(ONE_RUN);
    let walked = w.walk(&unreadable(), &LABELLED).unwrap();
    assert!(
        matches!(&walked, Walked::Waiting(why) if why.starts_with("price_list_unreadable")),
        "{walked:?}"
    );
    assert!(w.ledger.open_reservations().unwrap().is_empty());
    assert_eq!((w.count("slot.reserved"), w.count("slot.released")), (1, 1));

    w.smoked(FOUR[0], true);
    let walked = w.walk(&all(), &LABELLED);
    assert!(
        matches!(&walked, Err(e) if e.to_string().starts_with("run dir")),
        "{walked:?}"
    );
    assert!(w.ledger.open_reservations().unwrap().is_empty());
    assert_eq!((w.count("slot.reserved"), w.count("slot.released")), (2, 2));
    let events = w.ledger.events(EventFilter::all()).unwrap();
    let released = events
        .iter()
        .rposition(|e| e.kind == "slot.released")
        .unwrap();
    let stopped = events
        .iter()
        .rposition(|e| e.kind == "walk.stopped")
        .unwrap();
    assert!(
        released < stopped,
        "the slot is released before walk.stopped"
    );
}
