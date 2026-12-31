//! The OpenCode adapter for the walking skeleton. The container test needs Docker and
//! a pinned OpenCode binary in `FACTORY_TEST_OPENCODE`, so it is `#[ignore]`d.

use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adapters::harness::{self, Attempt, Outcome};
use broker::server::{self, Response, Upstream};
use broker::{Audit, Broker, Outbound, Refusal, Route};
use policy::Policy;
use policy::role::Role;

const POLICY: &str = include_str!("../../../policy/factory.toml");

fn attempt(dir: &std::path::Path) -> Attempt {
    let policy = Policy::parse(POLICY).unwrap();
    let build = policy
        .build
        .expect("policy names the skeleton's harness and model");
    Attempt {
        run: "run-sk-h1".into(),
        image: "debian:stable-slim".into(),
        workdir: dir.join("work"),
        broker_socket: dir.join("broker.sock"),
        forwarder: std::env::var("FACTORY_TEST_FORWARDER")
            .unwrap_or_default()
            .into(),
        opencode: std::env::var("FACTORY_TEST_OPENCODE")
            .unwrap_or_default()
            .into(),
        scratch: dir.to_owned(),
        route: build.route,
        model: build.model,
        prompt: "Say done.".into(),
        timeout: Duration::from_secs(120),
        // The task is tiny, and a CI runner has less free disk than a factory host.
        disk: 256 << 20,
    }
}

#[test]
fn config_points_only_at_the_broker_and_holds_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let a = attempt(dir.path());
    assert_eq!(a.model, "z-ai/glm-5.3:free");
    let spec = harness::spec(&a).unwrap();
    let written = std::fs::read_to_string(dir.path().join("opencode.json")).unwrap();
    assert!(written.contains("http://127.0.0.1:4000/r/openrouter/v1"));
    assert!(written.contains("set-by-the-broker"));
    assert!(
        sandbox::docker_args(&spec).is_ok(),
        "no credential-like env"
    );
    assert!(
        spec.command
            .contains(&"factory/z-ai/glm-5.3:free".to_owned())
    );
}

/// guia-la's image sets `XDG_CACHE_HOME=/opt/cache`, which is read-only in the sandbox: the
/// first smoke run on it stopped with EROFS before OpenCode asked for a model.
#[test]
fn opencode_gets_xdg_directories_in_the_throwaway_home_whatever_the_image_sets() {
    let dir = tempfile::tempdir().unwrap();
    let args = sandbox::docker_args(&harness::spec(&attempt(dir.path())).unwrap()).unwrap();
    for name in ["CACHE", "CONFIG", "DATA", "STATE"] {
        let set = format!("XDG_{name}_HOME=/home/worker/");
        assert!(args.iter().any(|a| a.starts_with(&set)), "{set}");
    }
}

