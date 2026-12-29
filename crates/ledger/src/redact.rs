//! Secrets never enter the ledger (part 11, "Data minimization"; fixture LG5).
//!
//! Every text field of every event is scanned before anything is written. A token-like
//! string makes the whole event refused, so the bytes never reach SQLite: not the
//! table, not the write-ahead log, not a rolled-back page. The caller gets
//! `SECRET_DETECTED` with the field and the *shape* that was found, never the value.
//!
//! What counts as token-like is not defined by the specification. This detector knows
//! these shapes, and only these:
//!
//! - known token prefixes (GitHub, OpenAI, Anthropic, Slack, GitLab, npm, Hugging Face,
//!   AWS access key ids, Google API keys);
//! - JSON Web Tokens and PEM private keys;
//! - `Bearer <value>`;
//! - a value assigned to a field named like a secret (`GITHUB_TOKEN=...`, `"password": "..."`);
//! - an opaque run of 32 or more characters holding upper-case, lower-case and digits.
//!
//! Hex-only strings (commit ids, SHA-256 digests) and UUIDs are not flagged. The last
//! rule can refuse a legitimate long mixed-case identifier: refusing is the safe side,
//! and the error is visible.

use crate::error::LedgerError;
use crate::event::NewEvent;

/// Longest first: `sk-ant-` and `sk-proj-` must win over `sk-`.
const PREFIXES: &[(&str, usize, &str)] = &[
    ("github_pat_", 20, "github-token"),
    ("ghp_", 20, "github-token"),
    ("gho_", 20, "github-token"),
    ("ghu_", 20, "github-token"),
    ("ghs_", 20, "github-token"),
    ("ghr_", 20, "github-token"),
    ("sk-ant-", 20, "api-key"),
    ("sk-proj-", 20, "api-key"),
    ("sk-", 20, "api-key"),
    ("xoxb-", 10, "slack-token"),
    ("xoxa-", 10, "slack-token"),
    ("xoxp-", 10, "slack-token"),
    ("xoxr-", 10, "slack-token"),
    ("xoxs-", 10, "slack-token"),
    ("glpat-", 10, "gitlab-token"),
    ("npm_", 30, "npm-token"),
    ("hf_", 30, "huggingface-token"),
];

/// Field names a secret is assigned to. Matched case-insensitively, at the end of a word.
const LABELS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "accesskey",
    "private_key",
    "privatekey",
    "credential",
    "credentials",
];

/// Values that stand for "put a secret here" rather than being one.
const PLACEHOLDERS: &[&str] = &[
    "redacted",
    "[redacted]",
    "null",
    "none",
    "true",
    "false",
    "changeme",
    "change_me",
    "xxx",
    "your_token",
    "your_password",
    "...",
    "********",
    "<secret>",
    "${secret}",
];

/// The smallest length of an opaque mixed-case run that counts as token-like.
const OPAQUE_MIN_LEN: usize = 32;

/// Refuse the event if any of its text fields holds a token-like string.
pub(crate) fn check(event: &NewEvent) -> Result<(), LedgerError> {
    let refuse = |value: &str, field: &str| check_str(value, &event.kind, field);
    refuse(&event.kind, "kind")?;
    if let Some(issue) = &event.issue {
        refuse(issue, "issue")?;
    }
    if let Some(task) = &event.task {
        refuse(task, "task")?;
    }
    refuse(&event.actor.id, "actor.id")?;
    refuse(&event.policy_version, "policy_version")?;
    check_value(&event.payload, &event.kind, "payload")
}

/// The shape of the first token-like string in `text`, if any.
pub fn find(text: &str) -> Option<&'static str> {
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY-----") {
        return Some("private-key");
    }
    if let Some(shape) = bearer(text) {
        return Some(shape);
    }
    for word in text.split(|c: char| !is_word_char(c)) {
        // A JWT is three dot-separated segments that a word split keeps together.
        if word.starts_with("eyJ") && jwt(word) {
            return Some("jwt");
        }
        // `GITHUB_TOKEN=ghp_...` is one word; the token starts after the `=`.
        for segment in word.split(['.', '=', '+']) {
            if let Some(shape) = prefixed(segment).or_else(|| opaque(segment)) {
                return Some(shape);
            }
        }
    }
    labelled(text)
}

/// Scan one text field; `path` names the field in the error.
pub fn check_str(text: &str, kind: &str, path: &str) -> Result<(), LedgerError> {
    match find(text) {
        Some(shape) => Err(LedgerError::SecretDetected {
            kind: kind.to_owned(),
            field: path.to_owned(),
            shape,
        }),
        None => Ok(()),
    }
}

