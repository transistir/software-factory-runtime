//! Which free model the default builder uses, when the policy names a source for it
//! (`[build.source]`).
//!
//! [`Selection`] gathers the facts: the issue's labels, the source's report, the provider's
//! own price list and the smoke runs in the ledger. [`select`] is a pure function of those
//! facts and says what to do next: build with a model, smoke one, or wait. The facts of the
//! last step are the decision's snapshot, so a replay reads neither the report nor the
//! policy.
//!
//! The report only proposes. A model is used when the provider lists it at a price of zero
//! and it passed the factory's own smoke run; the paid builder is never a fallback.

use std::cmp::Reverse;

use broker::server::Upstream;
use ledger::{Ledger, Verdict};
use policy::role::Role;
use policy::{Build, Policy, Source};
use runtime::evaluation::{self, Entry, SMOKE_FINISHED};
use runtime::intake::{self, RawIssue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::provider::provider;
use crate::smoke::Smoked;
use crate::source::{self, Lane, Listed, Provenance, Report, Score, State, storable};
use crate::walk::{Config, WalkError, decide};

/// The stage's name in a snapshot, and the id of the rule that decides it.
pub const STAGE: &str = "select_builder";
/// How long an observation shows that a model answers, in seconds (spec part 13).
const LIVE: i64 = 30 * 60;
/// How far a report's clock may be ahead of the factory's, in seconds.
const SKEW: i64 = 5 * 60;
/// The oldest catalogue a report may be built from, in seconds.
const CATALOGUE_AGE: i64 = 48 * 60 * 60;

/// How the newest smoke run of a candidate's exact entry ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeRun {
    pub finished: i64,
    pub passed: bool,
}

/// One model that may build. The pinned one is the policy's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub model: String,
    pub pinned: bool,
    /// What the report says about it, if anything.
    pub listed: Option<Listed>,
    /// The build the provider's list says the id points at, for a model whose price is zero.
    pub canonical_model: Option<String>,
    /// Why the provider's list rules it out.
    pub refused: Option<String>,
    pub smoke: Option<SmokeRun>,
}

/// Everything the choice depends on. Times are Unix seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub stage: String,
    pub issue: Option<String>,
    /// Whether the issue has a security label; `None` when its labels could not be read.
    pub security: Option<bool>,
    /// Whether the issue was closed, lost its label or was edited since it was found.
    pub issue_changed: bool,
    pub data_class: String,
    pub settings: Source,
    /// The entry of the pinned model. A candidate differs from it in the model only.
    pub entry: Value,
    /// When the report was read.
    pub started: i64,
    pub now: i64,
    pub report: Report,
    pub prices_read: bool,
    pub candidates: Vec<Candidate>,
    /// The models smoked in this selection.
    pub tried: Vec<String>,
    pub allowance_left: bool,
    /// The status with which the provider refused the account in one of those runs.
    pub denied: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Use(String),
    Smoke(String),
    /// Nothing can build now; the code says why.
    Wait(&'static str),
}

/// A wait's code in words, for the person who started the run.
fn explain(code: &str) -> &'static str {
    match code {
        "security_label" => "the issue has a security label, which no free model may see",
        "labels_unreadable" => "the issue's labels could not be read in full",
        "issue_changed" => "the issue was closed, edited or lost its label during the selection",
        "data_class" => "free models get public repositories only",
        "price_list_unreadable" => {
            "the provider's price list could not be read, so no price is known"
        }
        "provider_denied" => "the provider refused the account or its key",
        "allowance_used" => "today's evaluation allowance is used up (UTC)",
        "max_candidates" => "as many candidates as the policy allows were smoked",
        _ => "no free model passed every check",
    }
}

/// Why the report as a whole cannot be used.
fn report_problem(f: &Facts) -> Option<&str> {
    if let Some(problem) = &f.report.problem {
        return Some(problem);
    }
    let (Some(generated), Some(catalogue)) = (f.report.generated, f.report.catalogue_generated)
    else {
        return Some("malformed");
    };
    let age = |at: i64| f.started.saturating_sub(at);
    if age(generated) < -SKEW || age(catalogue) < -SKEW {
        Some("from_the_future")
    } else if age(generated) > i64::from(f.settings.max_age_minutes) * 60
        || age(catalogue) > CATALOGUE_AGE
    {
        Some("stale")
    } else {
        None
    }
}