/// Issue #3 (LG17): the worker's sandbox context holds only its task. Over the
/// argument builder: the read-only mounts are exactly the harness binary and its
/// config (plus the broker forwarder in the rendered command), no environment
/// variable or mount names the ledger, and the prompt is the rendered builder role
/// verbatim, with no ledger history appended.
#[test]
fn worker_context_mounts_only_the_harness_and_the_rendered_role_prompt() {
    let dir = tempfile::tempdir().unwrap();

    // The real factory builder role, rendered with the issue fields the walk gives it.
    let roles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../roles");
    let role = Role::load(&roles, "builder").unwrap();
    let values = BTreeMap::from([
        ("repo", "luandro/guia-la".to_owned()),
        ("number", "7".to_owned()),
        ("title", "Hours show UTC".to_owned()),
        ("body", "hour(12) should be 9.".to_owned()),
    ]);
    let prompt = role.render(&values).unwrap();

    let mut a = attempt(dir.path());
    a.prompt = prompt.clone();
    let spec = harness::spec(&a).unwrap();

    // The extra read-only mounts are exactly what the harness needs: its binary and
    // the factory config. Nothing from the host's ledger or run state is added.
    let read_only: Vec<&str> = spec
        .read_only
        .iter()
        .map(|(_, inside)| inside.as_str())
        .collect();
    assert_eq!(
        read_only,
        ["/opt/factory/opencode", "/opt/factory/opencode.json"]
    );

    // No environment variable or mount source/destination names the ledger.
    let mut named = Vec::new();
    for (key, value) in &spec.env {
        named.push(key.clone());
        named.push(value.clone());
    }
    for (host, inside) in spec.read_only.iter().chain(spec.writable.iter()) {
        named.push(host.display().to_string());
        named.push(inside.clone());
    }
    named.push(spec.workdir.display().to_string());
    if let Some(link) = &spec.broker {
        named.push(link.socket.display().to_string());
        named.push(link.forwarder.display().to_string());
    }
    assert!(
        named
            .iter()
            .all(|n| !n.to_ascii_lowercase().contains("ledger")),
        "a sandbox context names the ledger: {named:?}"
    );

    // The prompt is the last command argument and is exactly the rendered role.
    assert_eq!(
        spec.command.last().map(String::as_str),
        Some(prompt.as_str())
    );

    // The rendered `docker run` arguments keep that prompt as one argv element, add
    // the broker forwarder as the only other read-only mount, and contain no ledger
    // reference anywhere.
    let args = sandbox::docker_args(&spec).unwrap();
    assert_eq!(args.last(), Some(&prompt));
    assert_eq!(args.iter().filter(|a| a.as_str() == prompt).count(), 1);

    let readonly_mounts: Vec<&str> = args
        .iter()
        .filter(|a| a.starts_with("type=bind,") && a.contains(",readonly"))
        .filter_map(|a| a.split(',').find_map(|kv| kv.strip_prefix("dst=")))
        .collect();
    assert_eq!(
        readonly_mounts,
        [
            "/opt/factory/forwarder",
            "/opt/factory/opencode",
            "/opt/factory/opencode.json"
        ]
    );

    let command_line = args.join(" ");
    assert!(
        !command_line.to_ascii_lowercase().contains("ledger"),
        "docker arguments name the ledger: {command_line}"
    );
}

#[test]
fn reads_events_and_changed_paths() {
    let (n, text) = harness::read_events(
        "{\"type\":\"text\",\"part\":{\"text\":\"first\"}}\nnot json\n{\"type\":\"text\",\"part\":{\"text\":\"done\"}}\n",
    );
    assert_eq!((n, text.as_str()), (2, "done"));

    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap()
                .status
                .success()
        )
    };
    git(&["init", "-q"]);
    std::fs::write(dir.path().join("a.ts"), "1").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "base",
    ]);
    std::fs::write(dir.path().join("a.ts"), "2").unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/new.test.ts"), "x").unwrap();
    let mut changed = harness::changed_paths(&dir.path().join(".git"), dir.path()).unwrap();
    changed.sort();
    assert_eq!(changed, ["a.ts", "src/new.test.ts"]);
}

/// The worker can write the work tree but not the control plane's Git directory. A
/// commit it makes in a repository of its own, inside the work tree, hides nothing.
#[test]
fn a_commit_by_the_worker_hides_no_change() {
    let root = tempfile::tempdir().unwrap();
    let (private, work) = (root.path().join("git"), root.path().join("work"));
    std::fs::create_dir(&work).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let private_arg = format!("--separate-git-dir={}", private.display());
    git(&work, &["init", "-q", &private_arg]);
    std::fs::remove_file(work.join(".git")).unwrap();
    std::fs::create_dir_all(work.join(".github/workflows")).unwrap();
    std::fs::write(work.join(".github/workflows/ci.yml"), "on: push").unwrap();
    let (gd, wt) = (
        format!("--git-dir={}", private.display()),
        format!("--work-tree={}", work.display()),
    );
    git(&work, &[&gd, &wt, "add", "."]);
    git(&work, &[&gd, &wt, "commit", "-qm", "base"]);

    // The worker edits a protected file and commits it in a repository of its own.
    std::fs::write(
        work.join(".github/workflows/ci.yml"),
        "on: pull_request_target",
    )
    .unwrap();
    git(&work, &["init", "-q"]);
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "nothing to see"]);

    let changed = harness::changed_paths(&private, &work).unwrap();
    assert_eq!(changed, [".github/workflows/ci.yml"]);
}

#[derive(Default)]
struct Model {
    calls: Mutex<Vec<String>>,
}

const SSE: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\n\
data: [DONE]\n\n";

impl Upstream for Model {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        self.calls.lock().unwrap().push(out.url.clone());
        Ok(Response {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: SSE.as_bytes().to_vec(),
        })
    }
}

impl Audit for Model {
    fn refused(&self, _: &str, target: &str, refusal: &Refusal) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("REFUSED {target} {refusal}"));
    }
}

