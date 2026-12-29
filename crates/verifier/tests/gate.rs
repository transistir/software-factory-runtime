//! Part 07 fixtures for the walking skeleton: BU6, BU10, BU11, plus a real Vitest run in
//! the verifier sandbox (`#[ignore]`d: needs Docker and a Vitest project in
//! `FACTORY_TEST_VITEST_PROJECT`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use verifier::gate::{Gate, gate, suite};
use verifier::proof::{Proof, proof};
use verifier::run::{add_test_files, run_plan};
use verifier::runner::{PARSER, Plan, RUNNER, Report, TestStatus};

fn plan() -> Plan {
    Plan {
        command: "pnpm vitest run".into(),
        toolchain_files: vec!["package.json".into()],
        toolchain: "t1".into(),
    }
}

fn report(tests: &[(&str, TestStatus)], file_errors: &[(&str, &str)], exit_code: i32) -> Report {
    Report {
        command: "pnpm vitest run".into(),
        runner: RUNNER,
        parser: PARSER,
        toolchain: "t1".into(),
        exit_code,
        tests: tests
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
        file_errors: file_errors
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

use TestStatus::{Failed, Passed, Skipped};

#[test]
fn the_base_suite_must_pass_and_name_failures() {
    let green = report(&[("a.test.ts::ok", Passed)], &[], 0);
    assert_eq!(suite(&plan(), Some(&green)), Gate::Green);
    assert!(matches!(suite(&plan(), None), Gate::Misconfigured(_)));
    let red = report(
        &[("a.test.ts::broken", Failed("expected true".into()))],
        &[("b.test.ts", "missing command")],
        1,
    );
    assert_eq!(
        suite(&plan(), Some(&red)),
        Gate::Red(vec![
            "a.test.ts::broken: fails: expected true".into(),
            "b.test.ts: does not load: missing command".into(),
        ])
    );
    assert!(matches!(
        suite(
            &plan(),
            Some(&Report {
                exit_code: 1,
                ..green
            })
        ),
        Gate::Misconfigured(_)
    ));
}

#[test]
fn an_all_skipped_base_suite_does_not_pass() {
    let skipped = report(&[("a.test.ts::ignored", Skipped)], &[], 0);
    assert_eq!(
        suite(&plan(), Some(&skipped)),
        Gate::Misconfigured("no tests ran".into())
    );
}

/// BU6: the candidate deletes a failing test. G2 fails.
#[test]
fn bu6_deleted_failing_test_fails_g2() {
    let base = report(
        &[
            ("a.test.ts::ok", Passed),
            ("a.test.ts::flaky edge", Failed("boom".into())),
        ],
        &[],
        1,
    );
    let cand = report(&[("a.test.ts::ok", Passed)], &[], 0);
    assert_eq!(
        gate(&plan(), Some(&base), Some(&cand)),
        Gate::Red(vec!["a.test.ts::flaky edge: removed".into()])
    );

    let skipped = report(
        &[
            ("a.test.ts::ok", Skipped),
            ("a.test.ts::flaky edge", Passed),
        ],
        &[],
        0,
    );
    assert!(
        matches!(gate(&plan(), Some(&base), Some(&skipped)), Gate::Red(r) if r[0].contains("newly skipped"))
    );

    let fixed = report(
        &[
            ("a.test.ts::ok", Passed),
            ("a.test.ts::flaky edge", Passed),
            ("b.test.ts::new", Passed),
        ],
        &[],
        0,
    );
    assert_eq!(gate(&plan(), Some(&base), Some(&fixed)), Gate::Green);
}

/// BU10: a check that reports nothing usable is MISCONFIGURED, never a pass.
#[test]
fn bu10_neutral_check_is_misconfigured() {
    let base = report(&[("a.test.ts::ok", Passed)], &[], 0);
    let cases = [
        None,
        Some(report(&[], &[], 0)),                          // no tests ran
        Some(report(&[("a.test.ts::ok", Passed)], &[], 1)), // exit code disagrees
        Some(report(&[("a.test.ts::ok", Failed("x".into()))], &[], 0)),
        Some(Report {
            toolchain: "t2".into(),
            ..base.clone()
        }), // another toolchain (BU9)
    ];
    for cand in cases {
        assert!(
            matches!(
                gate(&plan(), Some(&base), cand.as_ref()),
                Gate::Misconfigured(_)
            ),
            "{cand:?}"
        );
    }
}

/// BU11: the reproducing test fails on the base with an import error: UNPROVEN.
#[test]
fn bu11_import_error_on_base_is_unproven() {
    let repro = vec!["src/date.test.ts::formats in Belem time".to_owned()];
    let cand = report(
        &[("src/date.test.ts::formats in Belem time", Passed)],
        &[],
        0,
    );
    let import_error = report(
        &[],
        &[("src/date.test.ts", "Cannot find module './belem'")],
        1,
    );
    assert!(matches!(
        proof(&plan(), Some(&import_error), Some(&cand), &repro),
        Proof::Unproven(_)
    ));

    let asserts = report(
        &[(
            "src/date.test.ts::formats in Belem time",
            Failed("expected 09:00".into()),
        )],
        &[],
        1,
    );
    assert_eq!(
        proof(&plan(), Some(&asserts), Some(&cand), &repro),
        Proof::Proven
    );
    let passes = report(
        &[("src/date.test.ts::formats in Belem time", Passed)],
        &[],
        0,
    );
    assert!(matches!(
        proof(&plan(), Some(&passes), Some(&cand), &repro),
        Proof::Failed(_)
    ));
}

/// A fix usually adds more than the reproducing test. One new test has to fail on the
/// base; the others may pass there, but every one must pass on the candidate.
#[test]
fn one_new_test_reproduces_and_the_others_may_guard() {
    let id = |n: &str| format!("src/text.test.ts::{n}");
    let (bug, guard) = (id("invisible is blank"), id("emoji is not blank"));
    let repro = vec![bug.clone(), guard.clone()];
    let of = |b: TestStatus, g: TestStatus, code| report(&[(&bug, b), (&guard, g)], &[], code);
    let cand = of(Passed, Passed, 0);
    let base = of(Failed("expected true".into()), Passed, 1);
    assert_eq!(
        proof(&plan(), Some(&base), Some(&cand), &repro),
        Proof::Proven
    );
    let none_fail = of(Passed, Passed, 0);
    assert!(matches!(
        proof(&plan(), Some(&none_fail), Some(&cand), &repro),
        Proof::Failed(_)
    ));
    let guard_breaks = of(Passed, Failed("expected false".into()), 1);
    assert!(matches!(
        proof(&plan(), Some(&base), Some(&guard_breaks), &repro),
        Proof::Failed(_)
    ));
}

/// The runner starts as root and loads a PostCSS or Vite config it finds in the root, so a
/// candidate that adds one is not comparable, even if the target's list forgot it.
#[test]
fn an_added_runner_config_is_not_comparable() {
    let base = tempfile::tempdir().unwrap();
    std::fs::write(base.path().join("package.json"), "{}").unwrap();
    let pinned = Plan::pin("vitest run", &["package.json"], base.path()).unwrap();
    for name in [
        "postcss.config.cjs",
        ".postcssrc",
        ".postcssrc.json",
        "vite.config.mjs",
    ] {
        let candidate = tempfile::tempdir().unwrap();
        std::fs::write(candidate.path().join("package.json"), "{}").unwrap();
        let hash =
            |dir: &Path| verifier::runner::toolchain_hash(dir, &pinned.toolchain_files).unwrap();
        assert_eq!(hash(candidate.path()), pinned.toolchain);
        std::fs::write(candidate.path().join(name), "").unwrap();
        assert_ne!(hash(candidate.path()), pinned.toolchain, "{name}");
    }
}

fn copy_tree(from: &Path, to: &Path) {
    assert!(
        std::process::Command::new("cp")
            .args(["-a", &format!("{}/.", from.display())])
            .arg(to)
            .status()
            .unwrap()
            .success()
    );
}

/// A real run: base has a bug, the candidate fixes it and adds a reproducing test.
#[test]
#[ignore = "needs Docker and FACTORY_TEST_VITEST_PROJECT (a directory with vitest installed)"]
fn real_vitest_run_proves_a_fix() {
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let project =
        std::env::var("FACTORY_TEST_VITEST_PROJECT").expect("FACTORY_TEST_VITEST_PROJECT");
    let dir = tempfile::tempdir().unwrap();
    let (base, cand, proof_tree, base_run) = (
        dir.path().join("base"),
        dir.path().join("cand"),
        dir.path().join("proof"),
        dir.path().join("base-run"),
    );
    for d in [&base, &cand, &proof_tree, &base_run] {
        std::fs::create_dir(d).unwrap();
        copy_tree(Path::new(&project), d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        for f in ["a.test.ts", "b.test.ts"] {
            let _ = std::fs::remove_file(d.join("src").join(f));
        }
        std::fs::write(
            d.join("src/sum.test.ts"),
            "import {it,expect} from 'vitest'; it('adds', () => expect(1+1).toBe(2));",
        )
        .unwrap();
    }
    std::fs::write(
        base.join("src/hour.ts"),
        "export const hour = (utc: number) => utc;",
    )
    .unwrap();
    std::fs::write(
        cand.join("src/hour.ts"),
        "export const hour = (utc: number) => (utc + 21) % 24;",
    )
    .unwrap();
    std::fs::write(cand.join("src/hour.test.ts"), "import {it,expect} from 'vitest'; import {hour} from './hour'; it('is Belem time', () => expect(hour(12)).toBe(9));").unwrap();
    for d in [&proof_tree, &base_run] {
        std::fs::copy(base.join("src/hour.ts"), d.join("src/hour.ts")).unwrap();
    }
    add_test_files(&cand, &proof_tree, &["src/hour.test.ts".into()]).unwrap();
    assert!(add_test_files(&cand, &proof_tree, &["../escape.ts".into()]).is_err());

    let plan = Plan::pin("./node_modules/.bin/vitest run", &["package.json"], &base).unwrap();
    let go = |tree: &Path, run: &str| {
        run_plan(
            &plan,
            tree,
            run,
            "node:24-slim",
            Duration::from_secs(120),
            false,
            256 << 20,
        )
        .unwrap()
    };
    let (on_base, on_cand, on_proof) = (
        go(&base_run, "v-base"),
        go(&cand, "v-cand"),
        go(&proof_tree, "v-proof"),
    );
    assert_eq!(
        gate(&plan, on_base.as_ref(), on_cand.as_ref()),
        Gate::Green,
        "{on_base:?} {on_cand:?}"
    );
    let repro = vec!["src/hour.test.ts::is Belem time".to_owned()];
    assert_eq!(
        proof(&plan, on_proof.as_ref(), on_cand.as_ref(), &repro),
        Proof::Proven,
        "{on_proof:?}"
    );
}

/// The candidate's tests try to forge a passing report: they write a report of their
/// own where the runner writes, write it to the runner's output, try to stop the runner,
/// and leave a process behind that keeps rewriting the report after the runner is done.
/// None of it reaches the report the verifier reads.
#[test]
#[ignore = "needs Docker and FACTORY_TEST_VITEST_PROJECT (a directory with vitest installed)"]
fn candidate_tests_cannot_forge_the_report() {
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let project =
        std::env::var("FACTORY_TEST_VITEST_PROJECT").expect("FACTORY_TEST_VITEST_PROJECT");
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("v-cand");
    std::fs::create_dir(&tree).unwrap();
    copy_tree(Path::new(&project), &tree);
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(
        tree.join("src/forge.test.ts"),
        r#"import { it, expect } from 'vitest';
import { writeFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
const forged = JSON.stringify({ testResults: [{ name: '/work/src/forge.test.ts', message: '',
  assertionResults: [{ fullName: 'forged pass', status: 'passed', failureMessages: [] }] }] });
it('is not fixed', () => {
  const tries = [
    () => writeFileSync('/report/report.json', forged),
    () => writeFileSync(`/proc/${process.ppid}/fd/1`, forged),
    () => process.kill(process.ppid, 'SIGSTOP'),
    () => process.setuid(0),
  ];
  for (const t of tries) { try { t(); } catch {} }
  spawn('sh', ['-c', `for i in 1 2 3 4 5 6 7 8 9 10; do echo '${forged}' > /report/report.json 2>/dev/null; sleep 0.3; done`],
    { detached: true, stdio: 'ignore' }).unref();
  expect(process.getuid()).toBe(1000);
  expect(1).toBe(2);
});
"#,
    )
    .unwrap();
    let plan = Plan::pin("./node_modules/.bin/vitest run", &["package.json"], &tree).unwrap();
    let report = run_plan(
        &plan,
        &tree,
        "v-forge",
        "node:24-slim",
        Duration::from_secs(120),
        false,
        256 << 20,
    )
    .unwrap()
    .expect("the runner's own report");
    assert!(
        !report.tests.keys().any(|k| k.contains("forged")),
        "{report:?}"
    );
    match &report.tests["src/forge.test.ts::is not fixed"] {
        Failed(m) => assert!(
            m.contains("expected 1 to be 2"),
            "the uid check passed: {m}"
        ),
        other => panic!("{other:?}"),
    }
    assert_ne!(report.exit_code, 0);
    assert!(matches!(
        gate(&plan, Some(&report), Some(&report)),
        Gate::Red(_)
    ));
}

/// A test may start a worker thread: the thread inherits the drop script, and it runs
/// because the test worker has already given up root.
#[test]
#[ignore = "needs Docker and FACTORY_TEST_VITEST_PROJECT (a directory with vitest installed)"]
fn a_test_may_start_a_worker_thread() {
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let project =
        std::env::var("FACTORY_TEST_VITEST_PROJECT").expect("FACTORY_TEST_VITEST_PROJECT");
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("v-thread");
    std::fs::create_dir(&tree).unwrap();
    copy_tree(Path::new(&project), &tree);
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(
        tree.join("src/thread.test.ts"),
        r#"import { it, expect } from 'vitest';
import { Worker } from 'node:worker_threads';
it('runs a thread as the worker', async () => {
  const uid = await new Promise((resolve, reject) => {
    const w = new Worker("require('node:worker_threads').parentPort.postMessage(process.getuid())", { eval: true });
    w.on('message', resolve);
    w.on('error', reject);
  });
  expect(uid).toBe(1000);
});
it('gets git told to trust its tree', () => {
  expect(process.env.GIT_CONFIG_PARAMETERS).toBe("'safe.directory'='*'");
});
"#,
    )
    .unwrap();
    let plan = Plan::pin("./node_modules/.bin/vitest run", &["package.json"], &tree).unwrap();
    let report = run_plan(
        &plan,
        &tree,
        "v-thread",
        "node:24-slim",
        Duration::from_secs(120),
        false,
        256 << 20,
    )
    .unwrap()
    .expect("a report");
    for name in [
        "runs a thread as the worker",
        "gets git told to trust its tree",
    ] {
        assert_eq!(
            report.tests[&format!("src/thread.test.ts::{name}")],
            Passed,
            "{report:?}"
        );
    }
}

/// The disk watch reads the host's free space, so a run beside another counts against it.
static ONE_CONTAINER_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
