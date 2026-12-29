//! Whose comments on a factory pull request count, with the comments on guia-la #185 as
//! recorded on 2026-12-24 (texts shortened).

use std::collections::BTreeSet;

use adapters::github::Get;
use adapters::pull::comments;
use policy::{Policy, RepoPolicy, ReviewBots};
use runtime::follow_up::{Comment, Place, heard};
use serde_json::Value;

const RECORDED: &str = include_str!("fixtures/guia-la-pr-185-comments.json");
const POLICY: &str = include_str!("../../../policy/factory.toml");
const REPO: &str = "luandro/guia-la";
const HEAD: &str = "24b41e43664b4c6acf4b1d5a2236975582784280";
const CODEX: &str = "chatgpt-codex-connector[bot]";
const QODO: &str = "qodo-code-review[bot]";

struct Recorded(Value);

impl Get for Recorded {
    fn get(&self, path: &str) -> Result<Value, String> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| format!("not recorded: {path}"))
    }
}

fn recorded() -> Vec<Comment> {
    let api = Recorded(serde_json::from_str(RECORDED).unwrap());
    comments(&api, REPO, 185).unwrap()
}

/// The shipped policy's entry for guia-la, with this word on review bots.
fn repo(bots: ReviewBots) -> RepoPolicy {
    let mut entry = Policy::parse(POLICY).unwrap().repos.remove(REPO).unwrap();
    entry.review_bots = bots;
    entry
}

fn hears(repo: &RepoPolicy, all: &[Comment]) -> Vec<Comment> {
    heard(repo, HEAD, all, &BTreeSet::new(), &BTreeSet::new())
}

/// The owner's comment on a line, to change one field at a time.
fn owners() -> Comment {
    Comment {
        place: Place::Conversation,
        id: 1,
        updated_at: "2026-12-24T12:00:00Z".into(),
        login: "luandro".into(),
        is_bot: false,
        belongs: true,
        reply_to: None,
        commit: None,
        path: None,
        line: None,
        body: "Please keep the Arabic signs visible.".into(),
    }
}

/// The line comments of every bot, whatever its name; not their summaries, and not the bot
/// that says it could not review.
#[test]
fn every_review_bots_findings_count_when_the_policy_says_so() {
    let all = recorded();
    assert_eq!(all.len(), 10);
    assert!(hears(&repo(ReviewBots::None), &all).is_empty());

    let found = hears(&repo(ReviewBots::All), &all);
    let logins: Vec<&str> = found.iter().map(|c| c.login.as_str()).collect();
    assert_eq!(logins, [QODO, CODEX, CODEX]);
    assert!(found.iter().all(|c| c.place == Place::Line));
    assert_eq!(found[2].path.as_deref(), Some("packages/core/src/text.ts"));
    assert_eq!(found[2].line, Some(10));
}

#[test]
fn a_bots_finding_counts_only_on_the_current_candidate() {
    let (all, none) = (recorded(), BTreeSet::new());
    let entry = repo(ReviewBots::All);
    assert!(heard(&entry, "another commit", &all, &none, &BTreeSet::new()).is_empty());
}

/// CodeRabbit, on guia-la #195: a finding on a line the change does not show stands only in
/// the text of the review, after a list of its line comments.
#[test]
fn a_bots_review_counts_when_it_holds_a_finding_outside_the_diff() {
    let review = |body: String| Comment {
        place: Place::Review,
        login: "coderabbitai[bot]".into(),
        is_bot: true,
        belongs: false,
        commit: Some(HEAD.into()),
        body,
        ..owners()
    };
    let before = "é".repeat(5000);
    let finding = "Isolate APP_API_URL. ".repeat(200);
    let with = review(format!(
        "{before}<img alt=\"Outside diff\">{finding}{finding}Last."
    ));
    let older = review(format!("⚠️ Outside diff range comments (3)\n{finding}"));
    let prose = review("This looks outside diff scope.".into());
    let entry = repo(ReviewBots::All);
    let found = hears(
        &entry,
        &[with.clone(), older.clone(), prose, review(before)],
    );
    assert_eq!(found, [with, older]);
    // The excerpt starts at the outside-diff heading. A long section is marked as cut.
    assert!(found[0].excerpt().starts_with("alt=\"Outside diff\""));
    assert!(found[0].excerpt().ends_with("[cut by the factory]"));
    assert!(found[1].excerpt().ends_with(&finding));
    // It came while a round pushed the next candidate.
    let (none, later) = (BTreeSet::new(), "the next candidate");
    assert_eq!(
        heard(&entry, later, &found, &none, &BTreeSet::new()).len(),
        2
    );
    let answered = found.iter().flat_map(Comment::keys).collect();
    assert!(heard(&entry, later, &found, &none, &answered).is_empty());
}

