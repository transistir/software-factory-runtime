//! `factory follow-up`: one pass over the pull requests the factory opened (spec part 08).
//! Code decides what happens to each: wait, explain a red check, start a round, or ask the
//! owner. A model only runs inside a round, on findings [`heard`] and [`explain`] let through.
//!
//! Every step is in the ledger before the comment that tells of it, so a pass that dies is
//! picked up by the next one. Nothing here merges, closes or labels anything.

use std::collections::BTreeSet;
use std::path::PathBuf;

use adapters::pull::{MergeState, ReviewThread};
use effects::github::{PrComment, is_marked};
use ledger::{
    Actor, EffectIntent, Event, EventFilter, IntentKind, IntentState, Ledger, NewEvent, SendReport,
    event_kind,
};
use policy::profile::Profile;
use policy::{Policy, RetentionExpired, ReviewBots};
use runtime::follow_up::{Cause, Checks, Comment, Place, Red, explain, heard};
use runtime::intake;
use runtime::permit::{self, Proposal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};

use crate::follow_up::{Answer, Finding, Opened, Round, Verdict, bindings, not_open, round};
use crate::update::{self, Refused};
use crate::walk::{Config, Outside, WalkError, Walked, current_base, git, read_live, record_merge};

/// What the card adds when people who are not owners commented.
const OTHERS: &str =
    " Other people commented too. The factory did not act on that; please read it.";
/// What the owner reads when the open findings do not fit in one prompt.
const TOO_LONG: &str = "The factory stops here and leaves this to you. The issue and what is open on this pull request are too long together for one round of the builder, so nothing was changed. New comments start no round while that is so.";
/// The lines of a card about review threads.
const NO_THREADS: &str = "- No unresolved review threads.";
const THREADS: &str = "- **Unresolved review threads**";
const THREAD: &str = "  - [Thread ";
/// The most rounds one pull request gets; then the owner is asked.
const ROUNDS: usize = 2;
/// The most that are started: one that an outage ended does not count, but this is the end.
const TRIES: usize = ROUNDS + 2;
/// Review bots answer late: nothing is decided this soon after a push.
const SETTLE: Duration = Duration::minutes(20);
/// Checks that have not ended this long after a push are the owner's to look at.
const PATIENCE: Duration = Duration::hours(3);
/// How often a comment is posted that GitHub refused, for example because of its rate limit.
const POSTS: usize = 3;
/// That the head of a pull request was accepted as an update with the base branch.
const UPDATED: &str = "follow_up.updated";
/// What the factory decided about a pull request, and what it says there.
const OUTCOME: &str = "follow_up.outcome";
const OWNER_ASK: &str = "The factory stops here and leaves this to you. ";
/// How the question about a head the factory did not push starts.
const HOLDS: &str = "The branch holds ";
/// The most conversation comments of review bots a card links.
const BOT_COMMENTS: usize = 10;
const RED_UNCHANGED: &str = "A check is red, and the builder changed nothing for it.";
const ANSWERS_LOST: &str = "The factory was interrupted, and the answers to the findings are lost.";
const MISSING_ANSWERS: &str =
    "Some answers did not arrive. Please read the open findings yourself and decide what to do.";
const MISSING_FINDING_CHANGED: &str = "A finding whose answer was missing was edited or deleted. Please read the open findings yourself and decide what to do.";
const BASE_WITHDRAWAL: &str =
    "The factory withdraws its merge recommendation because the base check failed.";

#[path = "midwalk.rs"]
pub(crate) mod midwalk;

/// How a pull request stands after a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Followed {
    Merged,
    Closed,
    Waiting(String),
    /// Nothing is left for the factory; the owner reviews and merges.
    Ready,
    /// A round ended with an answer to every finding.
    Answered,
    /// The factory cannot go on without the owner, and why.
    AskedOwner(String),
    /// It asked before, and nothing changed since.
    WaitsForOwner,
    /// Something outside the pull request is in the way; the next pass tries again.
    Held(String),
}

/// A pull request the factory opened.
struct Pr {
    number: u64,
    branch: String,
    issue: String,
    /// The rule that decided it, and what it was opened with.
    opened: EffectIntent,
}

/// The rounds of a pull request that were started and have ended.
struct Rounds {
    started: usize,
    last: Option<Event>,
    /// Without those that something outside the change ended.
    counted: usize,
    /// Those the model provider refused. They count towards no limit.
    refused: usize,
}

#[derive(Default)]
struct Reviews {
    others: bool,
    /// What approved review bots wrote in the conversation: who, and which comment.
    bots: Vec<(String, u64)>,
    threads: Vec<ReviewThread>,
}

#[derive(Default)]
struct Answers {
    delivered: BTreeSet<String>,
    missing: BTreeSet<String>,
    later: u64,
    missing_since: Option<u64>,
}

/// What the card says besides what the ledger holds.
struct Card<'a> {
    changed: &'a [String],
    red: &'a [Red],
    reviews: &'a Reviews,
    /// The answers that reached GitHub, and how many of them noted something for later.
    delivered: (usize, u64),
    /// That the base branch moved, or nothing.
    moved: String,
    /// Whether GitHub's checks have yet to run with the base branch as it is now.
    stale: bool,
    /// The head, when the base branch was merged into the candidate since.
    updated: Option<&'a str>,
}

/// What a round was given, kept in a file until its outcome is in the ledger.
#[derive(Serialize, Deserialize)]
struct Given {
    commit: String,
    findings: Vec<Finding>,
    /// The comments among the findings, by key.
    keys: Vec<String>,
    /// Findings from bot reviews whose full text did not reach the builder.
    #[serde(default)]
    cut_review_keys: BTreeSet<String>,
    /// Whether a red check is among them. Only a green check shows that one is gone.
    red: bool,
}

/// How one pull request stands after a pass.
#[derive(Debug)]
pub struct Stands {
    pub number: u64,
    /// Or why it could not be followed.
    pub followed: Result<Followed, WalkError>,
    /// The factory's comments that did not reach the pull request. Every pass names them.
    pub undelivered: Vec<String>,
}

type RunRound<'a> = dyn FnMut(&mut Ledger, &Opened, &[Finding]) -> Result<Round, WalkError> + 'a;

/// One pass over every open pull request of the factory. One that cannot be read does not
/// stop the others.
pub fn follow_up(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
) -> Result<Vec<Stands>, WalkError> {
    pass(
        ledger,
        policy,
        profile,
        cfg,
        out,
        OffsetDateTime::now_utc(),
        &mut |ledger, opened, findings| round(ledger, policy, profile, cfg, out, opened, findings),
    )
}

fn pass(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    now: OffsetDateTime,
    run_round: &mut RunRound<'_>,
) -> Result<Vec<Stands>, WalkError> {
    crate::recovery::recover(ledger, policy, profile, cfg, out)?;
    let mut all = Vec::new();
    for pr in open_prs(ledger, profile)? {
        let one = One {
            policy,
            profile,
            cfg,
            out,
            now,
            pr: &pr,
            tell_only: false,
        };
        let followed = one.follow(ledger, run_round);
        all.push(Stands {
            number: pr.number,
            followed,
            undelivered: one.undelivered(ledger)?,
        });
    }
    Ok(all)
}

/// The pull requests the ledger does not know as merged. A closed one may be opened again.
fn open_prs(ledger: &Ledger, profile: &Profile) -> Result<Vec<Pr>, WalkError> {
    let merged: BTreeSet<String> = ledger
        .events(EventFilter::kind("merge.recorded"))?
        .iter()
        .filter(|e| e.payload["repo"] == profile.repo)
        .filter_map(|e| e.payload["pr"].as_str().map(str::to_owned))
        .collect();
    let mut prs = Vec::new();
    for intent in ledger.intents()? {
        if intent.kind != IntentKind::PrCreate || intent.state != IntentState::Done {
            continue;
        }
        let parts: Vec<&str> = intent.operation_id.split(':').collect();
        let [_, repo, branch, _] = parts[..] else {
            continue;
        };
        let number: Option<u64> = intent.destination_ref.as_ref().and_then(|n| n.parse().ok());
        let (Some(number), Some(issue)) = (number, intent.issue.clone()) else {
            continue;
        };
        if repo == profile.repo && !merged.contains(&number.to_string()) {
            prs.push(Pr {
                number,
                branch: branch.to_owned(),
                issue,
                opened: intent.clone(),
            });
        }
    }
    Ok(prs)
}

