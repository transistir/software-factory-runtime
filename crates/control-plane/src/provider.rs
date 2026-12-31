//! The model providers behind the builder's routes (spec part 13), walking skeleton
//! slice of M1-05: where each one is, which credential it takes, what it may receive, and
//! which build of a model an id points at. The policy names the route and the model; how
//! to reach them is here, so a policy change alone can never point a credential at
//! another address.

use broker::server::Upstream;
use broker::{Outbound, Route};
use policy::{Build, Retention};
use serde_json::Value;

use crate::walk::WalkError;

/// The path every provider takes model calls on, and the only one a worker may ask for.
const PATH: &str = "v1/chat/completions";
/// The longest model id taken from a list or a report.
const MAX_ID_BYTES: usize = 128;
/// How the factory names itself to a provider that asks its clients to.
const USER_AGENT: &str = concat!("software-factory/", env!("CARGO_PKG_VERSION"));

/// One provider the factory knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    upstream: &'static str,
    /// The environment variable that holds its key. Only the broker gets the value.
    pub credential_env: &'static str,
    /// A public list that says which build each model id points at, for a provider whose
    /// ids carry no version.
    model_list: Option<&'static str>,
    /// A public list of every model with its price, for a provider that has free ones.
    price_list: Option<&'static str>,
    /// The header that carries one id per conversation, for a provider that refuses a
    /// call without one.
    session_header: Option<&'static str>,
}

/// The provider behind `route`.
pub fn provider(route: &str) -> Result<Provider, WalkError> {
    match route {
        "openrouter" => Ok(Provider {
            upstream: "https://openrouter.ai/api",
            credential_env: "OPENROUTER_API_KEY",
            model_list: None,
            price_list: Some("https://openrouter.ai/api/v1/models"),
            session_header: None,
        }),
        // https://opencode.ai/docs/go/, read on 2026-12-23.
        "opencode-go" => Ok(Provider {
            upstream: "https://opencode.ai/inference/go/openai",
            credential_env: "OPENCODE_GO_API_KEY",
            model_list: Some("https://opencode.ai/inference/go/v1/models"),
            price_list: None,
            session_header: Some("x-opencode-session"),
        }),
        other => Err(WalkError::Step(format!(
            "the policy names the route {other}, which has no provider"
        ))),
    }
}

impl Provider {
    /// The broker's route for one run: this provider, the policy's model, public data.
    pub fn route(&self, build: &Build, credential: &str) -> Route {
        let mut set_headers = Vec::new();
        if let Some(session) = self.session_header {
            set_headers.push(("user-agent".to_owned(), USER_AGENT.to_owned()));
            set_headers.push((session.to_owned(), uuid::Uuid::new_v4().to_string()));
        }
        Route {
            name: build.route.clone(),
            upstream: self.upstream.into(),
            credential_header: "authorization".into(),
            credential: format!("Bearer {credential}"),
            path: PATH.into(),
            model: build.model.clone(),
            max_body_bytes: 8 << 20,
            allow: vec!["public".into()],
            set_headers,
        }
    }

    /// The build `model` points at today, read from the provider's public list without a
    /// key; `None` for a provider that has no such list. A list that cannot be read or
    /// does not say is an error: the entry would not be known. For a build whose zero
    /// retention rests on that list, so is a list that does not promise it.
    pub fn canonical_model(
        &self,
        build: &Build,
        upstream: &dyn Upstream,
    ) -> Result<Option<String>, WalkError> {
        let model = &build.model;
        let promised = build.retention() == Retention::Listed;
        let Some(url) = self.model_list else {
            return match promised {
                true => Err(WalkError::Step(format!(
                    "no public list says that {model} keeps nothing"
                ))),
                false => Ok(None),
            };
        };
        let models = read_list(url, upstream)?;
        let mut named = models.iter().filter(|m| m["id"] == model.as_str());
        let listed = named.next();
        if promised
            && (named.next().is_some()
                || !listed.is_some_and(|m| m["go"]["zdr"] == true && m["go"]["training"] == false))
        {
            return Err(WalkError::Step(format!(
                "model list {url}: does not say that {model} keeps nothing and trains on nothing"
            )));
        }
        listed
            .and_then(|m| m["canonical_id"].as_str())
            .map(|id| Some(id.to_owned()))
            .ok_or_else(|| {
                WalkError::Step(format!(
                    "model list {url}: does not say which build {model} is"
                ))
            })
    }

