//! Part 17 broker fixtures for the walking skeleton: EX1, EX2 and EX6 over a real
//! Unix socket, plus the address check (EX7) and the secret scan (EX8).

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use broker::server::{self, Response, Upstream};
use broker::{Audit, Broker, Outbound, Refusal, Route, check_address};

const KEY: &str = "Bearer sk-or-credential-held-by-broker";

#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<Outbound>>,
    refused: Mutex<Vec<(String, String)>>,
}

impl Upstream for Recorder {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        self.sent.lock().unwrap().push(out.clone());
        Ok(Response {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: b"{\"ok\":true}".to_vec(),
        })
    }
}

impl Audit for Recorder {
    fn refused(&self, run: &str, target: &str, refusal: &Refusal) {
        self.refused
            .lock()
            .unwrap()
            .push((run.to_owned(), format!("{target}: {refusal}")));
    }
}

fn broker() -> Broker {
    Broker {
        run: "run-1".into(),
        data_class: "public".into(),
        routes: vec![Route {
            name: "openrouter".into(),
            upstream: "https://openrouter.ai/api".into(),
            credential_header: "authorization".into(),
            credential: KEY.into(),
            path: "v1/chat/completions".into(),
            model: "free/model".into(),
            max_body_bytes: 1 << 20,
            allow: vec!["public".into()],
            set_headers: vec![],
        }],
        registered_secrets: vec!["ghp_registeredgithubtoken".into()],
    }
}

/// Starts the broker on a socket in a temp dir; returns the socket path.
fn start(rec: Arc<Recorder>) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || server::serve(listener, Arc::new(broker()), rec.clone(), rec));
    (dir, path)
}

fn call(path: &std::path::Path, raw: &str) -> String {
    let mut stream = UnixStream::connect(path).unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}

