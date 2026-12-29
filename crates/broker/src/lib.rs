//! The credential broker (spec part 17), walking skeleton slice of M0-07.
//!
//! A worker has no network and no keys. Its only way out is the broker's Unix socket,
//! one socket per attempt, mounted into that attempt's sandbox alone. The worker sends
//! plain HTTP to `/r/<route>/<path>`; the broker checks the request before anything
//! leaves (route allowlist, size, data class, registered secrets), drops any auth the
//! worker sent, adds the provider credential it holds, checks the resolved address and
//! forwards over HTTPS. Every refusal goes to the [`Audit`].
//!
//! Skeleton limits, finished in M0-07: the broker runs inside the control plane rather
//! than as a separate user; the peer is identified by its per-attempt socket rather
//! than by `SO_PEERCRED`; the address is checked but not pinned for the TLS connection.

pub mod server;

use std::net::{IpAddr, SocketAddr};

use serde::Deserialize;
use serde_json::Value;

/// One destination a worker may reach, by name.
#[derive(Debug, Clone, Deserialize)]
pub struct Route {
    pub name: String,
    /// `https://host[:port]`, with the part of the path before [`Route::path`], if any.
    pub upstream: String,
    /// The header the credential goes in, for example `x-api-key` or `authorization`.
    pub credential_header: String,
    /// The value, for example `Bearer <token>`. Never logged or returned.
    #[serde(skip)]
    pub credential: String,
    /// The one path a worker may POST to, for example `v1/chat/completions`.
    pub path: String,
    /// The one model a worker may ask for: the one the policy chose.
    pub model: String,
    pub max_body_bytes: usize,
    /// Data classes this provider may receive (part 12, Data rules).
    pub allow: Vec<String>,
    /// Headers the broker sets itself, such as the client's name or a session id. The
    /// worker's own copies are dropped. Never a credential.
    #[serde(default)]
    pub set_headers: Vec<(String, String)>,
}

/// A request as the worker sent it.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A request the broker will send.
#[derive(Debug, Clone)]
pub struct Outbound {
    pub route: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("not an allowlisted destination: {0}")]
    NotAllowlisted(String),
    #[error("direct calls are refused; use the broker route /r/<route>/...: {0}")]
    Direct(String),
    #[error("body of {0} bytes is over the route's limit")]
    TooLarge(usize),
    #[error("data class {0} may not go to this provider")]
    DataClass(String),
    #[error("{0}")]
    RetentionExpired(String),
    #[error("not the call this route allows: {0}")]
    NotTheCall(String),
    #[error("the request carries a registered secret")]
    Secret,
    #[error("address {0} is not public")]
    Address(IpAddr),
    #[error("upstream: {0}")]
    Upstream(String),
}

/// Where refusals are recorded. The control plane writes them to the ledger.
pub trait Audit: Send + Sync {
    fn refused(&self, run: &str, target: &str, refusal: &Refusal);
}

/// Headers a worker may not set: they carry credentials or change routing.
const DROPPED: [&str; 7] = [
    "authorization",
    "x-api-key",
    "proxy-authorization",
    "cookie",
    "host",
    "content-length",
    "connection",
];

/// Request fields that would let the provider do more than answer with the chosen model:
/// fall back to another model, or fetch and run things on the worker's behalf, which
/// would be a way out to the network.
const REFUSED_FIELDS: [&str; 7] = [
    "models",
    "route",
    "preset",
    "plugins",
    "provider",
    "transforms",
    "web_search_options",
];

/// Checks a model call against its route and gives back the body to send. The body is
/// written again from what was checked, so a repeated key cannot mean one thing here and
/// another at the provider.
fn model_call(route: &Route, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>, Refusal> {
    let refuse = |why: String| Err(Refusal::NotTheCall(why));
    if !method.eq_ignore_ascii_case("POST") || path != route.path {
        return refuse(format!("{method} {path}"));
    }
    let Ok(Value::Object(call)) = serde_json::from_slice::<Value>(body) else {
        return refuse("the body is not a JSON object".into());
    };
    if call.get("model").and_then(Value::as_str) != Some(route.model.as_str()) {
        return refuse("another model than the policy chose".into());
    }
    if let Some(field) = REFUSED_FIELDS.iter().find(|f| call.contains_key(**f)) {
        return refuse(format!("the field {field}"));
    }
    // A tool of any other type is run by the provider, not by the worker's harness.
    let own_tools = match call.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(tools)) => tools.iter().all(|t| t["type"] == "function"),
        Some(_) => false,
    };
    if !own_tools {
        return refuse("a tool the provider runs".into());
    }
    serde_json::to_vec(&call).map_err(|e| Refusal::NotTheCall(e.to_string()))
}

