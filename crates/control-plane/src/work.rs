//! `factory work`: the runner. Each turn follows up on the open pull requests, then takes at
//! most one issue: a failed one again when the failure was not the change's, else a new one.
//! The ledger keeps its place between turns and restarts.

use ledger::{Actor, Event, EventFilter, IntentKind, IntentState, Ledger, NewEvent};
use policy::Policy;
use policy::profile::Profile;
use runtime::intake;
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::pass::{Stands, follow_up};
use crate::walk::{
    Base, Config, Outside, WalkError, Walked, branch_of, current_base, finished_attempt, walk_for,
};

/// The most attempts at one issue that the runner starts on its own: the first and two more.
const ATTEMPTS: usize = 3;
/// How long an outage gets to pass before the next attempt.
const PAUSE: Duration = Duration::minutes(30);
/// How long a failed base holds the issues back while it stays the same. The failure may have
/// been a flaky test or a slow host, so then the base is checked again.
const BASE_WAIT: Duration = Duration::hours(6);

/// What one turn did.
pub struct Turn {
    pub followed: Vec<Stands>,
    pub walked: Result<Walked, WalkError>,
}

/// What the runner may do about issues now.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// An outage may last; a new issue would run into it too.
    Pause(String),
    /// The base failed its check in this run, and has not changed since.
    WaitForBase { commit: String, run: String },
    /// Start over with the first of these issues that can be, whose last attempt an outage
    /// ended. With none, take a new one.
    Take(Vec<u64>),
}

/// Why a builder may not work with nobody watching: the owner lets a model from the free
/// source build only behind a senior check, which does not exist yet.
pub(crate) fn needs_a_person(build: &policy::Build) -> Option<String> {
    build.source.as_ref().map(|_| {
        "a model from the free source may not build unattended yet; use --builder strong".into()
    })
}

pub fn turn(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
) -> Result<Turn, WalkError> {
    let build = crate::smoke::named(policy, cfg, OffsetDateTime::now_utc().date())?;
    if let Some(why) = needs_a_person(&build) {
        return Err(WalkError::Step(why));
    }
    end_dead_walks(ledger, policy, profile, cfg)?;
    let followed = follow_up(ledger, policy, profile, cfg, out)?;
    // While a walk runs, it looks at the pull requests between its steps.
    let _watch = crate::pass::midwalk::watch();
    // An expired agreement holds new issues even when a base failure is on record.
    let next = build
        .check_retention()
        .map_err(WalkError::from)
        .and_then(|()| {
            next(ledger, profile, OffsetDateTime::now_utc(), || {
                current_base(cfg, profile)
            })
        });
    let walked = match next {
        // What the follow-up did is still told.
        Err(e) => Err(e),
        Ok(Next::Pause(why)) => Ok(Walked::Unavailable(why)),
        Ok(Next::WaitForBase { commit, run }) => Ok(Walked::WaitingForBase { commit, run }),
        Ok(Next::Take(again)) => {
            let mut walked = Ok(Walked::NothingNew);
            for number in again.into_iter().map(Some).chain([None]) {
                walked = walk_for(ledger, policy, profile, cfg, out, number, None);
                // Its label is gone, or only the owner can decide. The others go on, and
                // the next turn asks again.
                let Ok(Walked::NotRetried(why)) = &walked else {
                    break;
                };
                eprintln!(
                    "factory: issue #{} is not tried again: {why}",
                    number.unwrap_or(0)
                );
            }
            walked
        }
    };
    Ok(Turn { followed, walked })
}

/// An issue's last attempt: its number, and the event that ended it.
struct Attempt {
    issue: String,
    number: u64,
    nth: usize,
    /// How many ended with a base failure or a refusal from the model provider.
    uncounted: usize,
    ended: Option<Event>,
}