    /// Whether `id` is the plain id of one of the provider's free models: no alias, and none
    /// of OpenRouter's own routers, which pick a model themselves.
    pub fn is_free_id(&self, id: &str) -> bool {
        let plain = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
        };
        self.price_list.is_some()
            && id.len() <= MAX_ID_BYTES
            && id
                .strip_suffix(":free")
                .and_then(|id| id.split_once('/'))
                .is_some_and(|(vendor, name)| {
                    plain(vendor) && plain(name) && vendor != "openrouter"
                })
    }

    /// What the provider charges for each model today, read from its public list without a
    /// key. A provider that has no such list, or a list that cannot be read, is an error:
    /// then no price is known.
    pub fn prices(&self, upstream: &dyn Upstream) -> Result<Prices, WalkError> {
        let url = self
            .price_list
            .ok_or_else(|| WalkError::Step(format!("{} lists no prices", self.upstream)))?;
        read_list(url, upstream).map(Prices)
    }
}

/// The `data` of a provider's public model list.
fn read_list(url: &str, upstream: &dyn Upstream) -> Result<Vec<Value>, WalkError> {
    let failed = |why: String| WalkError::Step(format!("model list {url}: {why}"));
    let answer = upstream
        .send(&Outbound {
            route: "model-list".into(),
            method: "GET".into(),
            url: url.into(),
            headers: vec![("user-agent".into(), USER_AGENT.into())],
            body: vec![],
        })
        .map_err(|e| failed(e.to_string()))?;
    if answer.status != 200 {
        return Err(failed(format!("HTTP {}", answer.status)));
    }
    let mut list: Value =
        serde_json::from_slice(&answer.body).map_err(|e| failed(e.to_string()))?;
    // Not an index: that panics when the answer is a list or a string.
    match list.get_mut("data").map(Value::take) {
        Some(Value::Array(models)) => Ok(models),
        _ => Err(failed("holds no list of models".into())),
    }
}

/// A provider's price list.
pub struct Prices(Vec<Value>);

impl Prices {
    /// The build a free `model` points at, or the code of why it may not be used: the exact
    /// id must be listed once, with every price zero.
    pub fn free_model(&self, model: &str) -> Result<&str, &'static str> {
        let mut found = self.0.iter().filter(|m| m["id"] == model);
        let listed = found.next().ok_or("unlisted")?;
        if found.next().is_some() {
            return Err("listed_twice");
        }
        let free = listed["pricing"].as_object().is_some_and(|prices| {
            ["prompt", "completion"]
                .iter()
                .all(|key| prices.contains_key(*key))
                && prices.values().all(is_zero)
        });
        if !free {
            return Err("not_free");
        }
        match listed["canonical_slug"].as_str() {
            Some(slug) if !slug.is_empty() => Ok(slug),
            _ => Err("no_canonical_slug"),
        }
    }
}

/// Whether a listed price is exactly zero, read as text: a float could round a small price
/// down to zero.
fn is_zero(price: &Value) -> bool {
    let zeros = |s: &str| !s.is_empty() && s.bytes().all(|b| b == b'0');
    match price {
        Value::String(s) => match s.split_once('.') {
            Some((whole, fraction)) => zeros(whole) && zeros(fraction),
            None => zeros(s),
        },
        other => other.as_u64() == Some(0),
    }
}