/// What is left out instead of stored: see [`storable`].
pub(crate) const OMITTED: &str = "[omitted: token-like text]";

/// Text from outside the ledger, made storable and printable: the destination's own
/// id or the reason it gives, or the id of somebody whose approval was refused.
///
/// This does not refuse the way [`check`] refuses an event. An outcome has to be
/// recordable: a `done` effect whose answer could not be written would stay `unknown`
/// for good. A token-like string is replaced by a marker that says something was left
/// out, and the rest of the text with it.
pub(crate) fn storable(text: &str) -> String {
    if find(text).is_some() {
        OMITTED.to_owned()
    } else {
        text.to_owned()
    }
}

fn check_value(value: &serde_json::Value, kind: &str, path: &str) -> Result<(), LedgerError> {
    match value {
        serde_json::Value::String(text) => check_str(text, kind, path),
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                check_value(item, kind, &format!("{path}[{index}]"))?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                check_str(key, kind, &format!("{path}.{key}"))?;
                check_value(item, kind, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Characters that stay inside one word: letters, digits and the punctuation secrets
/// are made of. Everything else (`/`, `:`, `@`, quotes, brackets, whitespace) splits.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '=' | '.')
}

fn prefixed(word: &str) -> Option<&'static str> {
    if let Some(tail) = word
        .strip_prefix("AKIA")
        .or_else(|| word.strip_prefix("ASIA"))
        && tail.len() == 16
        && tail
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Some("aws-access-key-id");
    }
    if word.starts_with("AIza") && word.len() >= 35 {
        return Some("google-api-key");
    }
    let (prefix, min_tail, shape) = PREFIXES.iter().find(|(p, _, _)| word.starts_with(p))?;
    let tail = &word[prefix.len()..];
    let alphanumerics = tail.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    (alphanumerics >= *min_tail && tail.chars().any(|c| c.is_ascii_digit())).then_some(shape)
}

fn opaque(word: &str) -> Option<&'static str> {
    let mut upper = false;
    let mut lower = false;
    let mut digit = false;
    let mut length = 0;
    for c in word.chars() {
        length += 1;
        match c {
            'A'..='Z' => upper = true,
            'a'..='z' => lower = true,
            '0'..='9' => digit = true,
            _ => {}
        }
    }
    (length >= OPAQUE_MIN_LEN && upper && lower && digit).then_some("opaque-secret")
}

fn jwt(word: &str) -> bool {
    let mut segments = word.split('.');
    let base64url = |s: &str, min: usize| {
        s.len() >= min
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    };
    let header = segments.next().is_some_and(|s| base64url(s, 12));
    let claims = segments.next().is_some_and(|s| base64url(s, 12));
    let signature = segments.next().is_some_and(|s| base64url(s, 8));
    header && claims && signature && segments.next().is_none()
}

fn bearer(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(6))
        .filter(|&i| i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        .filter(|&i| bytes[i..].starts_with(b"Bearer") || bytes[i..].starts_with(b"bearer"))
        .find_map(|i| {
            let rest = &text[i + 6..];
            let value = rest.trim_start_matches(' ');
            let end = value
                .char_indices()
                .find(|(_, c)| {
                    !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '='))
                })
                .map_or(value.len(), |(n, _)| n);
            (end >= 16).then_some("bearer-token")
        })
}

/// A value of at least eight characters assigned to a secret-named field.
fn labelled(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    for label in LABELS {
        let needle = label.as_bytes();
        if bytes.len() < needle.len() {
            continue;
        }
        for i in 0..=bytes.len() - needle.len() {
            // Cheap filter first: most positions do not even start a label.
            if !bytes[i].eq_ignore_ascii_case(&needle[0]) {
                continue;
            }
            let at_word_start =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let matches = at_word_start && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle);
            let after = i + needle.len();
            let at_word_end = bytes
                .get(after)
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'));
            if matches && at_word_end && secret_value(&text[after..]).is_some() {
                return Some("labelled-secret");
            }
        }
    }
    None
}

/// From just after a secret-named field: `: "value"` or `= value`. Returns `None` for
/// placeholders, booleans, numbers and anything shorter than eight characters.
fn secret_value(rest: &str) -> Option<()> {
    let rest = rest.trim_start_matches(['"', '\'']).trim_start();
    let value = ["=>", ":=", ":"]
        .iter()
        .find_map(|mark| rest.strip_prefix(mark))
        .or_else(|| rest.strip_prefix('='))?;
    let value = value.trim_start().trim_start_matches(['"', '\'']);
    let end = value
        .char_indices()
        .find(|(_, c)| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '}' | ')' | ';'))
        .map_or(value.len(), |(n, _)| n);
    let candidate = &value[..end];
    if candidate.len() < 8 || candidate.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let lower = candidate.to_ascii_lowercase();
    let placeholder = PLACEHOLDERS.contains(&lower.as_str())
        || lower.starts_with(['$', '<', '{', '%'])
        || lower.contains("...");
    (!placeholder).then_some(())
}

