//! Part 07 fixture BU9 for the walking skeleton, and the Vitest JSON parser against a
//! report captured from a real Vitest run (`tests/fixtures/vitest-mixed.json`).

use verifier::runner::{self, DROP_IN, Plan, REPORT_IN, TestStatus};

const MIXED: &str = include_str!("fixtures/vitest-mixed.json");
const TOOLCHAIN: [&str; 3] = ["package.json", "pnpm-lock.yaml", "vitest.config.ts"];

fn checkout(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("package.json"),
        format!("{{\"scripts\":{{\"test\":\"{script}\"}}}}"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();
    dir
}

#[test]
fn parses_passed_failed_skipped_and_import_errors() {
    let base = checkout("vitest run");
    let plan = Plan::pin("pnpm vitest run", &TOOLCHAIN, base.path()).unwrap();
    let report = runner::parse(&plan, &plan.toolchain, 1, MIXED).unwrap();
    assert_eq!(
        report.tests["src/a.test.ts::dates formats"],
        TestStatus::Passed
    );
    assert!(
        matches!(&report.tests["src/a.test.ts::dates fails"], TestStatus::Failed(m) if m.contains("expected 1 to be 2"))
    );
    assert_eq!(
        report.tests["src/a.test.ts::dates skipped"],
        TestStatus::Skipped
    );
    assert!(report.file_errors["src/b.test.ts"].contains("Cannot find module"));
    assert!(runner::parse(&plan, &plan.toolchain, 1, "not a report").is_none());
    let line = plan.shell_line();
    assert!(line.starts_with("pnpm vitest run --pool=forks"), "{line}");
    for needed in [
        format!("--execArgv=--require={DROP_IN}"),
        format!("--reporter=json --outputFile={REPORT_IN}"),
    ] {
        assert!(line.contains(&needed), "{line}");
    }
}

/// BU9: the candidate changes the test command in package.json. The verifier still runs
/// the pinned command, and the candidate's evidence is not comparable.
#[test]
fn bu9_changed_test_command_is_not_comparable() {
    let base = checkout("vitest run");
    let plan = Plan::pin("pnpm vitest run", &TOOLCHAIN, base.path()).unwrap();
    let candidate = checkout("vitest run --passWithNoTests src/only-mine");
    let toolchain = runner::toolchain_hash(candidate.path(), &plan.toolchain_files).unwrap();
    let report = runner::parse(&plan, &toolchain, 0, MIXED).unwrap();
    assert_eq!(
        report.command, "pnpm vitest run",
        "the pinned command, not the candidate's"
    );
    assert!(
        runner::comparable(&plan, &report)
            .unwrap_err()
            .contains("changed the test toolchain")
    );

    let same =
        runner::toolchain_hash(checkout("vitest run").path(), &plan.toolchain_files).unwrap();
    let report = runner::parse(&plan, &same, 0, MIXED).unwrap();
    assert!(runner::comparable(&plan, &report).is_ok());
}
