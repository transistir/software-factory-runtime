//! The broker's socket: plain HTTP/1.1 from the worker over a per-attempt Unix socket,
//! one request per connection, forwarded over HTTPS by an [`Upstream`].

use std::io::{BufRead, BufReader, Read, Write};
use std::net::ToSocketAddrs;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::{Audit, Broker, Outbound, Refusal, Request, check_address};

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Sends an outbound request. Tests use a fake; the real one is [`Https`].
pub trait Upstream: Send + Sync {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal>;
}

/// How long a whole GET may take.
const GET_TIMEOUT: Duration = Duration::from_secs(30);

/// HTTPS to the provider. Checks every resolved address first and follows no redirect.
pub struct Https {
    agent: ureq::Agent,
}

impl Default for Https {
    fn default() -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirect would lead to a host whose address was never checked. (The checked
            // address itself is not pinned yet; see the limits in lib.rs.)
            .max_redirects(0)
            .https_only(true)
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl Upstream for Https {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        let up = |e: &dyn std::fmt::Display| Refusal::Upstream(e.to_string());
        let host = out
            .url
            .strip_prefix("https://")
            .ok_or_else(|| up(&"upstream must be https"))?;
        let authority = host.split('/').next().unwrap_or_default();
        let with_port = if authority.contains(':') {
            authority.to_owned()
        } else {
            format!("{authority}:443")
        };
        for addr in with_port.to_socket_addrs().map_err(|e| up(&e))? {
            check_address(&addr)?;
        }
        let mut builder = ureq::http::Request::builder()
            .method(out.method.as_str())
            .uri(&out.url);
        for (k, v) in &out.headers {
            builder = builder.header(k, v);
        }
        let request = builder.body(out.body.clone()).map_err(|e| up(&e))?;
        // A model call may take as long as its attempt, which has a limit of its own. A GET
        // reads something small before anything has started, and nothing else would end it.
        let limit = (out.method == "GET").then_some(GET_TIMEOUT);
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(limit)
            .build();
        let mut response = self.agent.run(request).map_err(|e| up(&e))?;
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = response.body_mut().read_to_vec().map_err(|e| up(&e))?;
        Ok(Response {
            status: response.status().as_u16(),
            headers,
            body,
        })
    }
}

/// The most bytes a request line and its headers may take together.
pub const MAX_HEAD_BYTES: u64 = 64 * 1024;
/// The most headers a request may carry.
pub const MAX_HEADERS: usize = 100;
/// The most requests served at once on one attempt's socket; more get a 503.
pub const MAX_CONNECTIONS: usize = 16;
/// How long the broker waits on a silent worker before closing the connection.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Serves the attempt's socket until the listener is closed.
pub fn serve(
    listener: UnixListener,
    broker: Arc<Broker>,
    upstream: Arc<dyn Upstream>,
    audit: Arc<dyn Audit>,
) {
    let open = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { break };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            let _ = write_response(&mut stream, &plain(503, "too many open requests"));
            continue;
        }
        let (broker, upstream, audit, open) = (
            broker.clone(),
            upstream.clone(),
            audit.clone(),
            open.clone(),
        );
        std::thread::spawn(move || {
            handle(stream, &broker, upstream.as_ref(), audit.as_ref());
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn handle(mut stream: UnixStream, broker: &Broker, upstream: &dyn Upstream, audit: &dyn Audit) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let max_body = broker
        .routes
        .iter()
        .map(|r| r.max_body_bytes)
        .max()
        .unwrap_or(0);
    let response = match read_request(&mut stream, max_body) {
        Err(Bad::TooLarge(target, length)) => {
            let refusal = Refusal::TooLarge(length);
            audit.refused(&broker.run, &target, &refusal);
            plain(413, &refusal.to_string())
        }
        Err(Bad::Malformed(e)) => plain(400, &e),
        Ok(req) => match broker.decide(&req).and_then(|out| upstream.send(&out)) {
            Ok(response) => response,
            Err(refusal) => {
                audit.refused(&broker.run, &req.target, &refusal);
                let status = if matches!(refusal, Refusal::Upstream(_)) {
                    502
                } else {
                    403
                };
                plain(status, &refusal.to_string())
            }
        },
    };
    let _ = write_response(&mut stream, &response);
    // Let the worker read the answer even when it is still sending a request that was
    // refused: stop writing, then discard a bounded amount of what is left.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = std::io::copy(&mut (&stream).take(1 << 20), &mut std::io::sink());
}

fn plain(status: u16, text: &str) -> Response {
    Response {
        status,
        headers: vec![("content-type".into(), "text/plain".into())],
        body: text.as_bytes().to_vec(),
    }
}

enum Bad {
    Malformed(String),
    /// The target and the declared length, refused before any of the body is read.
    TooLarge(String, usize),
}

impl From<&str> for Bad {
    fn from(e: &str) -> Self {
        Bad::Malformed(e.to_owned())
    }
}

/// Reads one request. The head is capped at [`MAX_HEAD_BYTES`] and [`MAX_HEADERS`], and
/// a body longer than `max_body` is refused before any memory is set aside for it.
fn read_request(stream: &mut UnixStream, max_body: usize) -> Result<Request, Bad> {
    let mut reader = BufReader::new(stream);
    let mut head_left = MAX_HEAD_BYTES;
    let mut next_line = |reader: &mut BufReader<&mut UnixStream>| -> Result<String, Bad> {
        let mut line = String::new();
        let n = reader
            .by_ref()
            .take(head_left)
            .read_line(&mut line)
            .map_err(|e| Bad::Malformed(e.to_string()))?;
        head_left -= n as u64;
        if !line.ends_with('\n') {
            return Err("request head too long or cut short".into());
        }
        Ok(line)
    };
    let line = next_line(&mut reader)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err("bad request line".into());
    };
    let (method, target) = (method.to_owned(), target.to_owned());
    let mut headers = Vec::new();
    loop {
        let header = next_line(&mut reader)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if headers.len() == MAX_HEADERS {
            return Err("too many headers".into());
        }
        let (k, v) = header.split_once(':').ok_or("bad header")?;
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    if find("transfer-encoding").is_some() {
        return Err("chunked request bodies are not supported; send content-length".into());
    }
    let length: usize = find("content-length")
        .map_or(Ok(0), |v| v.parse())
        .map_err(|_| "bad content-length")?;
    if length > max_body {
        return Err(Bad::TooLarge(target, length));
    }
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .map_err(|e| Bad::Malformed(e.to_string()))?;
    Ok(Request {
        method,
        target,
        headers,
        body,
    })
}

fn write_response(stream: &mut UnixStream, r: &Response) -> std::io::Result<()> {
    let mut out = format!("HTTP/1.1 {} -\r\n", r.status);
    for (k, v) in &r.headers {
        if !["content-length", "transfer-encoding", "connection"]
            .contains(&k.to_ascii_lowercase().as_str())
        {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    out.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        r.body.len()
    ));
    stream.write_all(out.as_bytes())?;
    stream.write_all(&r.body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A redirect would lead to an address nobody checked, over plain HTTP even.
    #[test]
    fn the_real_upstream_follows_no_redirect_and_speaks_https_only() {
        let https = Https::default();
        assert_eq!(https.agent.config().max_redirects(), 0);
        assert!(https.agent.config().https_only());
    }
}
