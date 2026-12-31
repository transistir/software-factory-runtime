//! The factory's own GitHub account. A GitHub App signs in with its private key and gets
//! tokens that last an hour, each for one repository and with no more permissions than the
//! factory names. Without an App the factory uses the fixed tokens it is given.
//!
//! The private key and the tokens stay in this process: no sandbox and no ledger entry holds
//! one, and no error text shows one.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject;
use serde_json::{Value, json};

/// How long one call may take, as for every other call to GitHub.
const TIMEOUT: Duration = Duration::from_secs(60);
/// GitHub ends a token after an hour. Ten minutes are left for the call that uses it.
const KEPT: Duration = Duration::from_secs(50 * 60);
/// A token is often needed right after a long build, so a short outage is waited out.
const TRIES: usize = 3;

/// What a call to GitHub signs in with.
#[derive(Clone)]
pub enum Credential {
    /// A token somebody made by hand, such as a fine-grained one of the owner's.
    Fixed(String),
    /// The App on one repository.
    App(Arc<Installation>),
}

impl Credential {
    /// The token to use now. Ask again for every call: an App's token runs out.
    pub fn token(&self) -> Result<String, String> {
        match self {
            Self::Fixed(token) => Ok(token.clone()),
            Self::App(installation) => installation.token(),
        }
    }

    /// The token this process holds right now, if any, so that a guard can look for it.
    pub fn held(&self) -> Option<String> {
        match self {
            Self::Fixed(token) => Some(token.clone()),
            Self::App(installation) => {
                let kept = installation.kept.lock().unwrap();
                kept.as_ref().map(|(token, _)| token.clone())
            }
        }
    }
}

impl From<String> for Credential {
    fn from(token: String) -> Self {
        Self::Fixed(token)
    }
}

impl From<&str> for Credential {
    fn from(token: &str) -> Self {
        Self::Fixed(token.to_owned())
    }
}

pub struct App {
    id: String,
    key: RsaKeyPair,
    api: String,
    agent: ureq::Agent,
}

/// The App on one repository, with the permissions its tokens may have there.
pub struct Installation {
    app: Arc<App>,
    /// `owner/name`.
    repo: String,
    permissions: Value,
    kept: Mutex<Option<(String, Instant)>>,
}

impl App {
    /// `id` is the App's client id or number; `key` is the `.pem` file GitHub gave for it.
    pub fn open(id: &str, key: &Path) -> Result<Self, String> {
        let shown = key.display();
        let mode = std::fs::metadata(key)
            .map_err(|e| format!("the GitHub App's key {shown}: {e}"))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "other users can reach the GitHub App's key; run: chmod 600 {shown}"
            ));
        }
        let pem = std::fs::read(key).map_err(|e| format!("the GitHub App's key {shown}: {e}"))?;
        Self::new(id, &pem, "https://api.github.com")
    }

    fn new(id: &str, pem: &[u8], api: &str) -> Result<Self, String> {
        // GitHub gives PKCS#1; a key that was converted is PKCS#8. The reasons a key is
        // refused stay out of the text, in case one of them quotes it.
        let key = match PrivateKeyDer::from_pem_slice(pem) {
            Ok(PrivateKeyDer::Pkcs1(der)) => RsaKeyPair::from_der(der.secret_pkcs1_der()).ok(),
            Ok(PrivateKeyDer::Pkcs8(der)) => RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()).ok(),
            _ => None,
        };
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(TIMEOUT))
            .build();
        Ok(Self {
            id: id.to_owned(),
            key: key.ok_or("the GitHub App's key is not an RSA private key in PEM form")?,
            api: api.to_owned(),
            agent: config.into(),
        })
    }

    /// Proves to GitHub that this is the App, for the next nine minutes.
    fn jwt(&self) -> Result<String, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_secs();
        // GitHub takes at most ten minutes, and asks for a minute back in case a clock is off.
        let claims = json!({ "iat": now - 60, "exp": now + 540, "iss": self.id });
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut signature = vec![0; self.key.public_modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signed.as_bytes(),
                &mut signature,
            )
            .map_err(|_| "the GitHub App's key cannot sign")?;
        Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    /// One call as the App itself. Repeating a call here is harmless: at worst GitHub makes
    /// a second token.
    fn call(&self, path: &str, body: Option<&Value>) -> Result<(u16, Value), String> {
        let mut last = String::new();
        for tried in 0..TRIES {
            std::thread::sleep(Duration::from_secs(2 * tried as u64));
            let url = format!("{}{path}", self.api);
            let bearer = format!("Bearer {}", self.jwt()?);
            let answer = match body {
                None => headers(self.agent.get(url), &bearer).call(),
                Some(body) => headers(self.agent.post(url), &bearer).send_json(body),
            };
            match answer {
                Ok(mut r) if r.status().as_u16() < 500 => {
                    let json = r.body_mut().read_json().unwrap_or(Value::Null);
                    return Ok((r.status().as_u16(), json));
                }
                Ok(r) => last = format!("HTTP {}", r.status().as_u16()),
                Err(e) => last = e.to_string(),
            }
        }
        Err(format!("GitHub App: {last}"))
    }

    /// The login GitHub shows on what the App writes, such as `my-factory[bot]`.
    pub fn login(&self) -> Result<String, String> {
        let (status, app) = self.call("/app", None)?;
        match app["slug"].as_str() {
            Some(slug) if status == 200 => Ok(format!("{slug}[bot]")),
            _ => Err(refused(
                "GitHub does not know this App and key",
                status,
                &app,
            )),
        }
    }

    /// The App on `repo` (`owner/name`). Its tokens get `permissions` there and nothing else,
    /// whatever else the App may do. Nothing is asked of GitHub until a token is needed.
    pub fn on(self: &Arc<Self>, repo: &str, permissions: Value) -> Credential {
        Credential::App(Arc::new(Installation {
            app: self.clone(),
            repo: repo.to_owned(),
            permissions,
            kept: Mutex::new(None),
        }))
    }
}

