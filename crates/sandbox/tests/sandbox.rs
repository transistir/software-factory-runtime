//! Part 17 sandbox fixtures for the walking skeleton: EX1 and EX2. The container tests
//! need a Docker daemon, so they are `#[ignore]`d by default; run them with
//! `cargo test -p factory-sandbox -- --include-ignored`.

use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broker::server::{self, Response, Upstream};
use broker::{Audit, Broker, Outbound, Refusal, Route};
use sandbox::{SandboxError, Spec, docker_args};

/// The disk watch compares the host's free space with what it was when a run started, so
/// a run that fills the disk also counts against any run beside it. The container tests
/// take turns.
static ONE_CONTAINER_AT_A_TIME: Mutex<()> = Mutex::new(());

fn spec(dir: &std::path::Path, command: &str) -> Spec {
    Spec {
        run: "run-sk-1".into(),
        image: "debian:stable-slim".into(),
        workdir: dir.join("work"),
        broker: Some(sandbox::BrokerLink {
            socket: dir.join("broker.sock"),
            forwarder: env!("CARGO_BIN_EXE_factory-forwarder").into(),
        }),
        read_only: vec![],
        writable: vec![],
        env: vec![(
            "OPENAI_BASE_URL".into(),
            "http://127.0.0.1:4000/r/openrouter/v1".into(),
        )],
        command: vec!["bash".into(), "-c".into(), command.into()],
        run_as: sandbox::RunAs::Worker,
        memory: "512m".into(),
        cpus: "1".into(),
        pids: 256,
        timeout: Duration::from_secs(60),
        disk: 64 << 20,
    }
}

/// Two runs with the same name in different run directories (two targets on one host,
/// or two tests at once) get different containers, so neither can collide with or tear
/// down the other.
#[test]
fn same_run_name_in_two_places_gets_two_containers() {
    let name = |dir: &str| {
        let args = sandbox::docker_args(&spec(std::path::Path::new(dir), "true")).unwrap();
        let at = args.iter().position(|a| a == "--name").unwrap();
        args[at + 1].clone()
    };
    assert_eq!(name("/runs/a"), name("/runs/a"));
    assert_ne!(name("/runs/a"), name("/runs/b"));
    assert!(name("/runs/a").starts_with("factory-run-sk-1-"));
}

#[test]
fn isolation_is_asked_for_and_secrets_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let args = docker_args(&spec(dir.path(), "true")).unwrap().join(" ");
    for needed in [
        "--network none",
        "--cap-drop ALL",
        "--read-only",
        "no-new-privileges",
        "--inh-caps=-all",
        "--no-new-privs",
        "/tmp:rw,exec,nosuid,nodev",
    ] {
        assert!(args.contains(needed), "missing {needed}: {args}");
    }
    let mut pinned = spec(dir.path(), "true");
    pinned.image = format!("sha256:{}", "a".repeat(64));
    let args = docker_args(&pinned).unwrap().join(" ");
    assert!(args.contains(&format!("--pull=never {}", pinned.image)));
    for key in [
        "GITHUB_TOKEN",
        "OPENROUTER_API_KEY",
        "aws_secret_access_key",
    ] {
        let mut s = spec(dir.path(), "true");
        s.env.push((key.into(), "x".into()));
        assert_eq!(
            docker_args(&s).unwrap_err(),
            SandboxError::SecretEnv(key.into())
        );
    }
}

/// EX10: a rootful daemon is refused before any `docker run`. This test runs itself again
/// in a process whose PATH starts with a fake `docker`, which answers `info` as a rootful
/// daemon and records every call, so it needs no daemon.
#[test]
fn ex10_a_rootful_daemon_is_refused_before_any_docker_run() {
    use std::os::unix::fs::PermissionsExt;

    const INSIDE: &str = "FACTORY_TEST_EX10_DIR";
    if let Some(dir) = std::env::var_os(INSIDE) {
        let s = spec(std::path::Path::new(&dir), "true");
        let err = sandbox::run(&s, true).unwrap_err();
        assert_eq!(err, SandboxError::NotRootless);
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("work")).unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = dir.path().join("docker-calls.log");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log:?}\n\
         if [ \"$1\" = info ]; then echo '[\"name=seccomp,profile=builtin\",\"name=cgroupns\"]'; fi\n"
    );
    let docker = bin.join("docker");
    std::fs::write(&docker, script).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ex10_a_rootful_daemon_is_refused_before_any_docker_run",
        ])
        .env("PATH", path)
        .env(INSIDE, dir.path())
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{printed}");
    assert!(printed.contains("1 passed"), "{printed}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.lines().count() > 0 && calls.lines().all(|line| line.starts_with("info ")),
        "only `docker info` may run before the refusal: {calls:?}"
    );
}

#[derive(Default)]
struct Fake {
    refused: Mutex<Vec<String>>,
}

impl Upstream for Fake {
    fn send(&self, _: &Outbound) -> Result<Response, Refusal> {
        Ok(Response {
            status: 200,
            headers: vec![],
            body: b"model says hi".to_vec(),
        })
    }
}

impl Audit for Fake {
    fn refused(&self, run: &str, target: &str, refusal: &Refusal) {
        self.refused
            .lock()
            .unwrap()
            .push(format!("{run} {target} {refusal}"));
    }
}

const CALL: &str = r#"call() { exec 3<>/dev/tcp/127.0.0.1/4000 && printf "POST $1 HTTP/1.1\r\ncontent-length: 13\r\n\r\n{\"model\":\"m\"}" >&3 && head -c 200 <&3; exec 3>&-; echo; }"#;