/// The last attempt at every issue of the repository.
fn attempts(ledger: &Ledger, profile: &Profile) -> Result<Vec<Attempt>, WalkError> {
    let mut all: Vec<Attempt> = Vec::new();
    for event in ledger.events(EventFilter::all())? {
        let Some(issue) = event.issue.clone() else {
            continue;
        };
        let known = all.iter_mut().find(|a| a.issue == issue);
        match (event.kind.as_str(), known) {
            (intake::CREATED | intake::RETRIED, Some(attempt)) => {
                attempt.nth += 1;
                attempt.ended = None;
            }
            (intake::CREATED | intake::RETRIED, None) if event.payload["repo"] == profile.repo => {
                all.push(Attempt {
                    number: event.payload["external_ref"].as_u64().unwrap_or_default(),
                    issue,
                    nth: 1,
                    uncounted: 0,
                    ended: None,
                });
            }
            ("walk.stopped", Some(attempt)) => {
                attempt.uncounted += usize::from(
                    event.payload["refused"] == true || event.payload["base_failed"].is_object(),
                );
                attempt.ended = Some(event);
            }
            _ => {}
        }
    }
    Ok(all)
}

fn at(event: &Event) -> Result<OffsetDateTime, WalkError> {
    OffsetDateTime::parse(&event.occurred_at, &Rfc3339)
        .map_err(|e| WalkError::Step(format!("{}: {e}", event.occurred_at)))
}

pub(crate) fn recent_base_failure(
    event: &Event,
    profile: &Profile,
    now: OffsetDateTime,
) -> Result<bool, WalkError> {
    Ok(
        event.payload["base_failed"]["branch"] == profile.base_branch
            && now - at(event)? < BASE_WAIT,
    )
}

/// Why no round and no issue starts now: less than a pause ago an outage ended a walk or a
/// round, whichever ended after it and however that went.
pub(crate) fn outage_pause(
    ledger: &Ledger,
    now: OffsetDateTime,
) -> Result<Option<String>, WalkError> {
    for kind in ["walk.stopped", "follow_up.round"] {
        for event in ledger.events(EventFilter::kind(kind))?.iter().rev() {
            if event.payload["unavailable"] != true || event.payload["retention_expired"] == true {
                continue;
            }
            if now - at(event)? < PAUSE {
                let run = event.payload["run"].as_str().unwrap_or("a run");
                let why = match event.payload["refused"] == true {
                    true => format!(
                        "the model provider refused the key or the account in {run}: please check both"
                    ),
                    false => format!("an outage ended {run}"),
                };
                return Ok(Some(format!(
                    "{why}; the next try is 30 minutes after {}",
                    event.occurred_at
                )));
            }
        }
    }
    Ok(None)
}

fn next(
    ledger: &Ledger,
    profile: &Profile,
    now: OffsetDateTime,
    current_base: impl FnOnce() -> Result<Base, WalkError>,
) -> Result<Next, WalkError> {
    if let Some(why) = outage_pause(ledger, now)? {
        return Ok(Next::Pause(why));
    }
    let attempts = attempts(ledger, profile)?;
    let mut blocked = Vec::new();
    for event in attempts.iter().filter_map(|a| a.ended.as_ref()) {
        if recent_base_failure(event, profile, now)? {
            blocked.push(event);
        }
    }
    if !blocked.is_empty() {
        let current = current_base()?;
        let failed = json!(current);
        if let Some(event) = blocked.iter().find(|e| e.payload["base_failed"] == failed) {
            return Ok(Next::WaitForBase {
                commit: current.commit,
                run: event.payload["run"].as_str().unwrap_or("a run").to_owned(),
            });
        }
    }

    let opened: Vec<String> = ledger
        .intents()?
        .into_iter()
        .filter(|i| i.kind == IntentKind::PrCreate && i.state == IntentState::Done)
        .filter_map(|i| i.issue)
        .collect();
    let again = attempts
        .into_iter()
        .filter(|a| {
            a.ended.as_ref().is_some_and(|e| {
                e.payload["unavailable"] == true || e.payload["base_failed"].is_object()
            }) && a.nth - a.uncounted < ATTEMPTS
                && !opened.contains(&a.issue)
        })
        .map(|a| a.number)
        .collect();
    Ok(Next::Take(again))
}