impl Installation {
    fn token(&self) -> Result<String, String> {
        let mut kept = self.kept.lock().unwrap();
        if let Some((token, since)) = kept.as_ref()
            && since.elapsed() < KEPT
        {
            return Ok(token.clone());
        }
        let asked = Instant::now();
        let token = self.fresh()?;
        *kept = Some((token.clone(), asked));
        Ok(token)
    }

    fn fresh(&self) -> Result<String, String> {
        let repo = &self.repo;
        let path = format!("/repos/{repo}/installation");
        let (status, found) = self.app.call(&path, None)?;
        let id = match found["id"].as_u64() {
            Some(id) if status == 200 => id,
            _ => {
                let what = format!("the GitHub App is not installed on {repo}");
                return Err(refused(&what, status, &found));
            }
        };
        let name = repo.rsplit('/').next().unwrap_or_default();
        let body = json!({ "repositories": [name], "permissions": self.permissions });
        let path = format!("/app/installations/{id}/access_tokens");
        let (status, made) = self.app.call(&path, Some(&body))?;
        match made["token"].as_str() {
            Some(token) if status == 201 => Ok(token.to_owned()),
            _ => {
                let what = format!("the GitHub App got no token for {repo}");
                Err(refused(&what, status, &made))
            }
        }
    }
}

fn headers<B>(request: ureq::RequestBuilder<B>, bearer: &str) -> ureq::RequestBuilder<B> {
    request
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "factory")
        .header("authorization", bearer)
}