/// CodeRabbit numbers its findings in hidden lines, as on guia-la #195. A finding it adds to a
/// review that was answered is open; its notes on the old ones are not.
#[test]
fn a_finding_added_to_an_answered_review_is_open() {
    let entry = repo(ReviewBots::All);
    let review = |findings: &str| {
        [Comment {
            place: Place::Review,
            login: "coderabbitai[bot]".into(),
            is_bot: true,
            belongs: false,
            commit: Some(HEAD.into()),
            body: format!("Summary\n<img alt=\"Outside diff\">\n{findings}"),
            ..owners()
        }]
    };
    let open = |all: &[Comment], answered: &BTreeSet<_>| {
        heard(&entry, HEAD, all, &BTreeSet::new(), answered).len()
    };
    let one = "Noon is wrong. <!-- cr-comment:v1:5299 -->";
    let two = "Midnight too. <!-- cr-comment:v1:77ab -->";
    let answered: BTreeSet<_> = review(one)[0].keys().into_iter().collect();
    assert_eq!(open(&review(one), &answered), 0);
    let fixed = format!("<s>{one}</s> Addressed in commit 1234.");
    assert_eq!(open(&review(&fixed), &answered), 0);
    let both = review(&format!("{fixed}\n{two}"));
    assert_eq!(open(&both, &answered), 1);
    // Both are answered then, also when the bot takes one away.
    let answered: BTreeSet<_> = both[0].keys().into_iter().collect();
    assert_eq!(open(&both, &answered), 0);
    assert_eq!(open(&review(two), &answered), 0);

    // Without numbers the findings cannot be told apart, so any edit of them is new. What
    // stands before them does not count.
    let plain = review("12-14: Noon is wrong.");
    let answered: BTreeSet<_> = plain[0].keys().into_iter().collect();
    let mut other = plain.clone();
    other[0].body = other[0].body.replace("Summary", "Another summary");
    assert_eq!(open(&other, &answered), 0);
    let more = review("12-14: Noon is wrong.\n20: Midnight too.");
    assert_eq!(open(&more, &answered), 1);
}

/// Qodo strikes its finding through once it is answered, on guia-la #195.
#[test]
fn a_bots_finding_that_it_edits_later_stays_answered() {
    let entry = repo(ReviewBots::All);
    let mut all = recorded();
    let answered: BTreeSet<_> = hears(&entry, &all).iter().flat_map(Comment::keys).collect();
    assert_eq!(answered.len(), 3);
    for c in &mut all {
        c.body = format!("<s>{}</s> Dismissed", c.body);
        c.updated_at = "2026-12-24T13:55:18Z".into();
    }
    assert!(heard(&entry, HEAD, &all, &BTreeSet::new(), &answered).is_empty());
}

/// GitHub names the kind of every author. Only a bot is a bot.
#[test]
fn an_author_that_is_neither_a_person_nor_a_bot_is_not_read() {
    let mut answers: Value = serde_json::from_str(RECORDED).unwrap();
    let path = format!("/repos/{REPO}/pulls/185/comments?per_page=100&page=1");
    let mut read = |kind: Value| {
        answers[&path][0]["user"]["type"] = kind;
        comments(&Recorded(answers.clone()), REPO, 185)
    };
    assert_eq!(read("Mannequin".into()).unwrap().len(), 9);
    let person = read("User".into()).unwrap();
    assert!(person.iter().any(|c| !c.is_bot));
    assert_eq!(hears(&repo(ReviewBots::All), &person).len(), 2);
    assert!(read(Value::Null).is_err());
}

/// Anybody can ask some bots to repeat a text; the answer is a reply with the bot's name.
/// The owner's own replies count.
#[test]
fn a_bots_reply_does_not_count_and_an_owners_does() {
    let mut all = recorded();
    for c in &mut all {
        c.reply_to = Some(1);
    }
    assert!(hears(&repo(ReviewBots::All), &all).is_empty());
    let reply = Comment {
        place: Place::Line,
        reply_to: Some(1),
        ..owners()
    };
    assert_eq!(hears(&repo(ReviewBots::None), &[reply]).len(), 1);
}

/// GitHub shows the token's owner the review they are still writing.
#[test]
fn an_unsent_review_is_not_read() {
    let mut answers: Value = serde_json::from_str(RECORDED).unwrap();
    let path = format!("/repos/{REPO}/pulls/185/reviews?per_page=100&page=1");
    let lines = format!("/repos/{REPO}/pulls/185/comments?per_page=100&page=1");
    answers[&lines][0]["pull_request_review_id"] = answers[&path][0]["id"].clone();
    let review = &mut answers[&path][0];
    review["state"] = "PENDING".into();
    review["submitted_at"] = Value::Null;
    let read = |answers: &Value| comments(&Recorded(answers.clone()), REPO, 185);
    assert_eq!(
        read(&answers).unwrap().len(),
        8,
        "without the review and its line comment"
    );
    // Any other review without its date cannot be read.
    answers[&path][0]["state"] = "COMMENTED".into();
    assert!(read(&answers).is_err());
}