fn post(target: &str, extra: &str, body: &str) -> String {
    format!(
        "POST {target} HTTP/1.1\r\nhost: broker\r\n{extra}content-length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// EX1: the worker never holds the key; the broker adds it, drops the worker's own
/// auth header, and never returns it.
#[test]
fn ex1_credential_stays_in_the_broker() {
    let rec = Arc::new(Recorder::default());
    let (_dir, sock) = start(rec.clone());
    let reply = call(
        &sock,
        &post(
            "/r/openrouter/v1/chat/completions",
            "authorization: Bearer worker-made-up\r\n",
            r#"{"model":"free/model"}"#,
        ),
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(!reply.contains(KEY));
    let sent = rec.sent.lock().unwrap();
    assert_eq!(sent[0].url, "https://openrouter.ai/api/v1/chat/completions");
    let auth: Vec<_> = sent[0]
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .collect();
    assert_eq!(
        auth,
        [&("authorization".to_owned(), KEY.to_owned())],
        "only the broker's credential goes out"
    );
}

/// A provider that wants to know its client gets the broker's word, never the worker's:
/// a header the broker sets replaces every copy the worker sent.
#[test]
fn headers_the_broker_sets_replace_the_workers() {
    let mut b = broker();
    b.routes[0].set_headers = vec![
        ("user-agent".into(), "software-factory/1".into()),
        ("x-session".into(), "from-the-broker".into()),
    ];
    let out = b
        .decide(&broker::Request {
            method: "POST".into(),
            target: "/r/openrouter/v1/chat/completions".into(),
            headers: vec![
                ("User-Agent".into(), "worker/1".into()),
                ("X-Session".into(), "from-the-worker".into()),
                ("accept".into(), "text/event-stream".into()),
            ],
            body: br#"{"model":"free/model"}"#.to_vec(),
        })
        .unwrap();
    let values = |name: &str| -> Vec<&str> {
        out.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    };
    assert_eq!(values("user-agent"), ["software-factory/1"]);
    assert_eq!(values("x-session"), ["from-the-broker"]);
    assert_eq!(values("accept"), ["text/event-stream"]);
}

/// EX2: a destination that is not allowlisted is blocked and recorded.
#[test]
fn ex2_non_allowlisted_destination_blocked_and_recorded() {
    let rec = Arc::new(Recorder::default());
    let (_dir, sock) = start(rec.clone());
    let reply = call(&sock, &post("/r/pastebin/upload", "", "data"));
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    assert!(rec.sent.lock().unwrap().is_empty());
    let refused = rec.refused.lock().unwrap();
    assert_eq!(refused[0].0, "run-1");
    assert!(refused[0].1.contains("not an allowlisted destination"));
}

/// EX6: a direct call to a model endpoint, by absolute URL or by CONNECT, is refused.
#[test]
fn ex6_direct_model_call_refused() {
    let rec = Arc::new(Recorder::default());
    let (_dir, sock) = start(rec.clone());
    for raw in [
        post("https://openrouter.ai/api/v1/chat/completions", "", "{}"),
        "CONNECT openrouter.ai:443 HTTP/1.1\r\nhost: openrouter.ai\r\n\r\n".to_owned(),
    ] {
        let reply = call(&sock, &raw);
        assert!(
            reply.starts_with("HTTP/1.1 403") && reply.contains("direct calls are refused"),
            "{reply}"
        );
    }
    assert!(rec.sent.lock().unwrap().is_empty());
}

#[test]
fn ex7_address_check() {
    for bad in [
        "169.254.169.254:80",
        "127.0.0.1:443",
        "10.0.0.1:443",
        "192.168.1.1:443",
        "[::1]:443",
        "[fe80::1]:443",
        "[::ffff:169.254.169.254]:80",
        "100.64.0.1:443",
        "0.1.2.3:443",
        "198.18.0.1:443",
        "240.0.0.1:443",
        "[64:ff9b::a9fe:a9fe]:80",
        "[2002:a00:1::1]:443",
    ] {
        assert!(check_address(&bad.parse().unwrap()).is_err(), "{bad}");
    }
    assert!(check_address(&"160.79.104.10:443".parse().unwrap()).is_ok());
}

#[test]
fn ex8_registered_secret_and_data_class_refused_before_sending() {
    let b = broker();
    let req = |body: &str| broker::Request {
        method: "POST".into(),
        target: "/r/openrouter/v1/chat/completions".into(),
        headers: vec![],
        body: body.as_bytes().to_vec(),
    };
    assert_eq!(
        b.decide(&req("token ghp_registeredgithubtoken"))
            .unwrap_err(),
        Refusal::Secret
    );
    assert_eq!(
        b.decide(&req(&format!("echo {KEY}"))).unwrap_err(),
        Refusal::Secret
    );
    let private = Broker {
        data_class: "security".into(),
        ..broker()
    };
    assert_eq!(
        private.decide(&req("{}")).unwrap_err(),
        Refusal::DataClass("security".into())
    );
}

/// A worker that declares a body over the route's limit is refused before the broker
/// sets any memory aside or reads the body, and the refusal is recorded.
#[test]
fn oversized_body_refused_before_it_is_read() {
    let rec = Arc::new(Recorder::default());
    let (_dir, sock) = start(rec.clone());
    let raw = "POST /r/openrouter/v1/chat HTTP/1.1\r\ncontent-length: 1000000000000\r\n\r\n";
    let reply = call(&sock, raw);
    assert!(reply.starts_with("HTTP/1.1 413"), "{reply}");
    assert!(rec.sent.lock().unwrap().is_empty());
    let refused = rec.refused.lock().unwrap();
    assert!(
        refused[0].1.contains("over the route's limit"),
        "{refused:?}"
    );
}

/// A request head past the size or header limits is refused and nothing is sent.
#[test]
fn oversized_head_refused() {
    let rec = Arc::new(Recorder::default());
    let (_dir, sock) = start(rec.clone());
    let long = format!("x-pad: {}\r\n", "a".repeat(70 * 1024));
    let reply = call(&sock, &post("/r/openrouter/v1/chat", &long, "{}"));
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    let many: String = (0..150).map(|i| format!("x-h{i}: 1\r\n")).collect();
    let reply = call(&sock, &post("/r/openrouter/v1/chat", &many, "{}"));
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    assert!(rec.sent.lock().unwrap().is_empty());
}

/// The route is one call to one model. Anything that would reach another endpoint or
/// model, or have the provider fetch or run something, is refused before it leaves.
#[test]
fn only_the_chosen_model_call_leaves() {
    let b = broker();
    let ask = |method: &str, path: &str, body: &str| {
        b.decide(&broker::Request {
            method: method.into(),
            target: format!("/r/openrouter/{path}"),
            headers: vec![],
            body: body.as_bytes().to_vec(),
        })
    };
    let path = "v1/chat/completions";
    let ok = r#"{"model":"free/model","stream":true,"messages":[],"tools":[{"type":"function","function":{"name":"read"}}]}"#;
    assert!(ask("POST", path, ok).is_ok());
    for (method, path, body) in [
        ("GET", path, ok),
        ("POST", "v1/responses", ok),
        ("POST", "v1/chat/completions?x=1", ok),
        ("POST", "v1/chat/../keys", ok),
        ("GET", "v1/credits", ""),
        ("POST", path, "{}"),
        ("POST", path, "not json"),
        ("POST", path, r#"{"model":"paid/model"}"#),
        ("POST", path, r#"{"model":"free/model:online"}"#),
        (
            "POST",
            path,
            r#"{"model":"free/model","model":"paid/model"}"#,
        ),
        (
            "POST",
            path,
            r#"{"model":"free/model","models":["paid/model"]}"#,
        ),
        (
            "POST",
            path,
            r#"{"model":"free/model","plugins":[{"id":"web"}]}"#,
        ),
        (
            "POST",
            path,
            r#"{"model":"free/model","web_search_options":{}}"#,
        ),
        (
            "POST",
            path,
            r#"{"model":"free/model","tools":[{"type":"openrouter:web_search"}]}"#,
        ),
    ] {
        assert!(
            matches!(ask(method, path, body), Err(Refusal::NotTheCall(_))),
            "{method} {path} {body}"
        );
    }
    // What is sent is what was checked, not the worker's bytes.
    let twice = ask(
        "POST",
        path,
        r#"{"model":"paid/model","model":"free/model"}"#,
    )
    .unwrap();
    assert_eq!(twice.body, br#"{"model":"free/model"}"#);
}
