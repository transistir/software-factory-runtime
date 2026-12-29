//! The gate report (spec part 07, G2 and the test list rule), walking skeleton slice of
//! M2-07: GREEN, RED or MISCONFIGURED. Only GREEN is a pass.

use serde::Serialize;

use crate::runner::{Plan, Report, TestStatus, comparable};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "gate", content = "reasons", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Gate {
    Green,
    Red(Vec<String>),
    Misconfigured(String),
}

/// Whether a report can be read as evidence at all.
fn sound(plan: &Plan, report: &Report) -> Result<(), String> {
    comparable(plan, report)?;
    if report.tests.values().all(|s| *s == TestStatus::Skipped) && report.file_errors.is_empty() {
        return Err("no tests ran".into());
    }
    let failing = report
        .tests
        .values()
        .any(|s| matches!(s, TestStatus::Failed(_)))
        || !report.file_errors.is_empty();
    if failing == (report.exit_code == 0) {
        return Err(format!(
            "the runner's exit code {} disagrees with its report",
            report.exit_code
        ));
    }
    Ok(())
}

/// Whether the whole pinned suite passed on one tree, without comparison to another.
pub fn suite(plan: &Plan, report: Option<&Report>) -> Gate {
    let Some(report) = report else {
        return Gate::Misconfigured("no readable runner report".into());
    };
    if let Err(why) = sound(plan, report) {
        return Gate::Misconfigured(why);
    }
    verdict(failures(report).collect())
}

fn failures(report: &Report) -> impl Iterator<Item = String> {
    report
        .tests
        .iter()
        .filter_map(|(id, status)| match status {
            TestStatus::Failed(message) => Some(format!("{id}: fails: {message}")),
            _ => None,
        })
        .chain(
            report
                .file_errors
                .iter()
                .map(|(file, message)| format!("{file}: does not load: {message}")),
        )
}

fn verdict(reasons: Vec<String>) -> Gate {
    if reasons.is_empty() {
        Gate::Green
    } else {
        Gate::Red(reasons)
    }
}

/// G2: the full pinned suite passes on the candidate, and every test in scope on the
/// base still runs and passes. A missing report, a report from another plan or
/// toolchain, or a report that contradicts its exit code is MISCONFIGURED.
pub fn gate(plan: &Plan, base: Option<&Report>, candidate: Option<&Report>) -> Gate {
    let (Some(base), Some(cand)) = (base, candidate) else {
        return Gate::Misconfigured("no readable runner report".into());
    };
    for (which, report) in [("base", base), ("candidate", cand)] {
        if let Err(e) = sound(plan, report) {
            return Gate::Misconfigured(format!("{which}: {e}"));
        }
    }
    let mut reasons = Vec::new();
    for (id, before) in &base.tests {
        match (before, cand.tests.get(id)) {
            (_, None) => reasons.push(format!("{id}: removed")),
            (TestStatus::Passed | TestStatus::Failed(_), Some(TestStatus::Skipped)) => {
                reasons.push(format!("{id}: newly skipped"))
            }
            _ => {}
        }
    }
    reasons.extend(failures(cand));
    verdict(reasons)
}