#[test]
fn only_an_owner_counts_among_people() {
    let entry = repo(ReviewBots::None);
    assert_eq!(hears(&entry, &[owners()]).len(), 1);
    let stranger = Comment {
        login: "somebody".into(),
        ..owners()
    };
    // Somebody took the login after the owner gave it up.
    let taken = Comment {
        belongs: false,
        ..owners()
    };
    // A bot that carries an owner's name is still a bot.
    let disguised = Comment {
        is_bot: true,
        place: Place::Line,
        commit: Some(HEAD.into()),
        ..owners()
    };
    let empty = Comment {
        body: " \n".into(),
        ..owners()
    };
    assert!(hears(&entry, &[stranger, taken, disguised, empty]).is_empty());
}

/// The factory posts with an owner's token, so its own comments must not come back to it.
#[test]
fn the_factorys_own_and_answered_comments_are_left_out() {
    let entry = repo(ReviewBots::None);
    let (none, comment) = (BTreeSet::new(), owners());
    let own = BTreeSet::from([comment.id]);
    assert!(
        heard(
            &entry,
            HEAD,
            std::slice::from_ref(&comment),
            &own,
            &BTreeSet::new()
        )
        .is_empty()
    );
    // Ids of the three kinds of comment are counted apart.
    let on_line = Comment {
        place: Place::Line,
        ..owners()
    };
    assert_eq!(
        heard(&entry, HEAD, &[on_line], &own, &BTreeSet::new()).len(),
        1
    );

    let answered = BTreeSet::from_iter(comment.keys());
    assert!(
        heard(
            &entry,
            HEAD,
            std::slice::from_ref(&comment),
            &none,
            &answered
        )
        .is_empty()
    );
    let later = Comment {
        updated_at: "2026-12-24T13:00:00Z".into(),
        ..comment.clone()
    };
    // The edit of a review keeps its date.
    let edited = Comment {
        body: "Something else.".into(),
        ..comment
    };
    assert_eq!(
        heard(&entry, HEAD, &[later, edited], &none, &answered).len(),
        2
    );
}

/// A builder reads a long comment cut, but answering it answers the whole comment.
#[test]
fn a_long_comment_is_cut_between_characters_and_can_be_answered() {
    let (entry, none) = (repo(ReviewBots::None), BTreeSet::new());
    let long = [Comment {
        body: "é".repeat(5000),
        ..owners()
    }];
    let once = hears(&entry, &long);
    let read = once[0].excerpt();
    assert_eq!(read.chars().filter(|c| *c == 'é').count(), 4000);
    assert!(read.ends_with("[cut by the factory]"));
    let answered = BTreeSet::from_iter(once[0].keys());
    assert!(heard(&entry, HEAD, &long, &none, &answered).is_empty());
}

/// What the adapter reads from GitHub's fields decides who counts.
#[test]
fn replies_and_the_owners_standing_are_read_from_github() {
    let mut answers: Value = serde_json::from_str(RECORDED).unwrap();
    let path = format!("/repos/{REPO}/pulls/185/comments?per_page=100&page=1");
    let list = answers[&path].as_array().unwrap();
    let codex: Vec<usize> = (0..list.len())
        .filter(|&i| list[i]["user"]["login"] == CODEX)
        .collect();
    assert_eq!(codex.len(), 2);
    // Both are heard as they were recorded, so what is missing below is missing for a reason.
    let heard_in = |answers: &Value| {
        let all = comments(&Recorded(answers.clone()), REPO, 185).unwrap();
        let found = hears(&repo(ReviewBots::All), &all);
        found.into_iter().map(|c| c.login).collect::<Vec<_>>()
    };
    assert_eq!(heard_in(&answers), [QODO, CODEX, CODEX]);
    let list = answers[&path].as_array_mut().unwrap();
    // A bot's reply is not heard: anybody can ask some bots to say something.
    list[codex[0]]["in_reply_to_id"] = 5.into();
    // The other one as if the owner had written it.
    list[codex[1]]["user"] = serde_json::json!({ "login": "luandro", "id": 7, "type": "User" });
    let mut heard_as = |association: &str| {
        answers[&path][codex[1]]["author_association"] = association.into();
        heard_in(&answers)
    };
    assert_eq!(heard_as("OWNER"), [QODO, "luandro"]);
    assert_eq!(heard_as("NONE"), [QODO]);
}

#[test]
fn the_policy_hears_no_bot_unless_it_says_all() {
    let with = |line: &str| {
        Policy::parse(&format!(
            "version = 1\n[repos.\"a/b\"]\ndata_class = \"public\"\n{line}\n"
        ))
        .map(|p| p.repos["a/b"].review_bots)
    };
    assert_eq!(with("").unwrap(), ReviewBots::None);
    assert_eq!(with("review_bots = \"all\"").unwrap(), ReviewBots::All);
    assert!(with("review_bots = \"codex\"").is_err());
    assert!(with("review_bots = []").is_err());
    let shipped = Policy::parse(POLICY).unwrap();
    assert_eq!(shipped.repos[REPO].review_bots, ReviewBots::All);
}