/// What the last recorded model attempt says about an interrupted run.
#[derive(PartialEq, Eq)]
pub(crate) enum Interruption {
    Paid,
    Outage,
    Refused,
    Expired,
}

impl Interruption {
    pub(crate) fn read(ledger: &Ledger, run: &str) -> Result<Self, WalkError> {
        let Some(event) = finished_attempt(ledger, run)? else {
            return Ok(Self::Outage);
        };
        let payload = event.payload;
        Ok(match () {
            _ if payload["unavailable"] != true => Self::Paid,
            _ if payload["outcome"] == "retention_expired" => Self::Expired,
            _ if payload["refused"] == true => Self::Refused,
            _ => Self::Outage,
        })
    }

    pub(crate) fn unavailable(&self) -> bool {
        *self != Self::Paid
    }

    pub(crate) fn refused(&self) -> bool {
        matches!(self, Self::Refused | Self::Expired)
    }
}

/// Ends the walks an earlier process died in: their containers and dependency trees go, and
/// the ledger says whether the model had already done its work. If it had, only the owner
/// starts the issue again. The ledger has one writer, so no walk that still runs can be among
/// them.
fn end_dead_walks(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
) -> Result<(), WalkError> {
    for attempt in attempts(ledger, profile)? {
        if attempt.ended.is_some() {
            continue;
        }
        let branch = branch_of(attempt.number, attempt.nth);
        let run = branch.trim_start_matches("factory/");
        end_dead_run(cfg, run)?;
        let interruption = Interruption::read(ledger, run)?;
        let result = match interruption {
            Interruption::Paid => "the factory stopped after the model had worked",
            Interruption::Outage => "the factory stopped during the walk",
            Interruption::Refused => "the model provider refused the key or the account",
            Interruption::Expired => "the retention agreement expired during the walk",
        };
        eprintln!("factory: {run}: {result}");
        stopped(ledger, policy, &attempt.issue, run, result, interruption)?;
    }
    Ok(())
}

/// Ends the containers of a run whose process died, and removes its dependency trees.
pub(crate) fn end_dead_run(cfg: &Config, run: &str) -> Result<(), WalkError> {
    let dir = cfg.run_dir.join(run);
    if dir.is_dir() {
        sandbox::end_run(run, &dir).map_err(|e| WalkError::Step(e.to_string()))?;
        if let Err(e) = sandbox::tidy(run, &cfg.image, &dir) {
            eprintln!("factory: could not tidy {}: {e}", dir.display());
        }
    }
    Ok(())
}