struct One<'a> {
    policy: &'a Policy,
    profile: &'a Profile,
    cfg: &'a Config,
    out: &'a Outside<'a>,
    now: OffsetDateTime,
    pr: &'a Pr,
    /// Inside a walk: see [`midwalk`].
    tell_only: bool,
}

impl One<'_> {
    fn follow(
        &self,
        ledger: &mut Ledger,
        run_round: &mut RunRound<'_>,
    ) -> Result<Followed, WalkError> {
        let (repo, pr) = (&self.profile.repo, self.pr);
        let read = |what: &str, e: String| WalkError::Step(format!("{what}: {e}"));
        let shown = adapters::pull::pull(self.out.issues, repo, pr.number)
            .map_err(|e| read("pull request", e))?;
        let used = self.rounds(ledger)?;
        let next = self.run(used.started + 1);
        // Only a pass ends a round, and it looks no more at a pull request recorded as merged.
        if self.tell_only && self.cfg.run_dir.join(&next).exists() {
            return Ok(midwalk::left());
        }
        if shown.merged || !shown.open {
            // No round follows that would end the one an earlier pass died in.
            crate::work::end_dead_run(self.cfg, &next)?;
        }
        if shown.merged {
            let number = pr.number.to_string();
            record_merge(ledger, self.policy, self.out.rest, repo, &pr.issue, &number)?;
            return Ok(Followed::Merged);
        }
        if !shown.open {
            return Ok(Followed::Closed);
        }
        let intents: Vec<EffectIntent> = ledger
            .intents()?
            .into_iter()
            .filter(|i| i.issue.as_deref() == Some(&pr.issue))
            .collect();
        if let Some(open) = intents
            .iter()
            .find(|i| matches!(i.state, IntentState::Sent | IntentState::Unknown))
        {
            return Ok(Followed::Held(format!(
                "GitHub could not be read to see whether {} happened",
                open.operation_id
            )));
        }

        // A pass can die after the round event but before recording its answers.
        if let Some(followed) = self.recover_answers(ledger, &used)? {
            return Ok(followed);
        }
        // A round an earlier pass died in ends first, with what it was given then.
        if self.cfg.run_dir.join(&next).exists() {
            let given = self.read_given(&next)?;
            return self.work(ledger, run_round, used.started + 1, given);
        }
        if let Some(held) = self.say(ledger, false)? {
            return Ok(held);
        }

        let push = format!("candidate_push:{repo}:{}:", pr.branch);
        let pushed = intents
            .iter()
            .rfind(|i| i.operation_id.starts_with(&push) && i.state == IntentState::Done)
            .ok_or_else(|| WalkError::Step(format!("{} was never pushed", pr.branch)))?;
        let candidate = pushed.bindings.candidate_commit.as_str();
        let mut age = self.now - self.pushed_at(ledger, pushed)?;
        if age < SETTLE {
            return Ok(Followed::Waiting("reviews may still come".into()));
        }
        // What the pull request holds, and the commits that are accepted as updates of the
        // candidate with the base branch, newest first.
        let head = shown.head.as_str();
        let mut updates = Vec::new();
        if head != candidate {
            match self.updates(ledger, candidate, head)? {
                Ok(commits) => updates = commits,
                Err(refused) => {
                    let mut why = head_changed(candidate, head);
                    if let Refused::Unread(unread) = refused {
                        why = format!("{why} {unread}");
                    }
                    return self.ask(ledger, candidate, &why);
                }
            }
            // Its checks and the reviews of it may still come.
            age = self.now - self.updated_at(ledger, candidate, head)?;
            if age < SETTLE {
                return Ok(Followed::Waiting("the branch was just updated".into()));
            }
        }

        let base = &pr.opened.bindings.base_commit;
        let checks = |commit: &str| {
            adapters::pull::checks(self.out.issues, repo, commit).map_err(|e| read("checks", e))
        };
        let answers = self.delivered_answers(ledger)?;
        let (comments, reviews, missing_gone) = self.comments(
            ledger,
            candidate,
            &updates,
            &answers.delivered,
            &answers.missing,
        )?;
        let seen = self.seen(ledger)?;
        let news = comments.iter().flat_map(keys).any(|k| !seen.contains(&k));
        if let Some(since) = answers.missing_since {
            if let Some(asked) = self.ask_for_missing_answers(
                ledger,
                candidate,
                since,
                "answers_missing",
                MISSING_ANSWERS,
            )? {
                return Ok(asked);
            }
            if !news {
                if missing_gone
                    && let Some(asked) = self.ask_for_missing_answers(
                        ledger,
                        candidate,
                        since,
                        "answers_missing_changed",
                        MISSING_FINDING_CHANGED,
                    )?
                {
                    return Ok(asked);
                }
                return Ok(Followed::WaitsForOwner);
            }
        }
        let changed = self.changed(ledger, base, candidate)?;
        let red = match explain(&self.profile.ci, &changed, &checks(head)?, &checks(base)?) {
            Checks::Done(red) => red,
            Checks::Waiting(names) if age < PATIENCE || self.runs_again(ledger, candidate)? => {
                return Ok(Followed::Waiting(format!("checks: {}", names.join(", "))));
            }
            // A check that never ends does not keep the owner from being heard.
            Checks::Waiting(_) if news => vec![],
            Checks::Waiting(names) => {
                let names: Vec<String> = names.iter().map(|n| code(n)).collect();
                let why = match names.is_empty() {
                    true => "No check has reported.".to_owned(),
                    false => format!("These checks have not ended: {}.", names.join(", ")),
                };
                return self.ask_about_checks(ledger, candidate, &why);
            }
        };
        let ours: Vec<&Red> = red
            .iter()
            .filter(|r| r.cause == Cause::ThisChange)
            .collect();
        // What a stopped round left open waits until somebody says something new.
        if !news && self.asked(ledger, candidate)? {
            return Ok(Followed::WaitsForOwner);
        }
        if comments.is_empty() && ours.is_empty() {
            return self.ready(
                ledger,
                candidate,
                &changed,
                &red,
                &reviews,
                (answers.delivered.len(), answers.later),
                head,
            );
        }
        // A round would build on a merge the factory never verified, and its push would
        // have to replace that merge.
        if !updates.is_empty() {
            return self.leave_updated(ledger, candidate, head, &comments, &ours, &reviews);
        }
        if used.counted >= ROUNDS || used.started - used.refused >= TRIES {
            let open = comments.len() + ours.len();
            let why = match used.counted >= ROUNDS {
                true => format!("{open} findings are open after {ROUNDS} follow-up rounds."),
                false => format!(
                    "{open} findings are open, and something outside this pull request ended {} rounds early.",
                    used.started - used.refused - used.counted
                ),
            };
            return self.ask(ledger, candidate, &why);
        }
        // Everything up to here calls no model, so it goes on after the last day.
        let build = crate::smoke::named(self.policy, self.cfg)?;
        if let Err(expired) = RetentionExpired::check(
            &build.route,
            build.zero_retention_through,
            self.now.to_offset(UtcOffset::UTC).date(),
        ) {
            return self.hold_for_retention(ledger, candidate, expired);
        }
        if let Some(why) = crate::work::outage_pause(ledger, self.now)? {
            return Ok(Followed::Held(why));
        }
        if self.waits_for_base(ledger, &next)? {
            let held =
                self.withdraw_advice(ledger, candidate, "base_hold", BASE_WITHDRAWAL, None)?;
            return Ok(
                held.unwrap_or_else(|| Followed::Waiting("waiting to retry the base suite".into()))
            );
        }
        if self.tell_only {
            return Ok(midwalk::left());
        }
        let mut findings: Vec<Finding> = ours.iter().map(|r| of_check(r)).collect();
        findings.extend(comments.iter().map(of_comment));
        let given = Given {
            commit: candidate.to_owned(),
            findings,
            keys: comments.iter().flat_map(keys).collect(),
            cut_review_keys: comments
                .iter()
                .filter(|c| c.review_excerpt_is_cut())
                .flat_map(keys)
                .collect(),
            red: !ours.is_empty(),
        };
        // Whole or not at all: the round starts only after the rename.
        let (path, text) = (self.given(&next), json!(given).to_string());
        let part = path.with_extension("part");
        std::fs::write(&part, text)
            .and_then(|()| std::fs::rename(&part, &path))
            .map_err(|e| read("what the round is given", e.to_string()))?;
        self.work(ledger, run_round, used.started + 1, given)
    }

    fn waits_for_base(&self, ledger: &Ledger, run: &str) -> Result<bool, WalkError> {
        let last = ledger
            .events(EventFilter::kind("follow_up.round"))?
            .into_iter()
            .rfind(|e| e.payload["run"] == run && e.payload["base_failed"].is_object());
        let Some(failed) = last else {
            return Ok(false);
        };
        if !crate::work::recent_base_failure(&failed, self.profile, self.now)? {
            return Ok(false);
        }
        let current = current_base(self.cfg, self.profile)?;
        Ok(failed.payload["base_tip"] == current.commit
            && failed.payload["base_failed"]["image"] == current.image)
    }

    fn recover_answers(
        &self,
        ledger: &mut Ledger,
        used: &Rounds,
    ) -> Result<Option<Followed>, WalkError> {
        let Some(round) = &used.last else {
            return Ok(None);
        };
        let ended = round.payload["result"].as_str().unwrap_or_default();
        let pushed = ended.strip_prefix("Pushed ");
        if pushed.is_none() && ended != "NothingToChange" {
            return Ok(None);
        }
        if self
            .outcomes(ledger)?
            .last()
            .is_some_and(|e| e.sequence > round.sequence)
        {
            return Ok(None);
        }
        let run = self.run(used.started);
        let given = self.read_given(&run)?;
        let run_dir = self.cfg.run_dir.join(run);
        let answers =
            crate::follow_up::answers(&run_dir.join(crate::walk::ANSWERS), given.findings.len())
                .unwrap_or_default();
        let result = match pushed {
            Some(commit) => Round::Pushed {
                commit: commit.into(),
                run_dir,
                answers,
            },
            None => Round::NothingToChange(answers),
        };
        self.finish(ledger, used.started, given, used, true, None, result)
            .map(Some)
    }

    /// Runs round `n`, or ends it when an earlier pass died in it, and says how it ended.
    fn work(
        &self,
        ledger: &mut Ledger,
        run_round: &mut RunRound<'_>,
        n: usize,
        given: Given,
    ) -> Result<Followed, WalkError> {
        let before = self.rounds(ledger)?;
        let opened = Opened {
            item: self.item(ledger)?,
            pr: self.pr.number,
            branch: self.pr.branch.clone(),
            commit: given.commit.clone(),
            base: self.pr.opened.bindings.base_commit.clone(),
            run_dir: self.holds(ledger, &given.commit)?,
            round: n,
        };
        let result = run_round(ledger, &opened, &given.findings);
        let used = self.rounds(ledger)?;
        // Whether the model did its work. Then whatever broke is no outage: another round would
        // pay for the same work again, so the owner is asked.
        let paid = used.counted > before.counted;
        let (result, retention) = match result {
            Err(WalkError::RetentionExpired(expired)) if !paid => {
                return self.hold_for_retention(ledger, &given.commit, expired);
            }
            Err(WalkError::RetentionExpired(expired)) => (
                Round::Stopped(Walked::Refused(expired.to_string())),
                Some(expired),
            ),
            Err(e) if paid => (Round::Stopped(Walked::BuildFailed(e.to_string())), None),
            result => (result?, None),
        };
        self.finish(ledger, n, given, &used, paid, retention, result)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        ledger: &mut Ledger,
        n: usize,
        given: Given,
        used: &Rounds,
        paid: bool,
        retention: Option<RetentionExpired>,
        result: Round,
    ) -> Result<Followed, WalkError> {
        if matches!(
            &result,
            Round::Pushed { answers, .. } | Round::NothingToChange(answers) if answers.is_empty()
        ) {
            let commit = match result {
                Round::Pushed { commit, .. } => commit,
                _ => given.commit,
            };
            self.record(ledger, "answers_lost", &commit, (&given.keys, &[], 0), None)?;
            let answers = self.delivered_answers(ledger)?;
            if let Some(since) = answers.missing_since
                && let Some(asked) = self.ask_for_missing_answers(
                    ledger,
                    &commit,
                    since,
                    "answers_missing",
                    MISSING_ANSWERS,
                )?
            {
                return Ok(asked);
            }
            return Ok(Followed::WaitsForOwner);
        }
        let of = format!("{} of at most {ROUNDS}", used.counted);
        // A stopped round answered nothing, so the next one gets its findings again.
        let answered_keys = match matches!(result, Round::Stopped(_)) {
            true => vec![],
            false => given
                .keys
                .iter()
                .filter(|key| !given.cut_review_keys.contains(*key))
                .cloned()
                .collect(),
        };
        let cut_review =
            "The factory shortened a bot review. Please read the full review on GitHub.";
        let review_note = if given.cut_review_keys.is_empty() {
            String::new()
        } else {
            format!("\n\n{cut_review}")
        };
        // For the card: these are true, and still to be done by somebody.
        let later = match &result {
            Round::Pushed { answers, .. } | Round::NothingToChange(answers) => {
                let later = |a: &&Answer| a.result == Verdict::Later;
                answers.iter().filter(later).count()
            }
            Round::Stopped(_) => 0,
        };
        let (commit, end, text, followed) = match result {
            Round::Pushed {
                commit, answers, ..
            } => {
                let text = format!(
                    "Follow-up round {of}: pushed {}, which passed the factory's verifier.\n\n{}{review_note}",
                    code(&commit),
                    answered(&given.findings, &answers)
                );
                (commit, "answered", text, Followed::Answered)
            }
            Round::Stopped(Walked::BaseFailed(base, why)) => {
                let held = self.withdraw_advice(
                    ledger,
                    &given.commit,
                    "base_hold",
                    BASE_WITHDRAWAL,
                    None,
                )?;
                return Ok(held.unwrap_or_else(|| {
                    Followed::Held(format!("base suite on {}: {why}", base.commit))
                }));
            }
            Round::NothingToChange(answers) => {
                let text = format!(
                    "Follow-up round {of}: nothing was changed.\n\n{}{review_note}",
                    answered(&given.findings, &answers)
                );
                if given.red {
                    let why = RED_UNCHANGED;
                    let text = format!("{text}\n{why} Please decide.");
                    let asked = Followed::AskedOwner(why.into());
                    (given.commit, "asked", text, asked)
                } else {
                    (given.commit, "answered", text, Followed::Answered)
                }
            }
            // The findings stay open, and the next pass tries again.
            Round::Stopped(Walked::Unavailable(why) | Walked::Refused(why)) if !paid => {
                return Ok(Followed::Held(why));
            }
            // It never started, because the findings are too long. That uses up no round, so it
            // is said once until the factory says something else about this candidate: each new
            // comment of a bot would otherwise bring the same words again, but a card must not
            // stay the last word. The findings are seen, and no pass tries them again by itself.
            Round::Stopped(Walked::Rejected(why)) if used.started < n => {
                let new = self
                    .last_saying(ledger, &given.commit)?
                    .is_none_or(|e| e.payload["say"]["text"] != TOO_LONG);
                let text = new.then(|| TOO_LONG.to_owned());
                self.record(ledger, "asked", &given.commit, (&given.keys, &[], 0), text)?;
                let followed = match new {
                    true => Followed::AskedOwner(why.to_string()),
                    false => Followed::WaitsForOwner,
                };
                return Ok(self.say(ledger, false)?.unwrap_or(followed));
            }
            // It never started, for a reason that is not in the findings.
            Round::Stopped(why) if used.started < n => {
                return Ok(Followed::Held(format!("{why:?}")));
            }
            Round::Stopped(why) => {
                // The pull request is public: what a tool or this host said stays in the
                // ledger and on the console.
                let (public, why) = match why {
                    Walked::Rejected(why) => {
                        let mut public = code(&why.public);
                        if why.has_detail() {
                            public.push_str(" (more in the factory's ledger)");
                        }
                        (public, why.to_string())
                    }
                    Walked::BuildFailed(why) => ("the build failed".into(), why),
                    Walked::EffectHeld(why) => ("the push was held back".into(), why),
                    Walked::Refused(why) if retention.is_some() => {
                        let public = match retention {
                            Some(RetentionExpired::Missing) => {
                                "no zero-retention agreement date is set"
                            }
                            _ => "the zero-retention agreement expired",
                        };
                        (public.into(), why)
                    }
                    other => ("the factory stopped it".into(), format!("{other:?}")),
                };
                let text = format!("Follow-up round {of} pushed nothing: {public}. Please decide.");
                (given.commit, "asked", text, Followed::AskedOwner(why))
            }
        };
        let (end, followed) = if end == "answered" && !given.cut_review_keys.is_empty() {
            ("asked", Followed::AskedOwner(cut_review.into()))
        } else {
            (end, followed)
        };
        self.record(
            ledger,
            end,
            &commit,
            (&given.keys, &answered_keys, later),
            Some(text),
        )?;
        Ok(self.say(ledger, false)?.unwrap_or(followed))
    }

    fn ask_for_missing_answers(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        since: u64,
        end: &str,
        text: &str,
    ) -> Result<Option<Followed>, WalkError> {
        if self
            .outcomes(ledger)?
            .iter()
            .any(|e| e.sequence > since && e.payload["end"] == end)
        {
            return Ok(None);
        }
        let card = format!("**Your decision is needed.** {text}");
        self.record(ledger, end, candidate, (&[], &[], 0), Some(card))?;
        Ok(Some(
            self.say(ledger, false)?
                .unwrap_or_else(|| Followed::AskedOwner(text.into())),
        ))
    }

    fn hold_for_retention(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        expired: RetentionExpired,
    ) -> Result<Followed, WalkError> {
        let why = expired.to_string();
        let held = self.withdraw_advice(
            ledger,
            candidate,
            "retention_hold",
            "The factory withdraws its merge recommendation because it cannot start another round.",
            Some(&why),
        )?;
        Ok(held.unwrap_or(Followed::Held(why)))
    }

    fn withdraw_advice(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        end: &str,
        text: &str,
        reason: Option<&str>,
    ) -> Result<Option<Followed>, WalkError> {
        let intents = ledger.intents()?;
        let last = self.last_delivered_card(ledger, candidate, &intents)?;
        if last.is_none_or(|e| e.payload["end"] != "ready") {
            return Ok(None);
        }
        // Retry the same operation if its card is still waiting to be sent.
        if self.sayings(ledger)?.last().is_none_or(|(e, newest)| {
            !newest
                || e.payload["candidate"] != candidate
                || e.payload["end"] != end
                || e.payload["say"]["text"] != text
        }) {
            self.record_with_reason(
                ledger,
                end,
                candidate,
                (&[], &[], 0),
                Some(text.to_owned()),
                reason,
            )?;
        }
        self.say(ledger, true)
    }

    /// Asks the owner, once per candidate.
    fn ask(&self, ledger: &mut Ledger, candidate: &str, why: &str) -> Result<Followed, WalkError> {
        if self.asked(ledger, candidate)? {
            return Ok(Followed::WaitsForOwner);
        }
        let say = format!("{OWNER_ASK}{why}");
        self.record(ledger, "asked", candidate, (&[], &[], 0), Some(say))?;
        let asked = Followed::AskedOwner(why.to_owned());
        Ok(self.say(ledger, false)?.unwrap_or(asked))
    }

    fn ask_about_checks(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        why: &str,
    ) -> Result<Followed, WalkError> {
        if self.asked(ledger, candidate)? {
            return Ok(Followed::WaitsForOwner);
        }
        if self
            .last(ledger, candidate)?
            .as_ref()
            .is_some_and(checks_timed_out)
        {
            return Ok(self.say(ledger, true)?.unwrap_or(Followed::WaitsForOwner));
        }
        let say = format!("{OWNER_ASK}{why}");
        let (_, held) = self.tell(ledger, "checks_timed_out", candidate, say, None)?;
        Ok(held.unwrap_or_else(|| Followed::AskedOwner(why.to_owned())))
    }

    /// Tells the owner of a conflict, once. It is no question that stops the factory: the
    /// conflict may go away with the base, and then the pull request is ready.
    fn conflict(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        why: &str,
    ) -> Result<Followed, WalkError> {
        let say =
            format!("The factory has nothing left to fix here, but leaves this to you. {why}");
        let (new, held) = self.tell(ledger, "conflict", candidate, say, None)?;
        Ok(held.unwrap_or(match new {
            true => Followed::AskedOwner(why.to_owned()),
            false => Followed::WaitsForOwner,
        }))
    }

    /// Nothing is left to do: the owner gets one card to decide on, and a new one only when
    /// it would say something else.
    #[allow(clippy::too_many_arguments)]
    fn ready(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        changed: &[String],
        red: &[Red],
        reviews: &Reviews,
        delivered: (usize, u64),
        head: &str,
    ) -> Result<Followed, WalkError> {
        let now = self.merge_state()?;
        if !now.open {
            return Ok(Followed::Held("the pull request is no longer open".into()));
        }
        // The next pass looks at what it holds then.
        if now.head != head {
            return Ok(Followed::Held("the branch changed just now".into()));
        }
        let updated = (head != candidate).then_some(head);
        let branch = &self.profile.base_branch;
        if now.base_branch != *branch {
            let why = format!(
                "It would now be merged into {}, but it was verified for {}.",
                code(&now.base_branch),
                code(branch)
            );
            return self.conflict(ledger, candidate, &why);
        }
        let verified = &self.pr.opened.bindings.base_commit;
        // Not where the base is now: every merge there would otherwise bring a new comment.
        let moved = match now.base_tip == *verified {
            true => String::new(),
            false => format!(
                " The factory verified this change against {} of {}, which has moved since then.",
                code(verified),
                code(branch)
            ),
        };
        match now.mergeable {
            Some(true) => {}
            Some(false) => {
                let why = format!("It conflicts with the branch it would be merged into.{moved}");
                return self.conflict(ledger, candidate, &why);
            }
            None => {
                return Ok(Followed::Waiting(
                    "GitHub works out whether it can be merged".into(),
                ));
            }
        }
        // A head that holds the newest commit of the base was checked together with it.
        let holds_base = match updated {
            Some(head) => {
                let git_dir = self.holds(ledger, candidate)?.join("git");
                update::is_ancestor(&git_dir, &now.base_tip, head) == Some(true)
            }
            None => false,
        };
        let stale = !moved.is_empty()
            && !holds_base
            && !adapters::pull::ci_saw_base(
                self.out.issues,
                &self.profile.repo,
                head,
                branch,
                &now.base_tip,
            )
            .map_err(WalkError::Step)?;
        let card = Card {
            changed,
            red,
            reviews,
            delivered,
            moved,
            stale,
            updated,
        };
        let card = self.card(ledger, candidate, card)?;
        if stale {
            let (new, held) = self.tell(ledger, "stale_base", candidate, card, None)?;
            return Ok(held.unwrap_or(match new {
                true => Followed::AskedOwner("GitHub's checks have not seen the new base".into()),
                false => Followed::WaitsForOwner,
            }));
        }
        let (_, held) = self.tell(ledger, "ready", candidate, card, Some(&now))?;
        Ok(held.unwrap_or(Followed::Ready))
    }

    fn merge_state(&self) -> Result<MergeState, WalkError> {
        adapters::pull::merge_state(self.out.issues, &self.profile.repo, self.pr.number)
            .map_err(WalkError::Step)
    }

    /// Says how the pull request stands now, unless that was the last thing said. Whether it
    /// is new, and why it was held.
    fn tell(
        &self,
        ledger: &mut Ledger,
        end: &str,
        candidate: &str,
        text: String,
        recommended: Option<&MergeState>,
    ) -> Result<(bool, Option<Followed>), WalkError> {
        // Anybody can open a thread on a public pull request, and an owner closes them one by
        // one: a new card for each would never end. The next card lists them as they are then.
        let new = if let Some(mut said) = self.last_saying(ledger, candidate)? {
            let intents = ledger.intents()?;
            let mut delivered = self.comment_delivered(&said, &intents);
            if withdrawal(&said)
                && !delivered
                && let Some(card) = self.last_delivered_card(ledger, candidate, &intents)?
            {
                said = card;
                delivered = true;
            }
            let old = said.payload["say"]["text"].as_str().unwrap_or_default();
            old != text && (without_threads(old) != without_threads(&text) || !delivered)
        } else {
            true
        };
        let last = self.last(ledger, candidate)?;
        if new || last.is_none_or(|e| e.payload["end"] != end) {
            self.record(ledger, end, candidate, (&[], &[], 0), new.then_some(text))?;
        }
        Ok((new, self.say_now(ledger, true, recommended)?))
    }

    /// What the owner needs to decide, from the ledger and GitHub alone. No model wrote any
    /// of it, except the names of tests and files.
    fn card(
        &self,
        ledger: &Ledger,
        candidate: &str,
        Card {
            changed,
            red,
            reviews,
            delivered: (answered, later),
            moved,
            stale,
            updated,
        }: Card<'_>,
    ) -> Result<String, WalkError> {
        let item = self.item(ledger)?;
        let tests = self.new_tests(ledger, candidate)?;
        let title = code(item["title"].as_str().unwrap_or_default());
        let later = match later {
            0 => String::new(),
            // Not that they are still open: a later round may have repaired one after all.
            n => format!(" Answers above that noted something for later: {n}."),
        };
        let (manual, explained): (Vec<_>, Vec<_>) =
            red.iter().partition(|r| r.cause == Cause::HumanReview);
        let advice = if !manual.is_empty() {
            "look at the red checks below, then merge if they look right"
        } else if red.is_empty() && !reviews.bots.is_empty() {
            "read the review bots' comments below, then merge if they raise nothing"
        } else if red.is_empty() {
            "merge it"
        } else {
            "look at the red checks below, then merge it"
        };
        let checks = if red.is_empty() {
            "every check on GitHub passed or was skipped.".to_owned()
        } else if explained.is_empty() {
            "GitHub reports a red check that needs your review.".to_owned()
        } else {
            format!(
                "these checks on GitHub are red for another reason:\n{}",
                explained
                    .into_iter()
                    .map(|r| format!("  {}", explain_red(r)))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        let manual = if manual.is_empty() {
            String::new()
        } else {
            let names = manual
                .into_iter()
                .map(explain_red)
                .collect::<Vec<_>>()
                .join("\n  ");
            format!("\n- **Look at this yourself.**\n  {names}")
        };
        // Once said it stays said: a comment that somebody deletes and writes again would
        // otherwise bring a new card each time.
        let others = reviews.others || self.said_of_others(ledger, candidate)?;
        let mut findings = match answered {
            0 => "no comment that counts was made.".to_owned(),
            n => format!("findings answered above: {n}."),
        };
        // Not how many: each new one would otherwise bring a new card.
        if others {
            findings.push_str(OTHERS);
        }
        let threads = format!(
            "{}{}",
            self.open_threads(&reviews.threads),
            self.bot_comments(&reviews.bots)
        );
        let (first, last) = match stale {
            true => (
                format!(
                    "**Do not merge this yet.** Update the branch first: GitHub's checks have not run together with {} as it is now. The factory does not verify the updated branch. Once its checks are green, the decision is yours.",
                    code(&self.profile.base_branch)
                ),
                "",
            ),
            false => (
                format!("**Ready for your decision.** Recommendation: {advice}."),
                "\n\nYes: press Merge. No: say in a comment what should be different.",
            ),
        };
        let base = match (moved.is_empty(), stale) {
            (true, _) => String::new(),
            (false, true) => format!("\n- **Base:**{moved}"),
            (false, false) if updated.is_some() => format!(
                "\n- **Base:**{moved} GitHub's checks ran on the updated branch, and it can be merged without a conflict."
            ),
            (false, false) => format!(
                "\n- **Base:**{moved} GitHub's checks ran on this commit after that, and it can be merged without a conflict."
            ),
        };
        let (base, verified_on) = match updated {
            Some(head) => (
                format!("{base}\n- **Updated:** {}", self.update_note(head)),
                format!(" on {}, before the update,", code(candidate)),
            ),
            None => (base, String::new()),
        };
        Ok(format!(
            "{first}\n\n\
             - **What it fixes:** #{}, {title}\n\
             - **Before and after:** the new tests pass with this change, and at least one of them fails without it: {}\n\
             - **Evidence:** the factory's verifier ran the whole test suite{verified_on} and found nothing newly broken; {checks}{manual}{base}\n\
             - **Reviews:** {findings}{later}\n{threads}\n\
             - **What it touches:** {}\n\
             - **To undo it:** press Revert on this pull request after the merge.{last}",
            item["external_ref"],
            some(&tests),
            some(changed),
        ))
    }

    fn open_threads(&self, threads: &[ReviewThread]) -> String {
        let link = format!(
            "https://github.com/{}/pull/{}",
            self.profile.repo, self.pr.number
        );
        let mut open: Vec<_> = threads.iter().filter(|t| !t.resolved).collect();
        open.sort_by_key(|t| t.root);
        if open.is_empty() {
            return NO_THREADS.into();
        }
        let mut list = String::from(THREADS);
        for thread in open {
            let place = match thread.line {
                Some(line) => code(&format!("{}:{line}", thread.path)),
                None => code(&thread.path),
            };
            let outdated = if thread.outdated { " (outdated)" } else { "" };
            let id = thread.root;
            list.push_str(&format!(
                "\n{THREAD}{id}]({link}#discussion_r{id}) on {place}{outdated}"
            ));
        }
        list
    }

    /// The conversation comments of review bots, as links: their text is not read.
    fn bot_comments(&self, bots: &[(String, u64)]) -> String {
        if bots.is_empty() {
            return String::new();
        }
        let link = format!(
            "https://github.com/{}/pull/{}",
            self.profile.repo, self.pr.number
        );
        let mut list = String::from(
            "\n- **Review bots also wrote in the conversation.** The factory does not act on that; please read it.",
        );
        let earlier = bots.len().saturating_sub(BOT_COMMENTS);
        for (login, id) in &bots[earlier..] {
            list.push_str(&format!(
                "\n  - {}: [comment]({link}#issuecomment-{id})",
                code(login)
            ));
        }
        if earlier > 0 {
            list.push_str(&format!("\n  - and {earlier} earlier"));
        }
        list
    }

    /// What the owner reads about a head that holds more than the candidate.
    fn update_note(&self, head: &str) -> String {
        format!(
            "The branch was updated with {}, and is now at {}. The merge changed nothing else. The factory did not run its own verification on the merged result.",
            code(&self.profile.base_branch),
            code(head)
        )
    }

    /// The commits from `head` back to `candidate`, when each only merged the base branch in.
    fn updates(
        &self,
        ledger: &Ledger,
        candidate: &str,
        head: &str,
    ) -> Result<Result<Vec<String>, Refused>, WalkError> {
        let git_dir = self.holds(ledger, candidate)?.join("git");
        Ok(update::accept(
            &git_dir,
            &self.cfg.target_url,
            self.pr.number,
            &self.profile.base_branch,
            candidate,
            head,
        ))
    }

    /// When a pass first accepted `head`, which it records the first time. A question about
    /// that head, asked before it could be read, no longer stands.
    fn updated_at(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        head: &str,
    ) -> Result<OffsetDateTime, WalkError> {
        let question = format!("{OWNER_ASK}{HOLDS}");
        if self.last(ledger, candidate)?.is_some_and(|e| {
            e.payload["say"]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(&question))
        }) {
            self.record(ledger, "updated", candidate, (&[], &[], 0), None)?;
        }
        let filter = EventFilter {
            kind: Some(UPDATED.into()),
            issue: Some(self.pr.issue.clone()),
            ..EventFilter::all()
        };
        let first = |ledger: &Ledger| -> Result<Option<Event>, WalkError> {
            Ok(ledger
                .events(filter.clone())?
                .into_iter()
                .find(|e| e.payload["pr"] == self.pr.number && e.payload["head"] == head))
        };
        let event = match first(ledger)? {
            Some(event) => event,
            None => {
                let mut event = NewEvent::new(
                    UPDATED,
                    Actor::system("follow-up"),
                    json!({
                        "repo": self.profile.repo, "pr": self.pr.number,
                        "candidate": candidate, "head": head,
                    }),
                );
                event.issue = Some(self.pr.issue.clone());
                event.policy_version = self.policy.version_label();
                ledger.append(vec![event])?;
                first(ledger)?.ok_or_else(|| WalkError::Step("the update is not stored".into()))?
            }
        };
        OffsetDateTime::parse(&event.occurred_at, &Rfc3339)
            .map_err(|e| WalkError::Step(format!("{}: {e}", event.occurred_at)))
    }

    /// Leaves what is open on an updated branch to the owner, and says it again only when it
    /// changed.
    fn leave_updated(
        &self,
        ledger: &mut Ledger,
        candidate: &str,
        head: &str,
        comments: &[Comment],
        red: &[&Red],
        reviews: &Reviews,
    ) -> Result<Followed, WalkError> {
        let link = format!(
            "https://github.com/{}/pull/{}",
            self.profile.repo, self.pr.number
        );
        let why = "The factory starts no round on an updated branch.";
        let mut say = format!("{OWNER_ASK}{why} {}\n\nStill open:", self.update_note(head));
        for comment in comments {
            let anchor = match comment.place {
                Place::Line => "discussion_r",
                Place::Review => "pullrequestreview-",
                Place::Conversation => "issuecomment-",
            };
            say.push_str(&format!(
                "\n- [Comment]({link}#{anchor}{}) by {}",
                comment.id,
                code(&comment.login)
            ));
        }
        for red in red {
            let steps: Vec<String> = red.steps.iter().map(|s| code(s)).collect();
            say.push_str(&format!("\n- Red check {}", code(&red.check)));
            if !steps.is_empty() {
                say.push_str(&format!(", failed in {}", steps.join(", ")));
            }
        }
        say.push_str(&self.bot_comments(&reviews.bots));
        let (new, held) = self.tell(ledger, "updated_left", candidate, say, None)?;
        Ok(held.unwrap_or(match new {
            true => Followed::AskedOwner(why.into()),
            false => Followed::WaitsForOwner,
        }))
    }

    /// The candidate's new tests, as the verifier recorded them when it accepted it.
    fn new_tests(&self, ledger: &Ledger, candidate: &str) -> Result<Vec<String>, WalkError> {
        for event in ledger.events(EventFilter {
            kind: Some(event_kind::DECISION_RECORDED.into()),
            issue: Some(self.pr.issue.clone()),
            ..EventFilter::all()
        })? {
            let hash = event.payload["snapshot_hash"].as_str().unwrap_or_default();
            let inputs = ledger.snapshot_inputs(hash)?.unwrap_or_default();
            if inputs["stage"] == "accept"
                && inputs["candidate"] == candidate
                && event.payload["action"] == "push_and_pr"
            {
                let tests = inputs["reproducing_tests"].as_array();
                return Ok(tests
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect());
            }
        }
        Err(WalkError::Step(format!(
            "the ledger holds no accepted verdict on {candidate}"
        )))
    }

    fn record(
        &self,
        ledger: &mut Ledger,
        end: &str,
        candidate: &str,
        findings: (&[String], &[String], usize),
        say: Option<String>,
    ) -> Result<(), WalkError> {
        self.record_with_reason(ledger, end, candidate, findings, say, None)
    }

    fn record_with_reason(
        &self,
        ledger: &mut Ledger,
        end: &str,
        candidate: &str,
        (seen, answered, later): (&[String], &[String], usize),
        say: Option<String>,
        reason: Option<&str>,
    ) -> Result<(), WalkError> {
        // Each comment is an operation of its own.
        let what = format!("{candidate}.{}", self.outcomes(ledger)?.len() + 1);
        let mut event = NewEvent::new(
            OUTCOME,
            Actor::system("follow-up"),
            json!({
                "repo": self.profile.repo, "pr": self.pr.number, "candidate": candidate,
                "end": end, "seen": seen, "answered": answered, "later": later,
                "say": say.map(|text| json!({ "what": what, "text": text })),
            }),
        );
        if let Some(reason) = reason {
            event.payload["reason"] = json!(reason);
        }
        event.issue = Some(self.pr.issue.clone());
        event.policy_version = self.policy.version_label();
        ledger.append(vec![event])?;
        Ok(())
    }

    /// Posts what an outcome says and was never sent. `Some` when one is held. How the pull
    /// request stands is only said by the pass that has just looked (`looked`), and only the
    /// newest word on it: an older one may no longer be true.
    fn say(&self, ledger: &mut Ledger, looked: bool) -> Result<Option<Followed>, WalkError> {
        self.say_now(ledger, looked, None)
    }

    /// [`One::say`]; a recommendation to merge is only posted while GitHub still shows what it
    /// was `recommended` on.
    fn say_now(
        &self,
        ledger: &mut Ledger,
        looked: bool,
        recommended: Option<&MergeState>,
    ) -> Result<Option<Followed>, WalkError> {
        let (repo, pr) = (&self.profile.repo, self.pr);
        let kind = IntentKind::Comment;
        for (event, newest) in self.sayings(ledger)? {
            if stands(&event) && !(looked && newest) {
                continue;
            }
            let (Some(what), Some(text), Some(candidate)) = (
                event.payload["say"]["what"].as_str(),
                event.payload["say"]["text"].as_str(),
                event.payload["candidate"].as_str(),
            ) else {
                continue;
            };
            // A comment GitHub refused is not there, so it may be posted again, under a name
            // of its own.
            let first = self.comment_operation(what);
            let mut operation_id = first.clone();
            let mut last = ledger.attempts(&operation_id)?.pop();
            for n in 2..=POSTS {
                if last.as_ref().is_none_or(|i| i.state != IntentState::Failed) {
                    break;
                }
                operation_id = format!("{first}.p{n}");
                last = ledger.attempts(&operation_id)?.pop();
            }
            let item = self.item(ledger)?;
            let bindings = bindings(
                self.policy,
                &item,
                &pr.opened.bindings.base_commit,
                candidate,
            );
            // A pass may have died before it sent this one. Whatever was sent stays as it is.
            let planned = match last {
                None => None,
                Some(i) if i.state == IntentState::Held && i.bindings == bindings => Some(i),
                Some(_) => continue,
            };
            let number = item["external_ref"].as_u64().unwrap_or_default();
            let held = |why: String| Ok(Some(Followed::Held(format!("comment: {why}"))));
            let live = match read_live(
                ledger,
                self.policy,
                self.profile,
                self.cfg,
                self.out,
                number,
                &bindings,
            )? {
                Ok(live) => live,
                Err(why) => return held(why),
            };
            if let Some(why) = not_open(self.out, repo, pr.number) {
                return held(why);
            }
            if event.payload["end"] == "ready" && recommended != Some(&self.merge_state()?) {
                return held("the pull request or its base changed just now".into());
            }
            let proposal = Proposal {
                repo: repo.clone(),
                issue: pr.issue.clone(),
                task: format!("task:{}", pr.issue),
                kind,
                operation_id,
                decided_by: pr.opened.actor.id.clone(),
                bindings,
                // A comment changes no file.
                changed_paths: vec![],
            };
            let intent = match planned {
                Some(intent) => intent,
                None => match permit::issue(ledger, self.policy, &proposal, &live) {
                    Ok(intent) => intent,
                    Err(e) => return held(e.to_string()),
                },
            };
            let comment = PrComment {
                rest: self.out.rest,
                target: repo.clone(),
                pr: pr.number,
                authors: self
                    .policy
                    .repos
                    .get(repo)
                    .map(|r| r.owners.clone())
                    .unwrap_or_default(),
                body: format!("{text}\n\n*Written by the software factory. It never merges.*"),
            };
            match ledger.send(intent.effect_id, &comment, |i| permit::recheck(i, &live))? {
                SendReport::Done(_) => {}
                other => return held(format!("{other:?}")),
            }
        }
        Ok(None)
    }

    fn comment_operation(&self, what: &str) -> String {
        format!("comment:{}:{}:{what}", self.profile.repo, self.pr.branch)
    }

    fn undelivered(&self, ledger: &Ledger) -> Result<Vec<String>, WalkError> {
        let intents = ledger.intents()?;
        let mut missing = Vec::new();
        for (event, newest) in self.sayings(ledger)? {
            // An older word on how it stands is no longer wanted.
            if stands(&event) && !newest {
                continue;
            }
            let what = event.payload["say"]["what"].as_str().unwrap_or_default();
            let first = self.comment_operation(what);
            let again = format!("{first}.p");
            // The last post of it is the one that counts.
            let last = intents
                .iter()
                .rfind(|i| i.operation_id == first || i.operation_id.starts_with(&again));
            missing.extend(
                last.filter(|i| i.state != IntentState::Done)
                    .map(|i| format!("{} is {}", i.operation_id, i.state)),
            );
        }
        Ok(missing)
    }

    /// The outcomes that say something, and whether each is the newest of them.
    fn sayings(&self, ledger: &Ledger) -> Result<Vec<(Event, bool)>, WalkError> {
        let mut all = self.outcomes(ledger)?;
        // A return to the delivered card can cancel an unsent withdrawal without saying anything.
        let standing = all.iter().rfind(|e| stands(e)).map(|e| e.sequence);
        all.retain(|e| e.payload["say"]["text"].is_string());
        let count = all.len();
        Ok(all
            .into_iter()
            .enumerate()
            .map(|(n, e)| {
                let newest = n + 1 == count && (!withdrawal(&e) || Some(e.sequence) == standing);
                (e, newest)
            })
            .collect())
    }

    fn outcomes(&self, ledger: &Ledger) -> Result<Vec<Event>, WalkError> {
        let mut events = ledger.events(EventFilter {
            kind: Some(OUTCOME.into()),
            issue: Some(self.pr.issue.clone()),
            ..EventFilter::all()
        })?;
        events.retain(|e| e.payload["pr"] == self.pr.number);
        Ok(events)
    }

    /// Whether the last word on this candidate is a question to the owner.
    fn asked(&self, ledger: &Ledger, candidate: &str) -> Result<bool, WalkError> {
        let last = self.last(ledger, candidate)?;
        Ok(last.is_some_and(|e| e.payload["end"] == "asked" && !checks_timed_out(&e)))
    }

    fn last(&self, ledger: &Ledger, candidate: &str) -> Result<Option<Event>, WalkError> {
        let last = self.outcomes(ledger)?.pop();
        Ok(last.filter(|e| e.payload["candidate"] == candidate))
    }

    /// Whether checks run that somebody started again after the pull request was ready or answered. They
    /// get as long as the first ones did, from when a pass first saw them.
    fn runs_again(&self, ledger: &mut Ledger, candidate: &str) -> Result<bool, WalkError> {
        let Some(last) = self.last(ledger, candidate)? else {
            return Ok(false);
        };
        if [
            "ready",
            "stale_base",
            "answered",
            "conflict",
            "updated_left",
        ]
        .iter()
        .any(|end| last.payload["end"] == *end)
        {
            self.record(ledger, "waiting", candidate, (&[], &[], 0), None)?;
            return Ok(true);
        }
        let since = OffsetDateTime::parse(&last.occurred_at, &Rfc3339)
            .map_err(|e| WalkError::Step(format!("{}: {e}", last.occurred_at)))?;
        Ok(last.payload["end"] == "waiting" && self.now - since < PATIENCE)
    }

    /// Whether a card for this candidate already said that other people commented.
    fn said_of_others(&self, ledger: &Ledger, candidate: &str) -> Result<bool, WalkError> {
        Ok(self
            .outcomes(ledger)?
            .iter()
            .filter(|e| e.payload["candidate"] == candidate)
            .filter(|e| matches!(e.payload["end"].as_str(), Some("ready" | "stale_base")))
            .filter_map(|e| e.payload["say"]["text"].as_str())
            .any(|text| text.contains(OTHERS)))
    }

    /// The last thing the factory said about this candidate.
    fn last_saying(&self, ledger: &Ledger, candidate: &str) -> Result<Option<Event>, WalkError> {
        Ok(self
            .outcomes(ledger)?
            .into_iter()
            .rev()
            .find(|e| e.payload["candidate"] == candidate && e.payload["say"]["text"].is_string()))
    }

    fn comment_delivered(&self, event: &Event, intents: &[EffectIntent]) -> bool {
        let what = event.payload["say"]["what"].as_str().unwrap_or_default();
        let first = self.comment_operation(what);
        let again = format!("{first}.p");
        intents.iter().any(|i| {
            i.state == IntentState::Done
                && (i.operation_id == first || i.operation_id.starts_with(&again))
        })
    }

    fn last_delivered_card(
        &self,
        ledger: &Ledger,
        candidate: &str,
        intents: &[EffectIntent],
    ) -> Result<Option<Event>, WalkError> {
        Ok(self.outcomes(ledger)?.into_iter().rfind(|e| {
            e.payload["candidate"] == candidate && stands(e) && self.comment_delivered(e, intents)
        }))
    }

    /// Counts delivered answers and findings left for later. A round that finished locally
    /// still counts for the round limit, but its answers only count here after delivery.
    fn delivered_answers(&self, ledger: &Ledger) -> Result<Answers, WalkError> {
        let intents = ledger.intents()?;
        let mut missing_since = None;
        let mut missing = BTreeSet::new();
        let mut answered = BTreeSet::new();
        let mut later = 0;
        let outcomes = self.outcomes(ledger)?;
        for event in &outcomes {
            let text = event.payload["say"]["text"].as_str().unwrap_or_default();
            let lost = event.payload["end"] == "answers_lost"
                || text.lines().any(|line| line == ANSWERS_LOST);
            let keys = event.payload[if lost { "seen" } else { "answered" }].as_array();
            if !lost
                && event.payload["end"] != "answered"
                && keys.is_none_or(Vec::is_empty)
                && !text.ends_with(&format!("\n{RED_UNCHANGED} Please decide."))
            {
                continue;
            }
            let keys = keys.into_iter().flatten().filter_map(Value::as_str);
            if lost || !self.comment_delivered(event, &intents) {
                missing.extend(keys.filter(|key| !answered.contains(*key)));
                missing_since = Some(event.sequence);
                continue;
            }
            for key in keys {
                missing.remove(key);
                answered.insert(key.to_owned());
            }
            if missing.is_empty() {
                missing_since = None;
            }
            later += event.payload["later"].as_u64().unwrap_or_default();
        }
        Ok(Answers {
            delivered: answered,
            missing: missing.into_iter().map(str::to_owned).collect(),
            later,
            missing_since,
        })
    }

    /// The keys of the comments that a round was given.
    fn seen(&self, ledger: &Ledger) -> Result<BTreeSet<String>, WalkError> {
        Ok(self
            .outcomes(ledger)?
            .iter()
            .flat_map(|e| e.payload["seen"].as_array().into_iter().flatten())
            .filter_map(|k| k.as_str().map(str::to_owned))
            .collect())
    }

    /// The open comments that count and that no round has answered, and the review status.
    fn comments(
        &self,
        ledger: &Ledger,
        candidate: &str,
        updates: &[String],
        answered: &BTreeSet<String>,
        missing: &BTreeSet<String>,
    ) -> Result<(Vec<Comment>, Reviews, bool), WalkError> {
        let repo = &self.profile.repo;
        let Some(rules) = self.policy.repos.get(repo) else {
            return Ok((vec![], Reviews::default(), false));
        };
        let mut all = adapters::pull::comments(self.out.issues, repo, self.pr.number)
            .map_err(|e| WalkError::Step(format!("comments: {e}")))?;
        let threads = adapters::pull::review_threads(self.out.issues, repo, self.pr.number)
            .map_err(|e| WalkError::Step(format!("review threads: {e}")))?;
        let resolved: BTreeSet<_> = threads
            .iter()
            .filter(|t| t.resolved)
            .map(|t| t.root)
            .collect();
        // By their hidden line, not by the ids in the ledger: a comment that GitHub took
        // after it was given up as lost has no id there. An owner who copies the line into a
        // comment of their own is still heard.
        let mut posted = ledger.intents()?;
        posted.retain(|i| i.kind == IntentKind::Comment);
        let own: BTreeSet<u64> = posted
            .iter()
            .filter_map(|i| {
                all.iter()
                    .filter(|c| c.place == Place::Conversation && is_marked(&c.body, i))
                    .filter(|c| rules.owners.contains(&c.login))
                    .map(|c| c.id)
                    .min()
            })
            .collect();
        // GitHub moves a comment on a line to the newest commit that still holds the line. On
        // an update that changed nothing of the candidate's, it is still about the candidate.
        for comment in &mut all {
            if comment.commit.as_ref().is_some_and(|c| updates.contains(c)) {
                comment.commit = Some(candidate.to_owned());
            }
        }
        let mut heard = heard(rules, candidate, &all, &own, &BTreeSet::new());
        heard.retain(|c| {
            (c.place != Place::Line || !resolved.contains(&c.reply_to.unwrap_or(c.id)))
                && !keys(c).iter().all(|k| answered.contains(k))
        });
        let others = all
            .iter()
            .any(|c| !c.is_bot && !c.by_owner(rules) && !c.body.trim().is_empty());
        let bots = match rules.review_bots {
            ReviewBots::All => all
                .iter()
                .filter(|c| c.is_bot && c.place == Place::Conversation)
                .filter(|c| !c.body.trim().is_empty())
                // The factory may post as an app of its own: a card that listed itself
                // would differ from the last one on every pass, and be posted again.
                .filter(|c| !posted.iter().any(|i| is_marked(&c.body, i)))
                .map(|c| (c.login.clone(), c.id))
                .collect(),
            ReviewBots::None => vec![],
        };
        let missing_gone = missing_finding_changed(missing, &all);
        let reviews = Reviews {
            others,
            bots,
            threads,
        };
        Ok((heard, reviews, missing_gone))
    }

    /// The name of round `n`, also of its run directory.
    fn run(&self, n: usize) -> String {
        format!("{}-r{n}", self.pr.branch.trim_start_matches("factory/"))
    }

    fn given(&self, run: &str) -> PathBuf {
        self.cfg.run_dir.join(format!("{run}.given.json"))
    }

    fn read_given(&self, run: &str) -> Result<Given, WalkError> {
        let text = std::fs::read_to_string(self.given(run))
            .map_err(|e| WalkError::Step(format!("what the round was given: {e}")))?;
        serde_json::from_str(&text)
            .map_err(|e| WalkError::Step(format!("what the round was given: {e}")))
    }

    fn rounds(&self, ledger: &Ledger) -> Result<Rounds, WalkError> {
        let ended: Vec<Event> = ledger
            .events(EventFilter::kind("follow_up.round"))?
            .into_iter()
            .filter(|e| e.payload["started"] == true)
            .collect();
        let mut rounds = Rounds {
            started: 0,
            last: None,
            counted: 0,
            refused: 0,
        };
        while let Some(event) = ended
            .iter()
            .find(|e| e.payload["run"] == self.run(rounds.started + 1))
        {
            rounds.started += 1;
            rounds.last = Some(event.clone());
            rounds.refused += usize::from(event.payload["refused"] == true);
            if event.payload["unavailable"] != true {
                rounds.counted += 1;
            }
        }
        Ok(rounds)
    }

    /// The issue as the pull request was built from it.
    fn item(&self, ledger: &Ledger) -> Result<Value, WalkError> {
        ledger
            .events(EventFilter::issue(self.pr.issue.clone()))?
            .into_iter()
            .rfind(|e| {
                (e.kind == intake::CREATED || e.kind == intake::RETRIED)
                    && e.payload["revision"] == self.pr.opened.bindings.spec_hash
            })
            .map(|e| e.payload)
            .ok_or_else(|| WalkError::Step(format!("{} is not in the ledger", self.pr.issue)))
    }

    /// When the push was confirmed.
    fn pushed_at(
        &self,
        ledger: &Ledger,
        pushed: &EffectIntent,
    ) -> Result<OffsetDateTime, WalkError> {
        ledger
            .events(EventFilter::issue(self.pr.issue.clone()))?
            .iter()
            .find(|e| e.sequence == pushed.updated_seq)
            .and_then(|e| OffsetDateTime::parse(&e.occurred_at, &Rfc3339).ok())
            .ok_or_else(|| WalkError::Step(format!("{} has no date", pushed.operation_id)))
    }

    /// The run directory whose own Git directory first held `commit`.
    fn holds(&self, ledger: &Ledger, commit: &str) -> Result<PathBuf, WalkError> {
        let first = self.pr.branch.trim_start_matches("factory/").to_owned();
        std::iter::once(first)
            .chain((1..=self.rounds(ledger)?.started).map(|n| self.run(n)))
            .map(|run| self.cfg.run_dir.join(run))
            .find(|dir| {
                let git_dir = format!("--git-dir={}", dir.join("git").display());
                let object = format!("{commit}^{{commit}}");
                dir.join("git").is_dir() && git(dir, &[&git_dir, "cat-file", "-e", &object]).is_ok()
            })
            .ok_or_else(|| WalkError::Step(format!("no run directory holds {commit}")))
    }

    fn changed(
        &self,
        ledger: &Ledger,
        base: &str,
        candidate: &str,
    ) -> Result<Vec<String>, WalkError> {
        let dir = self.holds(ledger, candidate)?;
        let git_dir = format!("--git-dir={}", dir.join("git").display());
        let args = [
            &git_dir,
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            candidate,
        ];
        Ok(git(&dir, &args)?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    }
}

fn head_changed(verified: &str, now: &str) -> String {
    format!(
        "{HOLDS}{}, which the factory did not push. It verified {}.",
        code(now),
        code(verified)
    )
}

/// Whether an outcome says how the pull request stands, which can change at any time.
fn stands(event: &Event) -> bool {
    matches!(
        event.payload["end"].as_str(),
        Some("ready" | "stale_base" | "conflict" | "updated_left")
    ) || withdrawal(event)
        || checks_timed_out(event)
}

fn withdrawal(event: &Event) -> bool {
    matches!(
        event.payload["end"].as_str(),
        Some("retention_hold" | "base_hold")
    )
}

/// What the factory said, without its list of review threads.
fn without_threads(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| *l != NO_THREADS && *l != THREADS && !l.starts_with(THREAD))
        .collect()
}

