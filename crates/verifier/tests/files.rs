//! Naming test files for the runner. The names come from the candidate, so they are untrusted.

use std::process::Command;

use verifier::runner::Plan;

/// A plan whose "runner" prints every argument it gets, one per NUL, so the test reads what
/// a real shell made of the line.
fn plan() -> Plan {
    Plan {
        command: "printf '%s\\0'".into(),
        toolchain_files: vec![],
        toolchain: "t1".into(),
    }
}

fn arguments(line: &str, cwd: &std::path::Path) -> Vec<String> {
    let out = Command::new("sh")
        .args(["-c", line])
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let args = String::from_utf8(out.stdout).unwrap();
    args.split_terminator('\0').map(str::to_owned).collect()
}

#[test]
fn named_test_files_reach_the_runner_as_they_are_and_as_paths_only() {
    let dir = tempfile::tempdir().unwrap();
    let names = [
        "src/a.test.ts",
        "-x.test.ts",
        "--config=evil.test.ts",
        "src/routes/[id].test.ts",
        "it's $(touch ran) `touch ran`; touch ran &.test.ts",
        "two\nlines\n'; touch ran; '.test.ts",
    ]
    .map(String::from);
    let args = arguments(&plan().shell_line_for(&names).unwrap(), dir.path());
    assert!(
        !dir.path().join("ran").exists(),
        "a file name ran a command"
    );
    // The flags of the whole-suite line come first; then each file as an absolute path,
    // which no runner reads as an option.
    let flags = arguments(&plan().shell_line(), dir.path()).len();
    let want: Vec<String> = names.iter().map(|n| format!("/work/{n}")).collect();
    assert_eq!(args[flags..], want[..]);
}

#[test]
fn a_name_that_is_not_a_plain_path_in_the_tree_is_refused() {
    for name in [
        "",
        "/etc/a.test.ts",
        "../a.test.ts",
        "src/../../a.test.ts",
        "./a.test.ts",
        "a\0.test.ts",
    ] {
        assert!(
            plan().shell_line_for(&[name.into()]).is_err(),
            "{name:?} was accepted"
        );
    }
}
