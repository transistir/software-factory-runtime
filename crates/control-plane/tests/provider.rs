//! The providers behind the builder's routes: where each one is, which credential it
//! takes, and which build of a model an id points at today.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use broker::server::{Response, Upstream};
use broker::{Outbound, Refusal};
use control_plane::provider::provider;
use control_plane::{Config, DEFAULT_DISK, smoke};
use policy::role::Role;
use policy::{Build, Builder, Policy};
use runtime::eligibility::Observed;

const POLICY: &str = include_str!("../../../policy/factory.toml");

/// A provider that answers every call the same, and remembers what it was asked.
struct Answers(u16, String, Mutex<Vec<Outbound>>);

impl Answers {
    fn new(status: u16, body: &str) -> Self {
        Self(status, body.to_owned(), Mutex::default())
    }
}

impl Upstream for Answers {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        self.2.lock().unwrap().push(out.clone());
        Ok(Response {
            status: self.0,
            headers: vec![],
            body: self.1.clone().into_bytes(),
        })
    }
}

fn build(builder: Builder) -> Build {
    let policy = Policy::parse(POLICY).unwrap();
    policy.builder(builder).unwrap().clone()
}

fn config() -> Config {
    let roles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../roles");
    Config {
        label: String::new(),
        target_url: String::new(),
        fork_url: String::new(),
        fork_owner: String::new(),
        run_dir: String::new().into(),
        image: String::new(),
        opencode: roles.join("builder/role.toml"),
        forwarder: String::new().into(),
        toolchain_files: vec![],
        observed: Observed {
            workflows: vec![],
            default_token_read_only: true,
            secret_environments_need_reviewer: true,
            connected_systems: vec![],
            builds_fork_with_secrets: vec![],
        },
        require_rootless: true,
        verify_timeout: Duration::from_secs(1),
        disk: DEFAULT_DISK,
        roles_dir: roles,
        builder: Builder::Default,
        free_models: None,
        offer: Some(ledger::Amount {
            cpu_milli: 64_000,
            memory: 256 << 30,
            disk: 1024 << 30,
        }),
    }
}

fn role() -> Role {
    Role::load(&config().roles_dir, "builder").unwrap()
}

const LISTED: &str = r#"{"data":[{"id":"other","canonical_id":"vendor/other"},{"id":"deepseek-v4.1-flash","canonical_id":"deepseek/deepseek-v4.1-flash-1214"}]}"#;

#[test]
fn every_builder_in_the_policy_has_a_provider_with_its_own_key() {
    let env = |b| provider(&build(b).route).unwrap().credential_env;
    assert_eq!(env(Builder::Default), "OPENROUTER_API_KEY");
    assert_eq!(env(Builder::Strong), "OPENCODE_GO_API_KEY");
    assert!(provider("somewhere-else").is_err());
}

/// OpenCode Go refuses a call without a session, and asks clients to name themselves.
#[test]
fn opencode_go_is_told_the_client_and_a_session_per_run() {
    let build = build(Builder::Strong);
    let go = provider(&build.route).unwrap();
    let (a, b) = (go.route(&build, "key"), go.route(&build, "key"));
    let value = |r: &broker::Route, name: &str| {
        let found = r.set_headers.iter().find(|(k, _)| k == name);
        found.map(|(_, v)| v.clone()).unwrap_or_default()
    };
    assert!(value(&a, "user-agent").starts_with("software-factory/"));
    assert!(!value(&a, "x-opencode-session").is_empty());
    assert_ne!(
        value(&a, "x-opencode-session"),
        value(&b, "x-opencode-session"),
        "two runs are two conversations"
    );
    assert_eq!(
        format!("{}/{}", a.upstream, a.path),
        "https://opencode.ai/inference/go/openai/v1/chat/completions"
    );
    assert_eq!(a.credential, "Bearer key");
    assert_eq!(a.allow, ["public"]);
}