/// Why the report rules a model out.
fn unfit(listed: &Listed, min_coding: u32) -> Option<&'static str> {
    if !listed.agent_ready {
        return Some("not_agent_ready");
    }
    if !listed.attested {
        return Some("not_attested");
    }
    match listed.state {
        State::Gone => return Some("state_gone"),
        State::Auth => return Some("state_auth"),
        State::Unsupported => return Some("state_unsupported"),
        State::Ok | State::Quota | State::Transient | State::Unprobed | State::Other => {}
    }
    if listed.lane == Lane::Ranked {
        return None;
    }
    match (listed.coding, listed.specialized_source) {
        (Score::Missing, _) => Some("coding_missing"),
        (Score::Malformed, _) => Some("coding_malformed"),
        (_, Provenance::Missing) => Some("coding_source_missing"),
        (_, Provenance::Unknown) => Some("coding_source_unknown"),
        (Score::Thousandths(coding), Provenance::LlmStats) => {
            (coding < i64::from(min_coding) * 1000).then_some("below_floor")
        }
    }
}

/// How a candidate stands: ready to build, in need of a smoke run, or out for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Standing {
    Ready,
    NeedsSmoke,
    SmokeFailed,
}

/// The newest observation decides, the factory's own smoke run or the source's probe, and
/// only a success of the last half hour lets a build start. An observation from the future
/// says nothing. Without a passed smoke run of the exact entry no probe is enough.
fn standing(f: &Facts, c: &Candidate, listed: Option<&Listed>) -> Standing {
    let smoke = c.smoke.filter(|s| s.finished <= f.now);
    let recent = |at: i64| f.now - at <= LIVE;
    if smoke.is_some_and(|s| !s.passed && recent(s.finished)) {
        return Standing::SmokeFailed;
    }
    let probe = listed.and_then(|l| Some((l.last_probed?, l.state == State::Ok)));
    let newest = smoke
        .map(|s| (s.finished, s.passed))
        .into_iter()
        .chain(probe.filter(|(at, _)| *at <= f.now))
        .min_by_key(|(at, ok)| (Reverse(*at), *ok));
    let passed = smoke.is_some_and(|s| s.passed);
    if passed && newest.is_some_and(|(at, ok)| ok && recent(at)) {
        Standing::Ready
    } else if f.tried.contains(&c.model) {
        Standing::SmokeFailed
    } else {
        Standing::NeedsSmoke
    }
}