fn stopped(
    ledger: &mut Ledger,
    policy: &Policy,
    issue: &str,
    run: &str,
    result: &str,
    interruption: Interruption,
) -> Result<(), WalkError> {
    let mut event = NewEvent::new(
        "walk.stopped",
        Actor::system("runner"),
        json!({
            "run": run, "result": result, "unavailable": interruption.unavailable(),
            "refused": interruption.refused(), "retention_expired": interruption == Interruption::Expired,
        }),
    );
    event.issue = Some(issue.to_owned());
    event.policy_version = policy.version_label();
    ledger.append(vec![event])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walk::failed_before_the_build;

    fn next(ledger: &Ledger, profile: &Profile, now: OffsetDateTime) -> Result<Next, WalkError> {
        super::next(ledger, profile, now, || panic!("no failed base to look up"))
    }

    #[test]
    fn a_failed_base_waits_for_a_new_one_or_six_hours_and_uses_no_tries() {
        let (_dir, mut ledger, policy, profile) = world();
        let base = |commit: &str, image: &str| crate::walk::Base {
            branch: profile.base_branch.clone(),
            commit: commit.into(),
            image: image.into(),
        };
        let failed = base("abc", "image-a");
        for n in 1..=ATTEMPTS + 1 {
            let (kind, run) = if n == 1 {
                (intake::CREATED, "issue-7".into())
            } else {
                (intake::RETRIED, format!("issue-7-{n}"))
            };
            taken(&mut ledger, kind, 7);
            let mut event = NewEvent::new(
                "walk.stopped",
                Actor::system("walk"),
                json!({ "run": run, "base_failed": failed, "result": "base test failed" }),
            );
            event.issue = Some(issue(7));
            ledger.append(vec![event]).unwrap();
        }
        let now = OffsetDateTime::now_utc();
        let waits = Next::WaitForBase {
            commit: "abc".into(),
            run: "issue-7-4".into(),
        };
        for when in [now, now + Duration::hours(1)] {
            assert_eq!(
                super::next(&ledger, &profile, when, || Ok(failed.clone())).unwrap(),
                waits
            );
        }
        // A test may have failed by chance, or the host was slow: the same base is tried again.
        let expired = now + Duration::hours(6) + Duration::minutes(1);
        assert_eq!(
            next(&ledger, &profile, expired).unwrap(),
            Next::Take(vec![7])
        );
        for changed in [base("def", "image-a"), base("abc", "image-b")] {
            assert_eq!(
                super::next(&ledger, &profile, now, || Ok(changed)).unwrap(),
                Next::Take(vec![7])
            );
        }
        taken(&mut ledger, intake::RETRIED, 7);
        stopped(
            &mut ledger,
            &policy,
            &issue(7),
            "issue-7-next",
            "no disk",
            Interruption::Outage,
        )
        .unwrap();
        assert_eq!(
            next(&ledger, &profile, now + Duration::minutes(31)).unwrap(),
            Next::Take(vec![7])
        );
    }

    /// Main moved before the six hours were over, and the new commit is broken too. The wait
    /// is then for that one, and the first one, back again after a revert, is checked again.
    #[test]
    fn a_moved_base_that_fails_too_is_waited_for_in_its_place() {
        let (_dir, mut ledger, _, profile) = world();
        let base = |commit: &str| crate::walk::Base {
            branch: profile.base_branch.clone(),
            commit: commit.into(),
            image: "image-a".into(),
        };
        let now = OffsetDateTime::now_utc();
        for (kind, run, commit) in [
            (intake::CREATED, "issue-7", "abc"),
            (intake::RETRIED, "issue-7-2", "def"),
        ] {
            let on = |tip: &str| super::next(&ledger, &profile, now, || Ok(base(tip))).unwrap();
            if kind == intake::RETRIED {
                assert_eq!(on(commit), Next::Take(vec![7]));
            }
            taken(&mut ledger, kind, 7);
            let mut event = NewEvent::new(
                "walk.stopped",
                Actor::system("walk"),
                json!({ "run": run, "base_failed": base(commit), "unavailable": false }),
            );
            event.issue = Some(issue(7));
            ledger.append(vec![event]).unwrap();
        }
        let on = |tip: &str| super::next(&ledger, &profile, now, || Ok(base(tip))).unwrap();
        let waits = Next::WaitForBase {
            commit: "def".into(),
            run: "issue-7-2".into(),
        };
        assert_eq!(on("def"), waits);
        assert_eq!(on("abc"), Next::Take(vec![7]));
    }

    fn world() -> (tempfile::TempDir, Ledger, Policy, Profile) {
        let dir = tempfile::tempdir().unwrap();
        let (ledger, _) =
            Ledger::init_with_owner(&dir.path().join("ledger.db"), "luandro").unwrap();
        let policy = Policy::parse(include_str!("../../../policy/factory.toml")).unwrap();
        let profile =
            Profile::parse(include_str!("../../../targets/guia-la/profile.toml")).unwrap();
        (dir, ledger, policy, profile)
    }

    fn issue(number: u64) -> String {
        format!("github:luandro/guia-la#{number}")
    }

    fn taken(ledger: &mut Ledger, kind: &str, number: u64) {
        let payload = json!({ "repo": "luandro/guia-la", "external_ref": number });
        let mut event = NewEvent::new(kind, Actor::system("intake"), payload);
        event.issue = Some(issue(number));
        ledger.append(vec![event]).unwrap();
    }

    #[test]
    fn only_an_outage_is_tried_again_after_a_pause_and_twice_at_most() {
        let (_dir, mut ledger, policy, profile) = world();
        let now = OffsetDateTime::now_utc();
        let later = now + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, now).unwrap(), Next::Take(vec![]));

        taken(&mut ledger, intake::CREATED, 6);
        stopped(
            &mut ledger,
            &policy,
            &issue(6),
            "issue-6",
            "Rejected",
            Interruption::Paid,
        )
        .unwrap();
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![]));

        taken(&mut ledger, intake::CREATED, 7);
        for nth in 1..=ATTEMPTS {
            stopped(
                &mut ledger,
                &policy,
                &issue(7),
                "issue-7",
                "no disk",
                Interruption::Outage,
            )
            .unwrap();
            // Also after the last try: a new issue would run into the same outage.
            assert!(matches!(
                next(&ledger, &profile, now).unwrap(),
                Next::Pause(_)
            ));
            if nth == ATTEMPTS {
                break;
            }
            assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![7]));
            taken(&mut ledger, intake::RETRIED, 7);
        }
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![]));
    }

    #[test]
    fn an_outage_in_a_round_pauses_the_issues_too() {
        let (_dir, mut ledger, _, profile) = world();
        let now = OffsetDateTime::now_utc();
        // A round of another pull request that ends well does not hide it.
        for (run, unavailable) in [("issue-7-r1", true), ("issue-8-r1", false)] {
            let payload = json!({ "run": run, "started": true, "unavailable": unavailable });
            let event = NewEvent::new("follow_up.round", Actor::system("follow-up"), payload);
            ledger.append(vec![event]).unwrap();
        }
        assert!(matches!(
            next(&ledger, &profile, now).unwrap(),
            Next::Pause(_)
        ));
        let later = now + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![]));
    }

    /// A refused key is the owner's to mend. However long that takes, the issue is still there.
    #[test]
    fn a_refused_key_pauses_and_uses_no_attempt_up() {
        let (_dir, mut ledger, policy, profile) = world();
        let now = OffsetDateTime::now_utc();
        taken(&mut ledger, intake::CREATED, 7);
        for _ in 0..=ATTEMPTS {
            let payload = json!({ "run": "issue-7", "unavailable": true, "refused": true });
            let mut event = NewEvent::new("walk.stopped", Actor::system("walk"), payload);
            event.issue = Some(issue(7));
            ledger.append(vec![event]).unwrap();
            let Next::Pause(why) = next(&ledger, &profile, now).unwrap() else {
                panic!("no pause")
            };
            assert!(why.contains("refused the key"), "{why}");
            let later = now + Duration::minutes(31);
            assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![7]));
            taken(&mut ledger, intake::RETRIED, 7);
        }
        // The outages count as before.
        for _ in 2..=ATTEMPTS {
            stopped(
                &mut ledger,
                &policy,
                &issue(7),
                "issue-7",
                "no disk",
                Interruption::Outage,
            )
            .unwrap();
            taken(&mut ledger, intake::RETRIED, 7);
        }
        stopped(
            &mut ledger,
            &policy,
            &issue(7),
            "issue-7",
            "no disk",
            Interruption::Outage,
        )
        .unwrap();
        let later = now + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![]));
    }

    /// The agreement ended before the model worked. That is no outage: once the date is renewed
    /// the issue starts again at once, however often it was cut off.
    #[test]
    fn a_walk_cut_off_at_midnight_neither_pauses_nor_uses_an_attempt_up() {
        let (_dir, mut ledger, _, profile) = world();
        let now = OffsetDateTime::now_utc();
        taken(&mut ledger, intake::CREATED, 7);
        for _ in 0..=ATTEMPTS {
            let payload = json!({
                "run": "issue-7", "unavailable": true, "refused": true, "retention_expired": true,
            });
            let mut event = NewEvent::new("walk.stopped", Actor::system("walk"), payload);
            event.issue = Some(issue(7));
            ledger.append(vec![event]).unwrap();
            assert_eq!(next(&ledger, &profile, now).unwrap(), Next::Take(vec![7]));
            taken(&mut ledger, intake::RETRIED, 7);
        }
    }

    /// An issue that waits for its owner hides neither the pause nor the retry of another.
    #[test]
    fn every_issue_an_outage_ended_is_looked_at() {
        let (_dir, mut ledger, policy, profile) = world();
        let now = OffsetDateTime::now_utc();
        for number in [7, 8] {
            taken(&mut ledger, intake::CREATED, number);
            stopped(
                &mut ledger,
                &policy,
                &issue(number),
                "run",
                "no disk",
                Interruption::Outage,
            )
            .unwrap();
        }
        let paused = next(&ledger, &profile, now).unwrap();
        assert!(matches!(paused, Next::Pause(_)));
        let later = now + Duration::minutes(31);
        assert_eq!(
            next(&ledger, &profile, later).unwrap(),
            Next::Take(vec![7, 8])
        );
    }

    /// After the model worked, a failed step may be the change's own doing.
    #[test]
    fn a_step_that_failed_after_the_build_is_no_outage() {
        let (_dir, mut ledger, _, _) = world();
        let error = WalkError::Step("verify candidate: timed out".into());
        assert!(failed_before_the_build(&ledger, "issue-7", &error).unwrap());
        let payload = json!({ "run": "issue-7" });
        let event = NewEvent::new("attempt.finished", Actor::model("m"), payload);
        ledger.append(vec![event]).unwrap();
        assert!(!failed_before_the_build(&ledger, "issue-7", &error).unwrap());
        assert!(failed_before_the_build(&ledger, "issue-7-2", &error).unwrap());
    }

    #[test]
    fn only_a_fixed_model_works_unattended() {
        let (_dir, _, policy, _) = world();
        let free = policy.builder(policy::Builder::Default).unwrap();
        assert!(free.source.is_some() && needs_a_person(free).is_some());
        let strong = policy.builder(policy::Builder::Strong).unwrap();
        assert_eq!(needs_a_person(strong), None);
    }

    #[test]
    fn a_walk_the_factory_died_in_ends_as_an_outage() {
        let (dir, mut ledger, policy, profile) = world();
        taken(&mut ledger, intake::CREATED, 7);
        let attempt = &attempts(&ledger, &profile).unwrap()[0];
        assert!(attempt.ended.is_none());
        let cfg = Config::for_tests(dir.path());
        end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
        end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
        let ends = ledger.events(EventFilter::kind("walk.stopped")).unwrap();
        assert_eq!(ends.len(), 1);
        let later = OffsetDateTime::now_utc() + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![7]));
    }

    /// The model's work is paid for: only the owner starts such an issue again.
    #[test]
    fn a_walk_the_factory_died_in_after_the_build_waits_for_the_owner() {
        let (dir, mut ledger, policy, profile) = world();
        taken(&mut ledger, intake::CREATED, 7);
        let payload = json!({ "run": "issue-7" });
        let event = NewEvent::new("attempt.finished", Actor::model("m"), payload);
        ledger.append(vec![event]).unwrap();
        let cfg = Config::for_tests(dir.path());
        end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
        let ends = ledger.events(EventFilter::kind("walk.stopped")).unwrap();
        assert_eq!(
            (ends.len(), &ends[0].payload["unavailable"]),
            (1, &json!(false))
        );
        let now = OffsetDateTime::now_utc();
        assert_eq!(next(&ledger, &profile, now).unwrap(), Next::Take(vec![]));
    }

    /// The provider was down or refused the key: the build ended without any work of the model.
    #[test]
    fn a_walk_the_factory_died_in_after_a_build_without_an_answer_is_tried_again() {
        let (dir, mut ledger, policy, profile) = world();
        taken(&mut ledger, intake::CREATED, 7);
        let payload = json!({ "run": "issue-7", "unavailable": true });
        let event = NewEvent::new("attempt.finished", Actor::model("m"), payload);
        ledger.append(vec![event]).unwrap();
        let cfg = Config::for_tests(dir.path());
        end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
        let now = OffsetDateTime::now_utc();
        assert!(matches!(
            next(&ledger, &profile, now).unwrap(),
            Next::Pause(_)
        ));
        let later = now + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![7]));
    }

    #[test]
    fn a_crash_after_a_refusal_preserves_the_pause_and_retry_limit() {
        let (dir, mut ledger, policy, profile) = world();
        let cfg = Config::for_tests(dir.path());
        for nth in 1..=ATTEMPTS {
            let kind = if nth == 1 {
                intake::CREATED
            } else {
                intake::RETRIED
            };
            taken(&mut ledger, kind, 7);
            let branch = branch_of(7, nth);
            let run = branch.trim_start_matches("factory/");
            let payload = json!({ "run": run, "unavailable": true, "refused": true });
            let event = NewEvent::new("attempt.finished", Actor::model("m"), payload);
            ledger.append(vec![event]).unwrap();
            end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
        }
        let now = OffsetDateTime::now_utc();
        let why = outage_pause(&ledger, now).unwrap().unwrap();
        assert!(why.contains("refused the key"), "{why}");
        let later = now + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![7]));
    }

    /// It died after its pull request was open, or in a `--retry` after a closed one.
    #[test]
    fn a_dead_walk_of_an_issue_with_a_pull_request_is_ended_too() {
        struct Took;
        impl ledger::Destination for Took {
            fn check(&self, _: &ledger::EffectIntent) -> ledger::Check {
                ledger::Check::Found("12".into())
            }
            fn send(&self, _: &ledger::EffectIntent) -> ledger::Sent {
                let destination_ref = Some("12".into());
                ledger::Sent::Applied { destination_ref }
            }
        }
        let (dir, mut ledger, policy, profile) = world();
        taken(&mut ledger, intake::CREATED, 7);
        let intent = ledger
            .plan_intent(ledger::NewIntent {
                operation_id: "pr_create:luandro/guia-la:factory/issue-7:abc".into(),
                kind: IntentKind::PrCreate,
                bindings: ledger::Bindings {
                    candidate_commit: "abc".into(),
                    base_commit: "def".into(),
                    spec_hash: "h".into(),
                    policy_version: "2".into(),
                    grant: String::new(),
                },
                preconditions: ledger::Preconditions::none(),
                retry_of: None,
                issue: Some(issue(7)),
                task: None,
                actor: Actor::rule("SK1"),
            })
            .unwrap();
        ledger
            .send(intent.effect_id, &Took, |_| ledger::Recheck::Passed {
                rule: "x".into(),
            })
            .unwrap();
        let cfg = Config::for_tests(dir.path());
        for ended in 1..=2 {
            end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
            end_dead_walks(&mut ledger, &policy, &profile, &cfg).unwrap();
            let ends = ledger.events(EventFilter::kind("walk.stopped")).unwrap();
            assert_eq!(ends.len(), ended);
            taken(&mut ledger, intake::RETRIED, 7);
        }
        // The runner itself still leaves an issue alone that has a pull request.
        let later = OffsetDateTime::now_utc() + Duration::minutes(31);
        assert_eq!(next(&ledger, &profile, later).unwrap(), Next::Take(vec![]));
    }
}
