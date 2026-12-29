//! Follow-up on the factory's own pull requests (spec part 08), first slices: why is a
//! check red, and whose comments count? Both answers come from recorded facts and the
//! policy, never from a model or from what a comment says.

use std::collections::BTreeSet;

use policy::paths;
use policy::profile::Ci;
use policy::{RepoPolicy, ReviewBots};
use sha2::{Digest, Sha256};

/// One check on a commit, as the GitHub adapter read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The app that reported it, or `status` for a commit status.
    pub app: String,
    pub name: String,
    pub state: State,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Running,
    /// Success or neutral.
    Passed,
    Skipped,
    /// The names of the job's failed steps; empty when GitHub does not say.
    Failed(Vec<String>),
}

/// Why a check is red.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// The target asks a person to look at this failure.
    HumanReview,
    /// The same steps of the same check failed on the commit the change was built on. The
    /// change may still have made it worse: a step's name does not say what failed in it.
    RedOnBase,
    /// Every failed step reads only files the change does not touch.
    OtherFiles,
    /// It only repeats that other checks are red, and each of those has a cause above.
    SumsUp,
    /// Nothing above explains it, so it counts as caused by the change.
    ThisChange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Red {
    pub check: String,
    pub steps: Vec<String>,
    pub cause: Cause,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    /// No check has reported yet, or these still run or have not reported, here or on the
    /// base commit.
    Waiting(Vec<String>),
    /// Every check ended; the red ones, each with its cause.
    Done(Vec<Red>),
}

/// Explains every red check of a candidate. `base` holds the checks of the commit the
/// change was built on, `changed` every file it touches.
pub fn explain(ci: &Ci, changed: &[String], head: &[Check], base: &[Check]) -> Checks {
    let mut waiting: Vec<String> = head
        .iter()
        .filter(|c| c.state == State::Running)
        .map(|c| c.name.clone())
        .collect();
    waiting.extend(
        ci.aggregates
            .iter()
            .filter(|a| !head.iter().any(|c| c.name == a.check))
            .map(|a| a.check.clone()),
    );
    if head.is_empty() || !waiting.is_empty() {
        return Checks::Waiting(waiting);
    }
    let mut red: Vec<Red> = head
        .iter()
        .filter_map(|check| {
            let State::Failed(steps) = &check.state else {
                return None;
            };
            // Without step names, two failures of one check cannot be told apart. A summary
            // fails in the same step whatever it sums up, so its checks decide, not the base.
            let summary = ci.aggregates.iter().any(|a| a.check == check.name);
            let cause = if ci.human_review.contains(&check.name) {
                Cause::HumanReview
            } else if !steps.is_empty() && !summary && base.contains(check) {
                Cause::RedOnBase
            } else if !steps.is_empty()
                && steps.iter().all(|s| untouched(ci, &check.name, s, changed))
            {
                Cause::OtherFiles
            } else {
                Cause::ThisChange
            };
            Some(Red {
                check: check.name.clone(),
                steps: steps.clone(),
                cause,
            })
        })
        .collect();
    let summaries: Vec<usize> = (0..red.len())
        .filter(|&i| red[i].cause == Cause::ThisChange && sums_up(ci, &red[i], &red, head))
        .collect();
    for i in summaries {
        red[i].cause = Cause::SumsUp;
    }
    // Somebody started the base commit's check again: it may end red in the same steps.
    let unsure: Vec<String> = red
        .iter()
        .filter(|r| r.cause == Cause::ThisChange && !r.steps.is_empty())
        .filter(|r| !ci.aggregates.iter().any(|a| a.check == r.check))
        .filter(|r| {
            base.iter()
                .any(|b| b.name == r.check && b.state == State::Running)
        })
        .map(|r| format!("{} on the base commit", r.check))
        .collect();
    if !unsure.is_empty() {
        return Checks::Waiting(unsure);
    }
    Checks::Done(red)
}

/// Whether a red check only repeats what the checks it looks at say: it failed in the step
/// that looks at them, at least one of them is red, every red one has a cause outside the
/// change, and all the others ran and passed.
fn sums_up(ci: &Ci, summary: &Red, red: &[Red], head: &[Check]) -> bool {
    let Some(known) = ci.aggregates.iter().find(|a| a.check == summary.check) else {
        return false;
    };
    let of_change = |name: &String| {
        red.iter()
            .any(|r| r.check == *name && r.cause == Cause::ThisChange)
    };
    summary.steps == [known.step.clone()]
        && known
            .sums_up
            .iter()
            .any(|n| red.iter().any(|r| r.check == *n))
        && known.sums_up.iter().all(|name| {
            let mut found = head.iter().filter(|c| c.name == *name).peekable();
            found.peek().is_some() && found.all(|c| c.state != State::Skipped) && !of_change(name)
        })
}

/// Whether the profile says which files the step reads, and the change touches none.
fn untouched(ci: &Ci, check: &str, step: &str, changed: &[String]) -> bool {
    ci.steps.iter().any(|known| {
        known.check == check
            && known.step == step
            && !changed
                .iter()
                .any(|path| known.reads.iter().any(|p| paths::matches(p, path)))
    })
}

/// Where a comment stands on the pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// On a line of the change.
    Line,
    /// The text of a review.
    Review,
    /// In the conversation.
    Conversation,
}

/// A comment as the GitHub adapter read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub place: Place,
    pub id: u64,
    /// When it was last edited; for a review, when it was sent.
    pub updated_at: String,
    pub login: String,
    pub is_bot: bool,
    /// GitHub says the writer owns the repository or is a member or collaborator now. A
    /// login somebody gave up can be taken by a stranger; this cannot.
    pub belongs: bool,
    /// The comment this answers in the same review thread, if any.
    pub reply_to: Option<u64>,
    /// The commit it stands on; the conversation has none.
    pub commit: Option<String>,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub body: String,
}