/// What to do next, and the complete result: the choice, the candidates in order and the
/// rejected ones with the code of the reason.
pub fn select(f: &Facts) -> (Action, Value) {
    let problem = report_problem(f);
    let done = |action: Action, ordered: &[(&str, Standing)], rejected: &[(&str, &str)]| {
        let (what, model, reason) = match &action {
            Action::Use(model) => ("select", Some(model), None),
            Action::Smoke(model) => ("smoke", Some(model), None),
            Action::Wait(reason) => ("wait", None, Some(*reason)),
        };
        let pairs = |key: &str, all: &[(&str, Value)]| -> Vec<Value> {
            all.iter()
                .map(|(model, value)| json!({ "model": model, key: value }))
                .collect()
        };
        let ordered: Vec<_> = ordered.iter().map(|(m, s)| (*m, json!(s))).collect();
        let rejected: Vec<_> = rejected.iter().map(|(m, r)| (*m, json!(r))).collect();
        let result = json!({
            "action": what, "model": model, "reason": reason,
            "report": problem.unwrap_or("ok"), "skipped": f.report.skipped,
            "ordered": pairs("standing", &ordered), "rejected": pairs("reason", &rejected),
        });
        (action, result)
    };
    match f.security {
        Some(false) => {}
        Some(true) => return done(Action::Wait("security_label"), &[], &[]),
        None => return done(Action::Wait("labels_unreadable"), &[], &[]),
    }
    if f.issue_changed {
        return done(Action::Wait("issue_changed"), &[], &[]);
    }
    if f.data_class != "public" {
        return done(Action::Wait("data_class"), &[], &[]);
    }
    if !f.prices_read {
        return done(Action::Wait("price_list_unreadable"), &[], &[]);
    }

    let mut fit = Vec::new();
    let mut rejected = Vec::new();
    for c in &f.candidates {
        let listed = c.listed.as_ref().filter(|_| problem.is_none());
        // The report may move the pinned model up, never rule it out: it is the owner's.
        let unfit = match listed {
            Some(listed) => unfit(listed, f.settings.min_coding),
            None => Some("not_in_report"),
        };
        let reason = match &c.refused {
            Some(refused) => Some(refused.as_str()),
            None if c.canonical_model.is_none() => Some("unlisted"),
            None => unfit.filter(|_| !c.pinned),
        };
        match reason {
            Some(reason) => rejected.push((c.model.as_str(), reason)),
            None => fit.push((c, listed, unfit.is_none())),
        }
    }
    // Ranked models by score, then the pinned one, then the others by their coding score.
    fit.sort_by_cached_key(|(c, listed, fits)| {
        let none = (Score::Missing, Score::Missing, Score::Missing);
        let unhealthy = listed.is_none_or(|l| l.state != State::Ok);
        let (group, scores, smoked, last_ok) = match listed {
            Some(l) if *fits && l.lane == Lane::Ranked => {
                (0, (l.intelligence, l.coding, l.agentic), false, None)
            }
            _ if c.pinned => (1, none, false, None),
            Some(l) => (
                2,
                (l.coding, Score::Missing, Score::Missing),
                c.smoke.is_some_and(|s| s.passed && s.finished <= f.now),
                l.last_ok.filter(|at| *at <= f.now),
            ),
            None => (2, none, false, None),
        };
        (
            group,
            unhealthy,
            Reverse(scores),
            Reverse(smoked),
            Reverse(last_ok),
            c.model.clone(),
        )
    });
    let ordered: Vec<(&str, Standing)> = fit
        .iter()
        .map(|(c, listed, _)| (c.model.as_str(), standing(f, c, *listed)))
        .collect();

    let runs_left = f.tried.len() < f.settings.max_candidates as usize;
    let action = if f.denied.is_some() {
        Action::Wait("provider_denied")
    } else {
        ordered
            .iter()
            .find_map(|(model, standing)| match standing {
                Standing::Ready => Some(Action::Use((*model).to_owned())),
                Standing::NeedsSmoke if f.allowance_left && runs_left => {
                    Some(Action::Smoke((*model).to_owned()))
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                let waiting = ordered.iter().any(|(_, s)| *s == Standing::NeedsSmoke);
                Action::Wait(match (waiting, f.allowance_left) {
                    (false, _) => "no_candidate",
                    (true, false) => "allowance_used",
                    (true, true) => "max_candidates",
                })
            })
    };
    done(action, &ordered, &rejected)
}

/// The recorded decision: the action carries the hash of the complete result, so a replay
/// compares all of it, and the reason is that result, to read.
pub fn verdict(inputs: &Value) -> Verdict {
    let (action, reason) = match Facts::deserialize(inputs) {
        Ok(facts) => {
            let (action, result) = select(&facts);
            let action = match action {
                Action::Use(model) => format!("select:{model}"),
                Action::Smoke(model) => format!("smoke:{model}"),
                Action::Wait(_) => "wait".to_owned(),
            };
            (action, result.to_string())
        }
        Err(e) => ("wait".to_owned(), format!("unreadable facts: {e}")),
    };
    Verdict {
        rule_id: STAGE.into(),
        action: format!("{action}#{:x}", Sha256::digest(&reason)),
        reason,
    }
}

/// Whether the issue is security work; `None` when its labels could not be read in full.
pub(crate) fn security(issue: &RawIssue) -> Option<bool> {
    issue.all_labels.as_deref().map(is_security)
}

/// Whether one of the labels marks the issue as security work, alone or in a scope:
/// `security`, `security:x`, `type:security`.
fn is_security(labels: &[String]) -> bool {
    labels.iter().any(|label| {
        label
            .split([':', '/'])
            .any(|part| part.trim().eq_ignore_ascii_case("security"))
    })
}

/// How a candidate's smoke run ended, and the status with which the provider refused the
/// account or its key, if it did.
pub type SmokeEnd = Result<(Smoked, Option<u16>), WalkError>;

/// One selection: its facts, and what turns a candidate into a builder.
pub struct Selection {
    pub facts: Facts,
    build: Build,
    entry: Entry,
}

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

impl Selection {
    /// Gathers the facts for `issue`, or for a smoke run that belongs to none. Nothing
    /// outside is read when the issue or the repository already rules a free model out.
    #[allow(clippy::too_many_arguments)]
    pub fn gather(
        ledger: &Ledger,
        policy: &Policy,
        repo: &str,
        cfg: &Config,
        build: &Build,
        role: &Role,
        upstream: &dyn Upstream,
        issue: Option<&RawIssue>,
    ) -> Result<Self, WalkError> {
        let provider = provider(&build.route)?;
        let settings = build
            .source
            .clone()
            .ok_or_else(|| WalkError::Step("the policy names no source".into()))?;
        // It would be refused only after the smoke runs, with the whole decision.
        if !storable(&build.model) {
            return Err(WalkError::Step(
                "the policy's model id looks like a credential, so the ledger cannot hold it"
                    .into(),
            ));
        }
        let entry = crate::smoke::entry(cfg, build, role, upstream)?;
        let started = now();
        let mut selection = Self {
            facts: Facts {
                stage: STAGE.into(),
                issue: None,
                security: Some(false),
                issue_changed: false,
                // A repository the policy does not list is private, as at intake.
                data_class: policy
                    .repos
                    .get(repo)
                    .map_or("private", |r| r.data_class.as_str())
                    .to_owned(),
                settings,
                entry: entry.to_json(),
                started,
                now: started,
                report: Report::unusable("not_read"),
                prices_read: false,
                candidates: vec![],
                tried: vec![],
                allowance_left: true,
                denied: None,
            },
            build: build.clone(),
            entry,
        };
        if let Some(issue) = issue {
            selection.set_issue(issue);
        }
        let facts = &mut selection.facts;
        if facts.security != Some(false) || facts.data_class != "public" {
            return Ok(selection);
        }

        facts.report = source::read(cfg.free_models.as_deref(), &build.route, &provider);
        let mut models = std::mem::take(&mut facts.report.models);
        facts.candidates = vec![Candidate {
            model: build.model.clone(),
            pinned: true,
            listed: models.remove(&build.model),
            canonical_model: None,
            refused: None,
            smoke: None,
        }];
        facts
            .candidates
            .extend(models.into_iter().map(|(model, listed)| Candidate {
                model,
                pinned: false,
                listed: Some(listed),
                canonical_model: None,
                refused: None,
                smoke: None,
            }));
        if let Ok(prices) = provider.prices(upstream) {
            facts.prices_read = true;
            for c in &mut facts.candidates {
                let known = if provider.is_free_id(&c.model) {
                    prices.free_model(&c.model)
                } else {
                    Err("bad_id")
                };
                match known {
                    Ok(slug) if !is_plain_slug(slug) => c.refused = Some("bad_slug".into()),
                    Ok(slug) => c.canonical_model = Some(slug.to_owned()),
                    Err(why) => c.refused = Some(why.into()),
                }
            }
        }
        selection.refresh(ledger)?;
        Ok(selection)
    }

    /// Makes the selection one for `issue`, as it reads now.
    pub fn set_issue(&mut self, issue: &RawIssue) {
        self.facts.issue = Some(intake::dedupe_key(issue));
        self.facts.security = security(issue);
    }

    /// Reads the clock and the candidates' smoke runs again.
    fn refresh(&mut self, ledger: &Ledger) -> Result<(), WalkError> {
        let finished = ledger.events(ledger::EventFilter::kind(SMOKE_FINISHED))?;
        for i in 0..self.facts.candidates.len() {
            let (_, entry) = self.builder(&self.facts.candidates[i]);
            self.facts.candidates[i].smoke =
                evaluation::newest_smoke(&finished, &entry).and_then(|e| {
                    let at = OffsetDateTime::parse(&e.occurred_at, &Rfc3339).ok()?;
                    Some(SmokeRun {
                        finished: at.unix_timestamp(),
                        passed: e.payload["passed"] == json!(true),
                    })
                });
        }
        self.facts.now = now();
        Ok(())
    }

    fn builder(&self, c: &Candidate) -> (Build, Entry) {
        let build = Build {
            model: c.model.clone(),
            source: None,
            ..self.build.clone()
        };
        let entry = Entry {
            model: c.model.clone(),
            canonical_model: c.canonical_model.clone(),
            ..self.entry.clone()
        };
        (build, entry)
    }

    fn builder_of(&self, model: &str) -> Result<(Build, Entry), WalkError> {
        let found = self.facts.candidates.iter().find(|c| c.model == model);
        found
            .map(|c| self.builder(c))
            .ok_or_else(|| WalkError::Step(format!("{model} is not a candidate")))
    }

    /// Smokes candidates in order, each with `smoke`, until one can build or none is left
    /// to try.
    pub fn qualify(
        &mut self,
        ledger: &mut Ledger,
        smoke: &mut dyn FnMut(&mut Ledger, &Build, &Entry) -> SmokeEnd,
    ) -> Result<(), WalkError> {
        while let (Action::Smoke(model), _) = select(&self.facts) {
            let (build, entry) = self.builder_of(&model)?;
            match smoke(ledger, &build, &entry)? {
                (Smoked::Waiting(_), _) => self.facts.allowance_left = false,
                (Smoked::Passed, _) => self.facts.tried.push(model),
                (Smoked::Failed(_), denied) => {
                    self.facts.denied = denied;
                    self.facts.tried.push(model);
                }
            }
            self.refresh(ledger)?;
        }
        Ok(())
    }

    /// Records the decision with its facts. `Ok(Err(why))` means nothing can build now.
    pub fn conclude(
        &self,
        ledger: &mut Ledger,
        policy: &Policy,
    ) -> Result<Result<(Build, Entry), String>, WalkError> {
        let inputs = serde_json::to_value(&self.facts)
            .map_err(|e| WalkError::Step(format!("selection facts: {e}")))?;
        decide(ledger, policy, self.facts.issue.as_deref(), inputs)?;
        match select(&self.facts).0 {
            Action::Use(model) => self.builder_of(&model).map(Ok),
            Action::Wait(code) => Ok(Err(format!("{code}: {}", explain(code)))),
            Action::Smoke(model) => Err(WalkError::Step(format!("{model} was not smoked"))),
        }
    }
}

/// Whether a build's name from the provider's list can go into an entry and be shown.
fn is_plain_slug(slug: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._:/~-".contains(&b);
    slug.len() <= 200 && slug.bytes().all(plain) && storable(slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-23T21:40Z, a few minutes after the shared sample was written.
    const NOW: i64 = 1_798_062_000;
    const SAMPLE: &str = "tests/fixtures/free_models_junior_v2.json";

    /// A code, and the change to good facts that must give it.
    type Cases<T, const N: usize> = [(&'static str, fn(&mut T)); N];

    fn listed(lane: Lane, state: State) -> Listed {
        Listed {
            lane,
            intelligence: Score::Missing,
            coding: Score::Thousandths(30_000),
            agentic: Score::Missing,
            specialized_source: Provenance::LlmStats,
            agent_ready: true,
            state,
            last_probed: None,
            last_ok: None,
            attested: true,
        }
    }

    fn free(model: &str, listed: Option<Listed>) -> Candidate {
        Candidate {
            model: model.into(),
            pinned: false,
            listed,
            canonical_model: Some(format!("{model}-build")),
            refused: None,
            smoke: None,
        }
    }

    fn ranked(model: &str, scores: [i64; 3]) -> Candidate {
        let [intelligence, coding, agentic] = scores.map(Score::Thousandths);
        let listed = Listed {
            intelligence,
            coding,
            agentic,
            specialized_source: Provenance::Missing,
            ..listed(Lane::Ranked, State::Ok)
        };
        free(model, Some(listed))
    }

    fn unscored(model: &str) -> Candidate {
        free(model, Some(listed(Lane::Unscored, State::Ok)))
    }

    fn pinned() -> Candidate {
        Candidate {
            pinned: true,
            ..free("pinned", None)
        }
    }

    fn passed(at: i64) -> Option<SmokeRun> {
        Some(SmokeRun {
            finished: at,
            passed: true,
        })
    }

    fn failed(at: i64) -> Option<SmokeRun> {
        Some(SmokeRun {
            finished: at,
            passed: false,
        })
    }

    fn facts(candidates: Vec<Candidate>) -> Facts {
        Facts {
            stage: STAGE.into(),
            issue: None,
            security: Some(false),
            issue_changed: false,
            data_class: "public".into(),
            settings: Source {
                name: "free-models".into(),
                max_age_minutes: 120,
                max_candidates: 3,
                min_coding: 25,
            },
            entry: json!({}),
            started: NOW,
            now: NOW,
            report: Report {
                generated: Some(NOW - 60),
                catalogue_generated: Some(NOW - 3600),
                ..Report::default()
            },
            prices_read: true,
            candidates,
            tried: vec![],
            allowance_left: true,
            denied: None,
        }
    }

    fn ordered(f: &Facts) -> Vec<String> {
        let (_, result) = select(f);
        let models = result["ordered"].as_array().unwrap().iter();
        models
            .map(|c| c["model"].as_str().unwrap().to_owned())
            .collect()
    }

    fn reason(c: Candidate) -> Value {
        let (action, result) = select(&facts(vec![c]));
        assert_eq!(action, Action::Wait("no_candidate"));
        result["rejected"][0]["reason"].clone()
    }

    #[test]
    fn a_model_the_report_or_the_price_list_rules_out_says_why() {
        let of_listed: Cases<Listed, 11> = [
            ("not_agent_ready", |l| l.agent_ready = false),
            ("not_attested", |l| l.attested = false),
            ("state_gone", |l| l.state = State::Gone),
            ("state_auth", |l| l.state = State::Auth),
            ("state_unsupported", |l| l.state = State::Unsupported),
            ("coding_missing", |l| l.coding = Score::Missing),
            ("coding_malformed", |l| l.coding = Score::Malformed),
            ("below_floor", |l| l.coding = Score::Thousandths(24_999)),
            ("coding_source_missing", |l| {
                l.specialized_source = Provenance::Missing
            }),
            ("coding_source_unknown", |l| {
                l.specialized_source = Provenance::Unknown
            }),
            ("coding_missing", |l| {
                l.coding = Score::Missing;
                l.specialized_source = Provenance::Missing;
            }),
        ];
        for (code, change) in of_listed {
            let mut c = unscored("a");
            change(c.listed.as_mut().unwrap());
            assert_eq!(reason(c), code);
        }
        let of_list: Cases<Candidate, 2> = [
            ("not_free", |c| c.refused = Some("not_free".into())),
            ("unlisted", |c| c.canonical_model = None),
        ];
        for (code, change) in of_list {
            for mut c in [unscored("a"), ranked("a", [40_000; 3]), pinned()] {
                change(&mut c);
                assert_eq!(reason(c), code);
            }
        }
        // The floor itself is enough, and a ranked model needs no coding score.
        let mut at_floor = unscored("a");
        at_floor.listed.as_mut().unwrap().coding = Score::Thousandths(25_000);
        let mut no_coding = ranked("b", [40_000; 3]);
        no_coding.listed.as_mut().unwrap().coding = Score::Missing;
        assert_eq!(ordered(&facts(vec![at_floor, no_coding])), ["b", "a"]);
    }

    #[test]
    fn a_wait_before_any_candidate_says_why() {
        let ready = || {
            let mut c = ranked("a", [40_000; 3]);
            c.smoke = passed(NOW);
            facts(vec![c])
        };
        assert_eq!(select(&ready()).0, Action::Use("a".into()));
        let cases: Cases<Facts, 5> = [
            ("security_label", |f| f.security = Some(true)),
            ("labels_unreadable", |f| f.security = None),
            ("data_class", |f| f.data_class = "private".into()),
            ("price_list_unreadable", |f| f.prices_read = false),
            ("provider_denied", |f| f.denied = Some(402)),
        ];
        for (code, change) in cases {
            let mut f = ready();
            change(&mut f);
            assert_eq!(select(&f).0, Action::Wait(code));
            assert_ne!(explain(code), explain("no_candidate"), "{code}");
        }
    }

    #[test]
    fn ranked_then_pinned_then_by_coding_score() {
        let mut busy = ranked("r-busy", [90_000; 3]);
        busy.listed.as_mut().unwrap().state = State::Quota;
        let with = |name: &str, change: fn(&mut Candidate)| {
            let mut c = unscored(name);
            change(&mut c);
            c
        };
        let f = facts(vec![
            with("u-id-b", |_| {}),
            with("u-id-a", |_| {}),
            with("u-unprobed", |c| {
                let listed = c.listed.as_mut().unwrap();
                listed.state = State::Unprobed;
                listed.coding = Score::Thousandths(90_000);
            }),
            with("u-lately", |c| {
                c.listed.as_mut().unwrap().last_ok = Some(NOW - 60);
            }),
            with("u-future", |c| {
                c.listed.as_mut().unwrap().last_ok = Some(NOW + 60);
            }),
            with("u-smoked", |c| c.smoke = passed(NOW - 90_000)),
            with("u-coder", |c| {
                c.listed.as_mut().unwrap().coding = Score::Thousandths(30_001);
            }),
            pinned(),
            busy,
            ranked("r-id-b", [40_000, 30_000, 20_000]),
            ranked("r-id-a", [40_000, 30_000, 20_000]),
            ranked("r-agentic", [40_000, 30_000, 20_001]),
            ranked("r-coding", [40_000, 30_001, -3_500]),
            ranked("r-smart", [40_001, 0, 0]),
        ]);
        assert_eq!(
            ordered(&f),
            [
                "r-smart",
                "r-coding",
                "r-agentic",
                "r-id-a",
                "r-id-b",
                "r-busy",
                "pinned",
                "u-coder",
                "u-smoked",
                "u-lately",
                "u-future",
                "u-id-a",
                "u-id-b",
                "u-unprobed"
            ]
        );
    }

    /// The report may move the owner's model up when it ranks it, and never takes it away.
    #[test]
    fn the_pinned_model_needs_no_word_from_the_report() {
        let mut p = pinned();
        p.listed = Some(Listed {
            coding: Score::Missing,
            ..listed(Lane::Unscored, State::Gone)
        });
        let f = facts(vec![unscored("u"), p.clone(), ranked("r", [30_000; 3])]);
        assert_eq!(ordered(&f), ["r", "pinned", "u"]);
        p.listed = ranked("x", [40_000; 3]).listed;
        let f = facts(vec![p, ranked("r", [30_000; 3])]);
        assert_eq!(ordered(&f), ["pinned", "r"]);
    }

    #[test]
    fn a_report_that_is_too_old_or_from_the_future_leaves_the_pinned_model() {
        let cases: Cases<Report, 6> = [
            ("ok", |r| r.generated = Some(NOW - 120 * 60)),
            ("stale", |r| r.generated = Some(NOW - 120 * 60 - 1)),
            ("stale", |r| {
                r.catalogue_generated = Some(NOW - 48 * 3600 - 1)
            }),
            ("ok", |r| r.generated = Some(NOW + 300)),
            ("from_the_future", |r| r.generated = Some(NOW + 301)),
            ("from_the_future", |r| {
                r.catalogue_generated = Some(i64::MAX)
            }),
        ];
        for (code, change) in cases {
            let mut p = pinned();
            // An old smoke run and a fresh probe: ready only while the report is believed.
            p.smoke = passed(NOW - 7200);
            p.listed = Some(listed(Lane::Unscored, State::Ok));
            p.listed.as_mut().unwrap().last_probed = Some(NOW - 60);
            let mut f = facts(vec![p, ranked("r", [30_000; 3])]);
            change(&mut f.report);
            let (action, result) = select(&f);
            assert_eq!(result["report"], code);
            if code == "ok" {
                assert_eq!(ordered(&f), ["r", "pinned"]);
            } else {
                assert_eq!(ordered(&f), ["pinned"]);
                assert_eq!(action, Action::Smoke("pinned".into()));
                assert_eq!(result["rejected"][0]["reason"], "not_in_report");
            }
        }
        let mut f = facts(vec![pinned()]);
        f.report = Report::unusable("too_large");
        assert_eq!(select(&f).1["report"], "too_large");
        assert_eq!(select(&f).0, Action::Smoke("pinned".into()));
    }

    #[test]
    fn the_newest_observation_decides_whether_a_model_is_ready() {
        let half_hour = NOW - LIVE;
        let cases = [
            // (smoke, probe, standing)
            (None, None, Standing::NeedsSmoke),
            (None, Some((NOW, State::Ok)), Standing::NeedsSmoke),
            (passed(half_hour), None, Standing::Ready),
            (passed(half_hour - 1), None, Standing::NeedsSmoke),
            (
                passed(half_hour - 1),
                Some((half_hour, State::Ok)),
                Standing::Ready,
            ),
            (
                passed(NOW - 60),
                Some((NOW - 30, State::Quota)),
                Standing::NeedsSmoke,
            ),
            (
                passed(NOW - 30),
                Some((NOW - 60, State::Quota)),
                Standing::Ready,
            ),
            (
                passed(NOW - 60),
                Some((NOW - 60, State::Transient)),
                Standing::NeedsSmoke,
            ),
            (
                passed(NOW - 60),
                Some((NOW + 1, State::Quota)),
                Standing::Ready,
            ),
            (
                passed(NOW - 7200),
                Some((NOW + 1, State::Ok)),
                Standing::NeedsSmoke,
            ),
            (passed(NOW + 1), None, Standing::NeedsSmoke),
            (failed(half_hour), None, Standing::SmokeFailed),
            (failed(half_hour - 1), None, Standing::NeedsSmoke),
            (
                failed(half_hour - 1),
                Some((NOW, State::Ok)),
                Standing::NeedsSmoke,
            ),
            (failed(NOW + 1), None, Standing::NeedsSmoke),
        ];
        for (smoke, probe, expected) in cases {
            let mut c = unscored("a");
            c.smoke = smoke;
            let listed = c.listed.as_mut().unwrap();
            if let Some((at, state)) = probe {
                (listed.last_probed, listed.state) = (Some(at), state);
            }
            let found = standing(&facts(vec![]), &c, c.listed.as_ref());
            assert_eq!(found, expected, "{smoke:?} {probe:?}");
        }
    }

    #[test]
    fn a_used_up_allowance_or_candidate_limit_still_takes_a_ready_model() {
        let ready = || {
            let mut c = unscored("ready");
            c.smoke = passed(NOW);
            c
        };
        let first = || ranked("first", [40_000; 3]);
        let mut f = facts(vec![first(), ready()]);
        assert_eq!(select(&f).0, Action::Smoke("first".into()));
        f.allowance_left = false;
        assert_eq!(select(&f).0, Action::Use("ready".into()));
        f.candidates.pop();
        assert_eq!(select(&f).0, Action::Wait("allowance_used"));

        let mut f = facts(vec![first(), ready()]);
        f.tried = vec!["x".into(), "y".into(), "z".into()];
        assert_eq!(select(&f).0, Action::Use("ready".into()));
        f.candidates.pop();
        assert_eq!(select(&f).0, Action::Wait("max_candidates"));
    }

    #[test]
    fn a_security_label_counts_in_any_case_and_scope() {
        let security = |label: &str| is_security(&["bug".into(), label.into()]);
        for label in ["security", "Security", "SECURITY: high", "type:security"] {
            assert!(security(label), "{label}");
        }
        for label in ["insecurity", "security-docs", "factory:skeleton"] {
            assert!(!security(label), "{label}");
        }
    }

    #[test]
    fn a_name_from_the_list_goes_no_further_unless_it_is_plain() {
        assert!(is_plain_slug("z-ai/glm-5.3-20260805"));
        for bad in ["a b", "a\"b", "a\u{1b}[2J", "sk-abcdefghijklmnopqrst1"] {
            assert!(!is_plain_slug(bad), "{bad:?}");
        }
    }

    /// The shared sample, as the walk would read it that evening: Flint is the one unranked
    /// model measured above the floor, and it comes after the policy's own.
    #[test]
    fn the_shared_sample_leaves_the_pinned_model_and_flint() {
        let provider = provider("openrouter").unwrap();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(SAMPLE);
        let mut report = source::read(Some(&path), "openrouter", &provider);
        let models = std::mem::take(&mut report.models);
        let mut f = facts(
            models
                .into_iter()
                .map(|(model, listed)| Candidate {
                    pinned: model == "z-ai/glm-5.3:free",
                    ..free(&model, Some(listed))
                })
                .collect(),
        );
        f.report = report;
        let (action, result) = select(&f);
        assert_eq!(result["report"], "ok");
        assert_eq!(
            ordered(&f),
            ["z-ai/glm-5.3:free", "recursive/flint-v1.1:free"]
        );
        assert_eq!(action, Action::Smoke("z-ai/glm-5.3:free".into()));
        assert_eq!(
            result["rejected"],
            json!([
                { "model": "google/gemma-4-26b-a4b-it:free", "reason": "coding_missing" },
                { "model": "nvidia/nemotron-3-ultra-550b-a55b:free", "reason": "below_floor" },
                { "model": "nvidia/nemotron-3.5-lightning:free", "reason": "coding_missing" },
            ])
        );
        let pinned = f.candidates.iter_mut().find(|c| c.pinned).unwrap();
        pinned.refused = Some("not_free".into());
        let next = Action::Smoke("recursive/flint-v1.1:free".into());
        assert_eq!(select(&f).0, next);
    }

    /// The verdict comes from the stored snapshot alone, and its hash covers the result.
    #[test]
    fn the_verdict_survives_the_ledgers_bytes_and_changes_with_the_result() {
        let f = facts(vec![pinned(), ranked("r", [40_123; 3])]);
        let stored: Value = serde_json::from_str(&json!(f).to_string()).unwrap();
        assert_eq!(verdict(&stored), verdict(&json!(f)));
        let mut other = f.clone();
        other.candidates[0].refused = Some("not_free".into());
        assert_ne!(verdict(&json!(other)).action, verdict(&stored).action);
        assert!(
            verdict(&json!({ "stage": STAGE }))
                .action
                .starts_with("wait#")
        );
    }
}