pub struct Broker {
    pub run: String,
    pub data_class: String,
    pub routes: Vec<Route>,
    /// Secrets that must never leave in a request (part 17, data guard).
    pub registered_secrets: Vec<String>,
}

impl Broker {
    /// The data guard: everything is checked before any connection is opened.
    pub fn decide(&self, req: &Request) -> Result<Outbound, Refusal> {
        if req.method.eq_ignore_ascii_case("CONNECT") || req.target.contains("://") {
            return Err(Refusal::Direct(req.target.clone()));
        }
        let rest = req
            .target
            .strip_prefix("/r/")
            .ok_or_else(|| Refusal::NotAllowlisted(req.target.clone()))?;
        let (name, path) = rest.split_once('/').unwrap_or((rest, ""));
        let route = self
            .routes
            .iter()
            .find(|r| r.name == name)
            .ok_or_else(|| Refusal::NotAllowlisted(name.to_owned()))?;
        if req.body.len() > route.max_body_bytes {
            return Err(Refusal::TooLarge(req.body.len()));
        }
        if !route.allow.contains(&self.data_class) {
            return Err(Refusal::DataClass(self.data_class.clone()));
        }
        let carries = |s: &str| {
            !s.is_empty()
                && (req.headers.iter().any(|(_, v)| v.contains(s))
                    || req.target.contains(s)
                    || req.body.windows(s.len()).any(|w| w == s.as_bytes()))
        };
        if self
            .registered_secrets
            .iter()
            .map(String::as_str)
            .chain([route.credential.as_str()])
            .any(carries)
        {
            return Err(Refusal::Secret);
        }
        let body = model_call(route, &req.method, path, &req.body)?;
        let mut headers: Vec<(String, String)> = req
            .headers
            .iter()
            .filter(|(k, _)| !DROPPED.contains(&k.to_ascii_lowercase().as_str()))
            .filter(|(k, _)| {
                let set = &route.set_headers;
                !set.iter().any(|(name, _)| name.eq_ignore_ascii_case(k))
            })
            .chain(&route.set_headers)
            .cloned()
            .collect();
        headers.push((route.credential_header.clone(), route.credential.clone()));
        Ok(Outbound {
            route: route.name.clone(),
            method: req.method.clone(),
            url: format!("{}/{}", route.upstream.trim_end_matches('/'), path),
            headers,
            body,
        })
    }
}

/// The address check, on every connection: no loopback, private, link-local, cloud
/// metadata, unspecified, multicast or reserved address, and no IPv6 address that
/// carries one of those (mapped, NAT64 or 6to4).
pub fn check_address(addr: &SocketAddr) -> Result<(), Refusal> {
    let ip = addr.ip();
    let v4_bad = |v4: std::net::Ipv4Addr| check_address(&SocketAddr::new(v4.into(), 0)).is_err();
    let bad = match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || a == 0 // "this network"
                || a == 100 && (64..128).contains(&b) // shared address space
                || a == 192 && b == 0 && c == 0 // IETF protocol assignments
                || a == 198 && (18..20).contains(&b) // benchmarking
                || a >= 240 // reserved
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let embedded = |hi: u16, lo: u16| {
                std::net::Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
            };
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link-local
                || v6.to_ipv4_mapped().is_some_and(v4_bad)
                || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && v4_bad(embedded(s[6], s[7])) // NAT64
                || s[0] == 0x2002 && v4_bad(embedded(s[1], s[2])) // 6to4
        }
    };
    if bad {
        Err(Refusal::Address(ip))
    } else {
        Ok(())
    }
}