/// What GitHub said, without the rest of its answer: that may hold a token.
fn refused(what: &str, status: u16, answer: &Value) -> String {
    let why = answer["message"].as_str().unwrap_or("no reason given");
    format!("{what}: HTTP {status}: {why}")
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
    use base64::engine::general_purpose::STANDARD;

    use super::*;

    /// A new key, in PEM form as GitHub gives it (PKCS#1) and as `openssl` converts it (PKCS#8).
    fn key() -> (Vec<u8>, String, String) {
        let pair = RsaKeyPair::generate(KeySize::Rsa2048).unwrap();
        let der = AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&pair).unwrap();
        let der = der.as_ref();
        let pem = |kind: &str, der: &[u8]| {
            // Put together here, so that no scanner takes this file for a key.
            let line = |end: &str| format!("-----{end} {kind}PRIVATE KEY-----\n");
            let body = STANDARD.encode(der);
            format!("{}{body}\n{}", line("BEGIN"), line("END"))
        };
        // A 2048-bit key's PKCS#8 form is 26 bytes and then the PKCS#1 form.
        (
            pair.public_key().as_ref().to_vec(),
            pem("RSA ", &der[26..]),
            pem("", der),
        )
    }

    /// Answers one call after the other and passes on each request's head and body.
    fn github(answers: Vec<(u16, Value)>) -> (String, Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (send, receive) = channel();
        std::thread::spawn(move || {
            for (status, answer) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    reader.read_line(&mut head).unwrap();
                }
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, v)| v.trim().parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                send.send((head, String::from_utf8(body).unwrap())).unwrap();
                let answer = answer.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        (url, receive)
    }

    fn bearer(head: &str) -> &str {
        let line = head.lines().find(|l| l.starts_with("authorization: "));
        line.unwrap()
            .strip_prefix("authorization: Bearer ")
            .unwrap()
    }

    #[test]
    fn a_token_is_for_one_repository_and_is_used_again_until_it_is_old() {
        let (public, pem, _) = key();
        let made = |token: &str| (201, json!({ "token": token }));
        let found = || (200, json!({ "id": 42 }));
        let (url, asked) = github(vec![found(), made("ghs_one"), found(), made("ghs_two")]);
        let app = Arc::new(App::new("Iv1.abc", pem.as_bytes(), &url).unwrap());
        let on = app.on("factory-fork/guia-la", json!({ "contents": "write" }));
        assert_eq!(on.held(), None);
        assert_eq!(on.token().unwrap(), "ghs_one");
        // A copy shares the token.
        assert_eq!(on.clone().token().unwrap(), "ghs_one");
        assert_eq!(on.held().unwrap(), "ghs_one");

        let (head, _) = asked.recv().unwrap();
        assert!(head.starts_with("GET /repos/factory-fork/guia-la/installation "));
        // GitHub checks the signature with the App's public key.
        let (signed, signature) = bearer(&head).rsplit_once('.').unwrap();
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &public)
            .verify(signed.as_bytes(), &signature)
            .unwrap();
        let (_, claims) = signed.split_once('.').unwrap();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        let time = |k: &str| claims[k].as_u64().unwrap();
        assert_eq!(claims["iss"], "Iv1.abc");
        assert_eq!(time("exp") - time("iat"), 600);

        let (head, body) = asked.recv().unwrap();
        assert!(head.starts_with("POST /app/installations/42/access_tokens "));
        let wanted = json!({ "repositories": ["guia-la"], "permissions": { "contents": "write" } });
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), wanted);

        // Fifty minutes later the next call gets a new one.
        let Credential::App(installation) = &on else {
            unreachable!()
        };
        installation.kept.lock().unwrap().as_mut().unwrap().1 -= KEPT;
        assert_eq!(on.token().unwrap(), "ghs_two");
    }

    #[test]
    fn the_login_is_the_apps_bot() {
        let (_, _, pkcs8) = key();
        let (url, _asked) = github(vec![(200, json!({ "slug": "my-factory" }))]);
        let app = App::new("1", pkcs8.as_bytes(), &url).unwrap();
        assert_eq!(app.login().unwrap(), "my-factory[bot]");
    }

    #[test]
    fn a_short_outage_is_waited_out_and_a_refusal_is_not() {
        let (_, pem, _) = key();
        let missing = (404, json!({ "message": "Not Found" }));
        let (url, asked) = github(vec![(502, Value::Null), missing]);
        let app = Arc::new(App::new("1", pem.as_bytes(), &url).unwrap());
        let why = app.on("a/b", json!({})).token().unwrap_err();
        assert_eq!(
            why,
            "the GitHub App is not installed on a/b: HTTP 404: Not Found"
        );
        assert_eq!(asked.iter().count(), 2);
    }

    #[test]
    fn a_key_others_can_read_or_that_is_none_is_refused() {
        let (_, pem, _) = key();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.pem");
        let mode = |m| std::fs::set_permissions(&path, PermissionsExt::from_mode(m)).unwrap();
        std::fs::write(&path, &pem).unwrap();
        mode(0o640);
        let why = App::open("1", &path).err().unwrap();
        assert!(why.contains("chmod 600"), "{why}");
        mode(0o600);
        assert!(App::open("1", &path).is_ok());
        std::fs::write(&path, "not a key").unwrap();
        let why = App::open("1", &path).err().unwrap();
        assert!(why.contains("not an RSA private key"), "{why}");
    }

    #[test]
    fn a_fixed_token_is_passed_on() {
        let fixed = Credential::from("t");
        assert_eq!(
            (fixed.token().unwrap(), fixed.held().unwrap()),
            ("t".into(), "t".into())
        );
    }
}
