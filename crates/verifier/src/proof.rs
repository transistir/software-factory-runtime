//! The proof report for bugs (spec part 07, G1), walking skeleton slice of M2-07. The
//! reproducing tests run on the base with the candidate's test files added, and on the
//! candidate, each in a throwaway verifier sandbox.

use serde::Serialize;

use crate::runner::{Plan, Report, TestStatus, comparable};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "proof", content = "reason", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Proof {
    /// A new test fails on the base, and all of them pass on the candidate.
    Proven,
    /// No new test fails on the base, or one does not pass on the candidate.
    Failed(String),
    /// Fails on the base for an unrelated reason, such as an import error.
    Unproven(String),
    Misconfigured(String),
}

/// `repro` names the candidate's new tests as `file::full name`. All of them must pass on
/// the candidate, and at least one must fail on the base: that one
/// reproduces the bug. The others may pass on the base, because a good fix also adds
/// tests for behaviour that must stay as it was.
///
/// Any failure of a test that loaded counts, not only a failed assertion, because a bug may
/// be a crash. A new test that calls a function the base lacks therefore also counts; the
/// person who merges judges whether the test shows the reported bug.
pub fn proof(
    plan: &Plan,
    base: Option<&Report>,
    candidate: Option<&Report>,
    repro: &[String],
) -> Proof {
    let (Some(base), Some(cand)) = (base, candidate) else {
        return Proof::Misconfigured("no readable runner report".into());
    };
    if repro.is_empty() {
        return Proof::Misconfigured("no reproducing test named".into());
    }
    if let Err(e) = comparable(plan, cand) {
        return Proof::Misconfigured(e);
    }
    let mut reproduced = false;
    let mut passes = None;
    let mut unproven = None;
    for id in repro {
        if cand.tests.get(id) != Some(&TestStatus::Passed) {
            return Proof::Failed(format!("{id} does not pass on the candidate"));
        }
        let file = id.split("::").next().unwrap_or_default();
        if let Some(error) = base.file_errors.get(file) {
            unproven = Some(format!("{id} does not load on the base: {error}"));
            continue;
        }
        match base.tests.get(id) {
            Some(TestStatus::Failed(_)) => reproduced = true,
            Some(TestStatus::Passed) => passes = Some(format!("{id} passes on the base")),
            Some(TestStatus::Skipped) | None => {
                unproven = Some(format!("{id} did not run on the base"));
            }
        }
    }
    match (reproduced, unproven, passes) {
        (true, _, _) => Proof::Proven,
        (false, Some(why), _) => Proof::Unproven(why),
        (false, None, Some(why)) => Proof::Failed(why),
        (false, None, None) => Proof::Misconfigured("no reproducing test named".into()),
    }
}