#[cfg(test)]
mod tests {
    use super::find;

    /// `(text, shape of the first token-like string, or none)`.
    const CASES: &[(&str, Option<&str>)] = &[
        // Known token shapes.
        (
            "run with GITHUB_TOKEN=ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T to reproduce",
            Some("github-token"),
        ),
        (
            "token: ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T",
            Some("github-token"),
        ),
        (
            "github_pat_11ABCDEFG0abcdefghijklmnopqrstuvwxyz1234567890",
            Some("github-token"),
        ),
        (
            "key = sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            Some("api-key"),
        ),
        (
            "sk-proj-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCdEfGh",
            Some("api-key"),
        ),
        (
            "xoxb-123456789012-1234567890123-AbCdEfGhIjKlMnOpQrStUv",
            Some("slack-token"),
        ),
        ("glpat-AbCdEfGh1jKlMnOpQrStUvWxYz", Some("gitlab-token")),
        ("AKIAABCDEFGHIJKLMNOP", Some("aws-access-key-id")),
        (
            "AIzaSyA1234567890abcdefghijklmnopqrstuv",
            Some("google-api-key"),
        ),
        (
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            Some("bearer-token"),
        ),
        (
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow-----END RSA PRIVATE KEY-----",
            Some("private-key"),
        ),
        // A secret-named field with a value.
        (
            r#"{"password": "hunter2hunter2hunter2"}"#,
            Some("labelled-secret"),
        ),
        (
            "export API_KEY=AbCdEfGhIjKlMnOpQrStUvWxYz",
            Some("labelled-secret"),
        ),
        (
            "client-secret: AbCdEfGhIjKlMnOpQrStUvWxYz",
            Some("labelled-secret"),
        ),
        // An opaque mixed-case run.
        (
            "value Ab3dEf7hIj9lMn2pQr5tUv8xYz1cDe4gHj6k",
            Some("opaque-secret"),
        ),
        // Nothing token-like: ids, hashes, paths, urls, counts, placeholders.
        ("candidate 0f3a5c7d9b1e3f5a7c9d1b3e5f7a9c1d3e5f7a9b", None),
        ("3f2b8c1e-9a4d-4c6e-8f1a-2b3c4d5e6f7a", None),
        (
            "https://api.github.com/repos/luandro/guia-la/pulls/12",
            None,
        ),
        ("push:luandro/guia-la:fix-42#1", None),
        ("sha256-AbCdEfGhIjKlMnOp", None),
        ("intent.resend_approved", None),
        ("task-scheduler-v2-queue-worker-with-a-long-name", None),
        (
            r#"{"tokens": 12345678, "token_count": 12345678, "idempotency_key": "op#1"}"#,
            None,
        ),
        (
            r#"{"token": null, "password": "<your password>", "secret": "${SECRET}"}"#,
            None,
        ),
        ("ledger", None),
        ("", None),
        ("ghp_", None),
        ("sk-1234", None),
    ];

    #[test]
    fn detects_the_shapes_it_knows_and_leaves_ids_alone() {
        for (text, expected) in CASES {
            assert_eq!(find(text), *expected, "{text:?}");
        }
    }

    #[test]
    fn outside_text_is_left_out_whole_when_it_is_token_like() {
        use super::{OMITTED, storable};
        assert_eq!(
            storable("503 Service Unavailable"),
            "503 Service Unavailable"
        );
        assert_eq!(storable(""), "");
        for text in [
            "bad credentials: ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T",
            "Ab3dEf7hIj9lMn2pQr5tUv8xYz1cDe4gHj6kQr9t",
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        ] {
            assert_eq!(storable(text), OMITTED, "{text}");
        }
    }

    #[test]
    fn scans_json_by_field_and_names_the_field() {
        let event = crate::event::NewEvent::new(
            "model.output",
            crate::event::Actor::model("gpt-5.4"),
            serde_json::json!({ "output": [{ "text": "fine" }, { "text": "see xoxp-1234567890-abcdef" }] }),
        );
        let error = super::check(&event).unwrap_err();
        assert!(
            matches!(
                error,
                crate::LedgerError::SecretDetected { ref field, .. } if field == "payload.output[1].text"
            ),
            "{error}"
        );
    }
}