/// The id has no date, so the entry holds the build it points at: when that changes, the
/// entry is another one and needs its own smoke run.
#[test]
fn the_strong_entry_names_the_build_the_id_points_at() {
    let listed = Answers::new(200, LISTED);
    let entry = smoke::entry(&config(), &build(Builder::Strong), &role(), &listed).unwrap();
    assert_eq!(
        entry.canonical_model.as_deref(),
        Some("deepseek/deepseek-v4.1-flash-1214")
    );
    let asked = listed.2.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].method, "GET");
    assert!(
        asked[0].headers.iter().all(|(k, _)| k != "authorization"),
        "the public list needs no key"
    );

    let moved = Answers::new(200, &LISTED.replace("1214", "0131"));
    let later = smoke::entry(&config(), &build(Builder::Strong), &role(), &moved).unwrap();
    assert_ne!(entry, later);
}

/// The stand-in has no last day of its own: what the public list says before each run counts,
/// and anything but a plain promise means no run.
#[test]
fn the_stand_in_is_used_only_while_the_list_promises_that_nothing_is_kept() {
    let glm = build(Builder::Strong).stand_in().unwrap();
    let ask = |models: &str| {
        let list = Answers::new(200, &format!(r#"{{"data":[{models}]}}"#));
        smoke::entry(&config(), &glm, &role(), &list)
    };
    let model = |go: &str| format!(r#"{{"id":"glm-5.4","canonical_id":"zhipuai/glm-5.4"{go}}}"#);
    let good = model(r#","go":{"zdr":true,"training":false}"#);
    let entry = ask(&good).unwrap();
    assert_eq!(entry.model, "glm-5.4");
    assert_eq!(entry.canonical_model.as_deref(), Some("zhipuai/glm-5.4"));
    for go in [
        "",
        r#","go":{}"#,
        r#","go":{"zdr":true}"#,
        r#","go":{"zdr":false,"training":false}"#,
        r#","go":{"zdr":"true","training":false}"#,
        r#","go":{"zdr":true,"training":true}"#,
    ] {
        assert!(ask(&model(go)).is_err(), "{go}");
    }
    let twice = format!("{good},{}", model(r#","go":{"zdr":false,"training":true}"#));
    assert!(ask(&twice).is_err());

    // A provider without such a list promises nothing.
    let mut elsewhere = glm.clone();
    elsewhere.route = "openrouter".into();
    let nobody = Answers::new(500, "");
    assert!(smoke::entry(&config(), &elsewhere, &role(), &nobody).is_err());
}

/// Without knowing the build, nothing is smoked or built.
#[test]
fn an_unreadable_model_list_gives_no_entry() {
    for (status, body) in [
        (500, LISTED),
        (200, "not json"),
        (200, r#"{"data":[]}"#),
        (200, r#"{"data":[{"id":"deepseek-v4.1-flash"}]}"#),
    ] {
        let list = Answers::new(status, body);
        let entry = smoke::entry(&config(), &build(Builder::Strong), &role(), &list);
        assert!(entry.is_err(), "{status} {body}: {entry:?}");
    }
}

#[test]
fn the_default_entry_asks_nobody() {
    let nobody = Answers::new(500, "");
    let entry = smoke::entry(&config(), &build(Builder::Default), &role(), &nobody).unwrap();
    assert_eq!(entry.canonical_model, None);
    assert!(nobody.2.lock().unwrap().is_empty());
}

/// Free means that every price is exactly zero, for the exact id, listed once.
#[test]
fn a_model_is_free_only_at_an_exact_zero_price() {
    let openrouter = provider("openrouter").unwrap();
    let free = |models: &str| {
        let list = Answers::new(200, &format!(r#"{{"data":[{models}]}}"#));
        let prices = openrouter.prices(&list).unwrap();
        prices.free_model("v/m:free").map(str::to_owned)
    };
    let priced = |pricing: &str| {
        free(&format!(
            r#"{{"id":"v/m:free","canonical_slug":"v/m-1","pricing":{pricing}}}"#
        ))
    };
    for zero in [
        r#"{"prompt":"0","completion":"0"}"#,
        r#"{"prompt":"0.000","completion":0,"image":"0"}"#,
    ] {
        assert_eq!(priced(zero), Ok("v/m-1".into()), "{zero}");
    }
    for pricing in [
        "{}",
        "null",
        "[]",
        r#""0""#,
        r#"{"prompt":"0"}"#,
        r#"{"completion":"0"}"#,
        r#"{"prompt":"0","completion":null}"#,
        r#"{"prompt":"0","completion":""}"#,
        r#"{"prompt":"0","completion":"."}"#,
        r#"{"prompt":"0","completion":"0.00000001"}"#,
        r#"{"prompt":"0","completion":"-0"}"#,
        r#"{"prompt":"0","completion":"-1"}"#,
        r#"{"prompt":"0","completion":"0e0"}"#,
        r#"{"prompt":"0","completion":" 0"}"#,
        r#"{"prompt":"0","completion":0.0}"#,
        r#"{"prompt":"0","completion":-0}"#,
        r#"{"prompt":"0","completion":false}"#,
        r#"{"prompt":"0","completion":"0","request":"0.01"}"#,
        r#"{"prompt":"0","completion":"0","tiers":[]}"#,
    ] {
        assert_eq!(priced(pricing), Err("not_free"), "{pricing}");
    }
    let row =
        r#"{"id":"v/m:free","canonical_slug":"v/m-1","pricing":{"prompt":"0","completion":"0"}}"#;
    assert_eq!(free(&format!("{row},{row}")), Err("listed_twice"));
    assert_eq!(free(&row.replace(":free", "")), Err("unlisted"));
    assert_eq!(free(""), Err("unlisted"));
    for slug in ["\"\"", "null", "7"] {
        let row = row.replace("\"v/m-1\"", slug);
        assert_eq!(free(&row), Err("no_canonical_slug"), "{slug}");
    }
}

/// Without a list no price is known, and the paid provider has none to read.
#[test]
fn an_unreadable_price_list_is_an_error() {
    let openrouter = provider("openrouter").unwrap();
    for (status, body) in [
        (500, r#"{"data":[]}"#),
        (200, "not json"),
        (200, "{}"),
        (200, "[]"),
        (200, r#""x""#),
    ] {
        let list = Answers::new(status, body);
        assert!(openrouter.prices(&list).is_err(), "{status} {body}");
        let asked = list.2.lock().unwrap();
        assert_eq!(asked[0].url, "https://openrouter.ai/api/v1/models");
        assert!(asked[0].headers.iter().all(|(k, _)| k != "authorization"));
    }
    let nobody = Answers::new(200, r#"{"data":[]}"#);
    let go = provider("opencode-go").unwrap();
    assert!(go.prices(&nobody).is_err());
    assert!(!go.is_free_id("v/m:free"));
    assert!(nobody.2.lock().unwrap().is_empty());
}

/// The real list, over the broker's own HTTPS client. Run by hand; CI needs no network.
#[test]
#[ignore = "reads opencode.ai; run it with FACTORY_TEST_LIVE=1"]
fn live_model_list_names_the_strong_model() {
    if std::env::var_os("FACTORY_TEST_LIVE").is_none() {
        return;
    }
    let https = broker::server::Https::default();
    let entry = smoke::entry(&config(), &build(Builder::Strong), &role(), &https).unwrap();
    println!("{:?}", entry.canonical_model);
    assert!(entry.canonical_model.unwrap().starts_with("deepseek/"));
    let glm = build(Builder::Strong).stand_in().unwrap();
    let entry = smoke::entry(&config(), &glm, &role(), &https).unwrap();
    assert!(entry.canonical_model.unwrap().starts_with("zhipuai/"));
}