/// Names what one comment asks for, so an edited comment is a new one. The hash of the text
/// is part of it, because GitHub does not date the edit of a review. A bot's comment on a line
/// has one key for good: bots edit their findings to say that they are fixed or dismissed.
pub type CommentKey = (Place, u64, String, String);

impl Comment {
    /// One key, except for a bot's review: that has one for each finding it numbers, so a
    /// finding added later is open while an edit of the old ones brings nothing back. Without
    /// numbers any edit of its findings is new: a round too many, but no finding is missed.
    pub fn keys(&self) -> Vec<CommentKey> {
        let key = |at: &str, what: String| (self.place, self.id, at.to_owned(), what);
        let hash = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
        if !self.is_bot {
            return vec![key(&self.updated_at, hash(&self.body))];
        }
        let Some(text) = self.bot_review_text() else {
            return vec![key("", String::new())];
        };
        let ids: BTreeSet<&str> = text
            .split(FINDING_ID)
            .skip(1)
            .filter_map(|rest| Some(rest.split_once("-->")?.0.trim()))
            .collect();
        match ids.is_empty() {
            true => vec![key("", hash(text))],
            false => ids.iter().map(|id| key("", hash(id))).collect(),
        }
    }

    /// Whether a round has dealt with all of it.
    fn is_answered(&self, answered: &BTreeSet<CommentKey>) -> bool {
        self.keys().iter().all(|k| answered.contains(k))
    }

    /// The text as a builder may read it, cut when it is long. The comment itself stays
    /// whole, so that its key does not change. A bot's review starts at its findings outside
    /// the diff, because what stands before them repeats the line comments.
    pub fn excerpt(&self) -> String {
        if let Some(text) = self.bot_review_text() {
            if text.len() <= BOT_REVIEW_BYTES {
                return text.to_owned();
            }
            let cut = (0..=BOT_REVIEW_BYTES)
                .rfind(|&index| text.is_char_boundary(index))
                .unwrap_or_default();
            return format!("{}\n[cut by the factory]", &text[..cut]);
        }
        match self.body.char_indices().nth(BODY_KEPT) {
            Some((cut, _)) => format!("{}\n[cut by the factory]", &self.body[..cut]),
            None => self.body.clone(),
        }
    }

    /// A round that reads only the excerpt cannot answer the whole review.
    pub fn review_excerpt_is_cut(&self) -> bool {
        self.bot_review_text()
            .is_some_and(|text| text.len() > BOT_REVIEW_BYTES)
    }

    fn bot_review_text(&self) -> Option<&str> {
        (self.is_bot && self.place == Place::Review)
            .then(|| &self.body[self.outside_diff().unwrap_or(0)..])
    }

    /// Where the text says that it holds findings outside the diff.
    fn outside_diff(&self) -> Option<usize> {
        let text = self.body.to_ascii_lowercase();
        OUTSIDE_DIFF.iter().filter_map(|mark| text.find(mark)).min()
    }

    /// Whether an owner of the repository wrote it, or the factory with an owner's token.
    pub fn by_owner(&self, repo: &RepoPolicy) -> bool {
        !self.is_bot && self.belongs && repo.owners.contains(&self.login)
    }
}

/// How much of a comment a builder may read.
const BODY_KEPT: usize = 4000;
/// Keep room for other findings and for the JSON quoting in the prompt.
const BOT_REVIEW_BYTES: usize = 8 << 10;

/// CodeRabbit's headings, in lower case, over findings on lines the change does not show.
/// GitHub takes no line comment there.
const OUTSIDE_DIFF: [&str; 2] = ["outside diff range comments (", "alt=\"outside diff\""];

/// Stands before the number CodeRabbit gives each finding, in a hidden line after it.
const FINDING_ID: &str = "<!-- cr-comment:";

/// The comments the factory may act on: what an owner wrote, and, if the policy hears review
/// bots, what one found. Everything else is dropped here and goes no further. A bot's finding
/// is a comment on a line that still stands on the current candidate, or a review that says
/// it holds findings outside the diff. Such a review counts on an earlier candidate too: it
/// may arrive while a round replaces that one, and no push shows it to be out of date. Its
/// other review texts (summaries, optional nitpicks) and its conversation comments
/// (summaries, rate limits) are dropped. So are its replies: anybody can ask some
/// bots to say something, and the answer carries the bot's name.
///
/// `own` holds the ids of the conversation comments the factory itself posted. It posts
/// with an owner's token, so GitHub shows them as the owner's; the caller must first find
/// the id of one whose answer from GitHub was lost. `answered` holds the keys of what an
/// earlier round already dealt with.
pub fn heard(
    repo: &RepoPolicy,
    candidate: &str,
    comments: &[Comment],
    own: &BTreeSet<u64>,
    answered: &BTreeSet<CommentKey>,
) -> Vec<Comment> {
    comments
        .iter()
        .filter(|c| {
            if c.is_bot {
                let finding = match c.place {
                    Place::Line => c.reply_to.is_none() && c.commit.as_deref() == Some(candidate),
                    Place::Review => c.outside_diff().is_some(),
                    Place::Conversation => false,
                };
                repo.review_bots == ReviewBots::All && finding
            } else {
                c.by_owner(repo) && !(c.place == Place::Conversation && own.contains(&c.id))
            }
        })
        .filter(|c| !c.body.trim().is_empty() && !c.is_answered(answered))
        .cloned()
        .collect()
}