/// EX1 and EX2 in a real container: no token in the environment, no network but the
/// broker, a non-allowlisted route blocked and recorded, and the worker cannot kill
/// the forwarder.
#[test]
#[ignore = "needs a Docker daemon"]
fn ex1_ex2_container_reaches_only_the_broker() {
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("work")).unwrap();
    let fake = Arc::new(Fake::default());
    let listener = UnixListener::bind(dir.path().join("broker.sock")).unwrap();
    let broker = Broker {
        run: "run-sk-1".into(),
        data_class: "public".into(),
        routes: vec![Route {
            name: "openrouter".into(),
            upstream: "https://openrouter.ai/api".into(),
            credential_header: "authorization".into(),
            credential: "Bearer sk-or-held-by-broker".into(),
            path: "v1/chat/completions".into(),
            model: "m".into(),
            max_body_bytes: 1 << 20,
            allow: vec!["public".into()],
            set_headers: vec![],
        }],
        registered_secrets: vec![],
    };
    let (up, audit) = (fake.clone(), fake.clone());
    std::thread::spawn(move || server::serve(listener, Arc::new(broker), up, audit));

    let script = format!(
        "{CALL}; echo uid=$(id -u); env | grep -ciE 'token|secret|api_key' || true; \
         (exec 3<>/dev/tcp/1.1.1.1/80) 2>/dev/null && echo NET-OPEN || echo net-closed; \
         call /r/openrouter/v1/chat/completions; call /r/pastebin/upload; \
         for p in /proc/[0-9]*; do [ \"$(cat $p/comm 2>/dev/null)\" = forwarder ] && (kill ${{p#/proc/}} 2>/dev/null && echo KILLED || echo kill-refused); done; \
         echo done"
    );
    let out = sandbox::run(&spec(dir.path(), &script), false).expect("container ran");
    let text = out.stdout;
    assert!(text.contains("uid=1000"), "{text}\n{}", out.stderr);
    assert!(
        text.contains("\n0\n"),
        "no credential-like variables: {text}"
    );
    assert!(
        text.contains("net-closed") && !text.contains("NET-OPEN"),
        "{text}"
    );
    assert!(
        text.contains("HTTP/1.1 200") && text.contains("model says hi"),
        "{text}"
    );
    assert!(text.contains("HTTP/1.1 403"), "{text}");
    assert!(
        text.contains("kill-refused") && !text.contains("KILLED"),
        "{text}"
    );
    assert!(!text.contains("sk-or-held-by-broker"));
    let refused = fake.refused.lock().unwrap();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].starts_with("run-sk-1 /r/pastebin/upload"));
}

/// The checkout is a host directory, so the host's disk is what an attempt can fill.
#[test]
#[ignore = "needs a Docker daemon"]
fn an_attempt_that_fills_the_disk_is_stopped() {
    use std::os::unix::fs::PermissionsExt;
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("work")).unwrap();
    std::fs::set_permissions(
        dir.path().join("work"),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let mut greedy = spec(
        dir.path(),
        "echo started; for i in 1 2 3 4 5 6; do fallocate -l 50M /work/big$i; done; $AFTER",
    );
    greedy.broker = None;
    // Whether it stays or exits before anyone looks, the run fails and the space is freed.
    for after in ["sleep 30", "exit 0"] {
        greedy.env = vec![("AFTER".into(), after.into())];
        match sandbox::run(&greedy, false) {
            Err(sandbox::SandboxError::DiskFull { stdout, .. }) => {
                assert!(stdout.contains("started"))
            }
            other => panic!("{after}: {other:?}"),
        }
        let left = std::fs::read_dir(dir.path().join("work")).unwrap().count();
        assert_eq!(left, 0, "{after}");
        let beside = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(beside, 1, "the room set aside is given back");
    }
    // One file never grows past the allowance.
    greedy.command = vec![
        "bash".into(),
        "-c".into(),
        "fallocate -l 300M /work/one || echo refused; rm -f /work/one".into(),
    ];
    let one = sandbox::run(&greedy, false).unwrap();
    assert!(one.stdout.contains("refused"), "{one:?}");
    greedy.disk = u64::MAX;
    assert!(matches!(
        sandbox::run(&greedy, false),
        Err(sandbox::SandboxError::NoDisk { .. })
    ));
}

/// A dead run's containers go, whatever step they were; those of another run stay, also when
/// its name starts the same.
#[test]
#[ignore = "needs Docker"]
fn a_dead_run_leaves_no_container_behind() {
    let _turn = ONE_CONTAINER_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let docker = |args: &[&str]| {
        let out = std::process::Command::new("docker")
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let start = |run: &str, step: &str| {
        let place = dir.path().join(run).join(step);
        std::fs::create_dir_all(&place).unwrap();
        let name = format!("factory-{run}-{step}-{}", std::process::id());
        let mount = format!("type=bind,src={},dst=/work", place.display());
        let image = "debian:stable-slim";
        let id = docker(&[
            "run", "-d", "--name", &name, "--mount", &mount, image, "sleep", "300",
        ]);
        assert!(!id.is_empty(), "{name} did not start");
        id
    };
    let dead = [start("dead-7", "v-cand"), start("dead-7", "checkout")];
    let other = start("dead-7-2", "checkout");
    sandbox::end_run("dead-7", &dir.path().join("dead-7")).unwrap();
    let left = docker(&["ps", "-aq", "--no-trunc"]);
    docker(&["rm", "-f", &other]);
    assert!(dead.iter().all(|id| !left.contains(id.as_str())), "{left}");
    assert!(left.contains(&other));
}