fn checks_timed_out(event: &Event) -> bool {
    event.payload["end"] == "checks_timed_out"
        || (event.payload["end"] == "asked"
            && event.payload["say"]["text"]
                .as_str()
                .and_then(|text| text.strip_prefix(OWNER_ASK))
                .is_some_and(|reason| {
                    reason == "No check has reported."
                        || reason.starts_with("These checks have not ended: ")
                }))
}

fn keys(comment: &Comment) -> Vec<String> {
    let keys = comment.keys();
    keys.iter().map(|k| format!("{k:?}")).collect()
}

/// Whether a finding whose answer is missing is gone from GitHub or was edited to
/// different non-empty text. A temporarily blanked comment stays held.
fn missing_finding_changed(missing: &BTreeSet<String>, all: &[Comment]) -> bool {
    missing.iter().any(|missing_key| {
        !all.iter().any(|c| {
            missing_key.starts_with(&format!("({:?}, {}, ", c.place, c.id))
                && (c.body.trim().is_empty() || keys(c).iter().any(|k| k == missing_key))
        })
    })
}

fn of_comment(comment: &Comment) -> Finding {
    let place = match (&comment.path, comment.line) {
        (Some(path), Some(line)) => format!(" on {path}:{line}"),
        (Some(path), None) => format!(" on {path}"),
        _ => String::new(),
    };
    let kind = match comment.is_bot && comment.place == Place::Review {
        true => "Review, maybe with several findings to check one by one,",
        false => "Comment",
    };
    Finding {
        about: format!("{kind} by {}{place}", comment.login),
        text: comment.excerpt(),
    }
}