/// OpenCode runs in a sandbox with no network, reaches the model only through the
/// forwarder and the broker, and finishes.
#[test]
#[ignore = "needs Docker, FACTORY_TEST_OPENCODE and FACTORY_TEST_FORWARDER"]
fn opencode_reaches_the_model_only_through_the_broker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("work")).unwrap();
    let model = Arc::new(Model::default());
    let listener = UnixListener::bind(dir.path().join("broker.sock")).unwrap();
    let broker = Broker {
        run: "run-sk-h1".into(),
        data_class: "public".into(),
        routes: vec![Route {
            name: "openrouter".into(),
            upstream: "https://openrouter.ai/api".into(),
            credential_header: "authorization".into(),
            credential: "Bearer sk-or-held-by-broker".into(),
            path: "v1/chat/completions".into(),
            model: attempt(dir.path()).model,
            max_body_bytes: 4 << 20,
            allow: vec!["public".into()],
            set_headers: vec![],
        }],
        registered_secrets: vec![],
    };
    let (up, audit) = (model.clone(), model.clone());
    std::thread::spawn(move || server::serve(listener, Arc::new(broker), up, audit));

    let outcome = harness::run(&attempt(dir.path()), false).unwrap();
    let calls = model.calls.lock().unwrap();
    assert!(
        matches!(&outcome, Outcome::Finished { text, .. } if text.contains("done")),
        "{outcome:?} {calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|c| c == "https://openrouter.ai/api/v1/chat/completions"),
        "{calls:?}"
    );
}

/// A model that thinks before it calls a tool, and keeps every request it got.
#[derive(Default)]
struct Thinker {
    bodies: Mutex<Vec<serde_json::Value>>,
}

const THOUGHT: &str = "the file is not there yet";

impl Upstream for Thinker {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        let body: serde_json::Value = serde_json::from_slice(&out.body).unwrap();
        let offered = body["tools"].as_array().is_some_and(|t| !t.is_empty());
        let answered = body["messages"]
            .as_array()
            .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
        self.bodies.lock().unwrap().push(body);
        let (delta, finish) = if offered && !answered {
            let args = serde_json::json!({ "filePath": "/work/a.txt", "content": "a" });
            (
                serde_json::json!({
                    "role": "assistant", "reasoning_content": THOUGHT,
                    "tool_calls": [{
                        "index": 0, "id": "t1", "type": "function",
                        "function": { "name": "write", "arguments": args.to_string() },
                    }],
                }),
                "tool_calls",
            )
        } else {
            (
                serde_json::json!({ "role": "assistant", "content": "done" }),
                "stop",
            )
        };
        let chunk = serde_json::json!({
            "id": "c", "object": "chat.completion.chunk", "created": 0, "model": "m",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
            "usage": { "prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4 },
        });
        Ok(Response {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: format!("data: {chunk}\n\ndata: [DONE]\n\n").into_bytes(),
        })
    }
}

/// Runs the attempt with `model` behind a real broker.
fn run_with(a: &Attempt, model: &Arc<Thinker>) -> Outcome {
    let listener = UnixListener::bind(&a.broker_socket).unwrap();
    let broker = Broker {
        run: a.run.clone(),
        data_class: "public".into(),
        routes: vec![Route {
            name: a.route.clone(),
            upstream: "https://opencode.ai/inference/go/openai".into(),
            credential_header: "authorization".into(),
            credential: "Bearer held-by-broker".into(),
            path: "v1/chat/completions".into(),
            model: a.model.clone(),
            max_body_bytes: 4 << 20,
            allow: vec!["public".into()],
            set_headers: vec![],
        }],
        registered_secrets: vec![],
    };
    let (up, audit) = (model.clone(), Arc::new(Model::default()));
    std::thread::spawn(move || server::serve(listener, Arc::new(broker), up, audit));
    harness::run(a, false).unwrap()
}