fn of_check(red: &Red) -> Finding {
    Finding {
        about: format!("Red check {}", red.check),
        text: match red.steps.is_empty() {
            true => "GitHub does not say which step failed.".into(),
            false => format!("Failed in: {}", red.steps.join(", ")),
        },
    }
}

fn explain_red(red: &Red) -> String {
    let steps: Vec<String> = red.steps.iter().map(|s| code(s)).collect();
    let (check, steps) = (code(&red.check), steps.join(", "));
    match red.cause {
        Cause::HumanReview if steps.is_empty() => format!("- {check} failed."),
        Cause::HumanReview => format!("- {check} failed in {steps}."),
        Cause::RedOnBase => format!(
            "- {check}: {steps} failed on the base commit too. That does not show that this change is fine there."
        ),
        Cause::OtherFiles => {
            format!("- {check}: {steps} reads only files this pull request does not touch.")
        }
        Cause::SumsUp => format!("- {check}: it only sums up the other checks."),
        Cause::ThisChange => format!("- {check}: not explained."),
    }
}

/// The first names of a list, and how many more there are.
fn some(names: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut shown: Vec<String> = names.iter().take(SHOWN).map(|n| code(n)).collect();
    if names.len() > SHOWN {
        shown.push(format!("and {} more", names.len() - SHOWN));
    }
    shown.join(", ")
}