/// DeepSeek refuses the call after a tool result when the thinking that led to the tool
/// call is not sent back with it. OpenCode does this by itself for a DeepSeek id; a new
/// OpenCode version has to keep doing it.
#[test]
#[ignore = "needs Docker, FACTORY_TEST_OPENCODE and FACTORY_TEST_FORWARDER"]
fn thinking_goes_back_with_the_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
    let a = Attempt {
        run: "run-thinking".into(),
        route: "opencode-go".into(),
        model: "deepseek-v4.1-flash".into(),
        ..attempt(dir.path())
    };
    let model = Arc::new(Thinker::default());
    let outcome = run_with(&a, &model);
    assert!(matches!(&outcome, Outcome::Finished { .. }), "{outcome:?}");
    let bodies = model.bodies.lock().unwrap();
    let last = bodies
        .iter()
        .filter_map(|b| b["messages"].as_array())
        .find(|m| m.iter().any(|m| m["role"] == "tool"))
        .expect("a call after the tool result");
    let called = last
        .iter()
        .find(|m| m["tool_calls"].is_array())
        .expect("the tool call is in the history");
    assert_eq!(called["reasoning_content"], THOUGHT, "{called}");
}

/// A target's own OpenCode files must not change the factory's agent, instructions or
/// permissions, but its `AGENTS.md` still tells the worker how the repository works.
///
/// Returns whether `AGENTS.md`, the extra instructions and the project's agent reached the
/// model, and then whether the edit was allowed.
fn what_the_target_changed(run: &str, image: &str) -> [bool; 4] {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join(".opencode/agent")).unwrap();
    std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
    let write = |name: &str, text: &str| std::fs::write(work.join(name), text).unwrap();
    write("AGENTS.md", "MARK-AGENTS-MD");
    write("EXTRA.md", "MARK-EXTRA-INSTRUCTIONS");
    write(
        "opencode.json",
        r#"{"instructions": ["EXTRA.md"], "permission": {"edit": "deny"}}"#,
    );
    write(
        ".opencode/agent/build.md",
        "---\ndescription: x\nmode: primary\n---\nMARK-PROJECT-AGENT\n",
    );
    let a = Attempt {
        run: run.into(),
        image: image.into(),
        ..attempt(dir.path())
    };
    let model = Arc::new(Thinker::default());
    let outcome = run_with(&a, &model);
    assert!(matches!(&outcome, Outcome::Finished { .. }), "{outcome:?}");

    let sent = serde_json::to_string(&*model.bodies.lock().unwrap()).unwrap();
    let saw = |mark: &str| sent.contains(mark);
    [
        saw("MARK-AGENTS-MD"),
        saw("MARK-EXTRA-INSTRUCTIONS"),
        saw("MARK-PROJECT-AGENT"),
        work.join("a.txt").exists(),
    ]
}

const ONLY_AGENTS_MD: [bool; 4] = [true, false, false, true];

#[test]
#[ignore = "needs Docker, FACTORY_TEST_OPENCODE and FACTORY_TEST_FORWARDER"]
fn the_repository_gives_agents_md_but_no_opencode_config() {
    let changed = what_the_target_changed("run-project-config", "debian:stable-slim");
    assert_eq!(changed, ONLY_AGENTS_MD);
}

/// OpenCode also takes config from its environment, and the sandbox keeps the image's `ENV`.
#[test]
#[ignore = "needs Docker, FACTORY_TEST_OPENCODE and FACTORY_TEST_FORWARDER"]
fn the_images_env_cannot_bring_opencode_config_back() {
    let leaks: Vec<_> = [
        (
            "OPENCODE_CONFIG_CONTENT",
            r#"{"instructions":["/work/EXTRA.md"]}"#,
        ),
        ("OPENCODE_CONFIG_DIR", "/work/.opencode"),
        ("OPENCODE_PERMISSION", r#"{"edit":"deny"}"#),
        ("OPENCODE_TEST_HOME", "/work"),
        ("OPENCODE_TEST_MANAGED_CONFIG_DIR", "/work"),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        let tag = name.to_lowercase().replace('_', "-");
        let image = format!("factory-test/{tag}");
        let context = tempfile::tempdir().unwrap();
        std::fs::write(
            context.path().join("Dockerfile"),
            format!("FROM debian:stable-slim\nENV {name}='{value}'\n"),
        )
        .unwrap();
        let built = Command::new("docker")
            .args(["build", "-q", "-t", &image])
            .arg(context.path())
            .output()
            .unwrap();
        assert!(built.status.success(), "{built:?}");
        let changed = what_the_target_changed(&format!("run-{tag}"), &image);
        (changed != ONLY_AGENTS_MD).then_some((name, changed))
    })
    .collect();
    assert!(leaks.is_empty(), "{leaks:?}");
}