fn answered(findings: &[Finding], answers: &[Answer]) -> String {
    answers
        .iter()
        .filter_map(|a| Some((findings.get(a.id.checked_sub(1)?)?, a)))
        .map(|(finding, answer)| {
            let result = match answer.result {
                Verdict::Fixed => "fixed",
                Verdict::NotNeeded => "no change needed",
                Verdict::Later => "outside this issue, noted for later",
            };
            format!(
                "{}. {}: **{result}**. The builder says: {}\n",
                answer.id,
                code(&finding.about),
                code(&answer.why)
            )
        })
        .collect()
}

/// Text that a model or a stranger may have written, as inline code: GitHub makes no
/// mention, link, image or HTML of it. It is one line, short, and holds no secret.
fn code(text: &str) -> String {
    const KEPT: usize = 400;
    let line = text
        .replace('`', "'")
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut kept: String = line.chars().take(KEPT).collect();
    if kept.len() < line.len() {
        kept.push_str(" [cut]");
    }
    if kept.is_empty() {
        kept.push('?');
    }
    let quoted = format!("`{kept}`");
    // Both: the change of a sign can hide a secret, or make the ledger refuse the rest.
    if [text, &quoted]
        .iter()
        .any(|t| ledger::redact::find(t).is_some())
    {
        return "`[left out: it looks like a secret]`".into();
    }
    quoted
}

#[cfg(test)]
#[path = "pass_tests.rs"]
mod tests;
