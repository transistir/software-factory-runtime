//! What an attempt cost, read by the broker's side of the model route, never from the
//! worker's own report.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use broker::server::{Response, Upstream};
use broker::{Outbound, Refusal};
use policy::RetentionExpired;
use serde::Serialize;
use serde_json::Value;
use time::{Date, OffsetDateTime};

/// Totals over one attempt's model calls. A provider that reports no usage is counted
/// in `unreported`, so a zero is never mistaken for a free call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub requests: u64,
    /// Calls that got no successful answer.
    pub failed: u64,
    /// The last call that ended failed on the network, or with an answer that says to come
    /// back later (408, 429, 5xx); see [`Usage::outage`]. A call still open when the time ran out does not count:
    /// most time-outs fall in one, and the change is to blame for those.
    pub unavailable: bool,
    /// Successful calls whose answer carried no token counts.
    pub unreported: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The models the provider says answered.
    pub served_models: BTreeSet<String>,
    /// The last answer that refused the account or its key (401, 402 or 403).
    #[serde(skip)]
    pub denied: Option<u16>,
    /// Whether that refusal still stands: no call since got another answer from the provider.
    /// An outage after it says nothing about the key.
    #[serde(skip)]
    pub refusing: bool,
    /// How the last failed call ended: its HTTP status, or that no answer came. Never the
    /// provider's words.
    #[serde(skip)]
    pub last_failed: Option<String>,
    /// A call blocked locally after the agreement ended. It never reached the provider.
    #[serde(skip)]
    pub retention_expired: Option<RetentionExpired>,
}

impl Usage {
    /// Whether the provider was down for the whole attempt. After one answer the model has
    /// worked and cost money, so a later failure waits for the owner: a worker could
    /// otherwise earn more builds by letting its last call fail.
    pub fn outage(&self) -> bool {
        self.unavailable && !self.refusing && !self.answered()
    }

    /// Whether the provider refuses the account or its key and never answered: the owner's to
    /// mend, and no fault of the change.
    pub fn refused(&self) -> bool {
        self.refusing && !self.answered()
    }

    /// Whether the model answered at least once.
    pub fn answered(&self) -> bool {
        self.requests > self.failed
    }

    fn add(&mut self, response: &Response) {
        self.unavailable = matches!(response.status, 408 | 429 | 500..=599);
        if !(200..300).contains(&response.status) {
            self.failed += 1;
            self.last_failed = Some(format!("HTTP {}", response.status));
            if matches!(response.status, 401..=403) {
                self.denied = Some(response.status);
                self.refusing = true;
            } else if !self.unavailable {
                self.refusing = false;
            }
            return;
        }
        let text = String::from_utf8_lossy(&response.body);
        // One JSON object, or a stream of `data:` lines whose last usage is the total.
        let chunks: Vec<Value> = match serde_json::from_str(&text) {
            Ok(whole) => vec![whole],
            Err(_) => text
                .lines()
                .filter_map(|l| serde_json::from_str(l.strip_prefix("data:")?.trim()).ok())
                .collect(),
        };
        for chunk in &chunks {
            if let Some(model) = chunk["model"].as_str() {
                self.served_models.insert(model.to_owned());
            }
        }
        let counts = chunks.iter().rev().find_map(|c| {
            Some((
                c["usage"]["prompt_tokens"].as_u64()?,
                c["usage"]["completion_tokens"].as_u64()?,
            ))
        });
        match counts {
            Some((input, output)) => {
                self.input_tokens += input;
                self.output_tokens += output;
            }
            None => self.unreported += 1,
        }
    }
}

/// An upstream that counts what passes through it.
pub(crate) struct Metered {
    inner: Arc<dyn Upstream>,
    zero_retention_through: Option<Date>,
    seen: Mutex<Usage>,
}

impl Metered {
    pub(crate) fn new(inner: Arc<dyn Upstream>, zero_retention_through: Option<Date>) -> Self {
        Self {
            inner,
            zero_retention_through,
            seen: Mutex::default(),
        }
    }

    pub(crate) fn usage(&self) -> Usage {
        self.seen.lock().unwrap().clone()
    }

    fn send_on(&self, out: &Outbound, today: Date) -> Result<Response, Refusal> {
        if let Err(expired) =
            RetentionExpired::check(&out.route, self.zero_retention_through, today)
        {
            self.seen.lock().unwrap().retention_expired = Some(expired);
            return Err(Refusal::RetentionExpired(expired.to_string()));
        }
        let answer = self.inner.send(out);
        let mut seen = self.seen.lock().unwrap();
        seen.requests += 1;
        match &answer {
            Ok(response) => seen.add(response),
            Err(refusal) => {
                seen.failed += 1;
                seen.unavailable = matches!(refusal, Refusal::Upstream(_));
                seen.last_failed = Some("no answer".into());
            }
        }
        answer
    }
}

impl Upstream for Metered {
    fn send(&self, out: &Outbound) -> Result<Response, Refusal> {
        self.send_on(out, OffsetDateTime::now_utc().date())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_call_checks_the_utc_day_before_sending() {
        struct Count(Mutex<usize>);
        impl Upstream for Count {
            fn send(&self, _: &Outbound) -> Result<Response, Refusal> {
                *self.0.lock().unwrap() += 1;
                Ok(response(200, "{}"))
            }
        }
        let inner = Arc::new(Count(Mutex::new(0)));
        let last_day = time::Date::from_calendar_date(2026, time::Month::December, 31).unwrap();
        let next_day = last_day.next_day().unwrap();
        let metered = Metered::new(inner.clone(), Some(last_day));
        let out = Outbound {
            route: "opencode-go".into(),
            method: "POST".into(),
            url: String::new(),
            headers: vec![],
            body: vec![],
        };
        assert!(metered.send_on(&out, last_day).is_ok());
        let refusal = metered.send_on(&out, next_day).unwrap_err().to_string();
        for detail in [
            "2026-12-31",
            "https://opencode.ai/docs/go/",
            "strong_build.zero_retention_through",
        ] {
            assert!(refusal.contains(detail), "{refusal}");
        }
        assert_eq!(*inner.0.lock().unwrap(), 1);
        assert_eq!(metered.usage().requests, 1);
        assert!(metered.usage().retention_expired.is_some());
        let undated = Metered::new(inner.clone(), None);
        let refusal = undated.send_on(&out, next_day).unwrap_err().to_string();
        assert!(refusal.contains("strong_build.zero_retention_through"));
        assert_eq!(*inner.0.lock().unwrap(), 1);
        let free = Outbound {
            route: "openrouter".into(),
            ..out
        };
        assert!(undated.send_on(&free, next_day).is_ok());
        assert_eq!(*inner.0.lock().unwrap(), 2);
    }

    fn response(status: u16, body: &str) -> Response {
        Response {
            status,
            headers: vec![],
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn only_a_provider_that_never_answered_is_an_outage() {
        struct Script(Mutex<Vec<u16>>);
        impl Upstream for Script {
            fn send(&self, _: &Outbound) -> Result<Response, Refusal> {
                match self.0.lock().unwrap().remove(0) {
                    0 => Err(Refusal::Upstream("no route".into())),
                    status => Ok(response(status, "{}")),
                }
            }
        }
        for (answers, outage, refused) in [
            (vec![503], true, false),
            (vec![429, 0], true, false),
            (vec![200, 503], false, false),
            (vec![503, 200, 0], false, false),
            (vec![503, 400], false, false),
            (vec![200], false, false),
            (vec![401], false, true),
            (vec![503, 402], false, true),
            (vec![200, 403], false, false),
            // An outage does not show that the key was mended; any other answer does.
            (vec![401, 503], false, true),
            (vec![401, 0], false, true),
            (vec![401, 400], false, false),
            (vec![401, 503, 400], false, false),
            (vec![401, 400, 503], true, false),
        ] {
            let metered = Metered::new(Arc::new(Script(Mutex::new(answers.clone()))), None);
            let out = Outbound {
                route: "r".into(),
                method: "POST".into(),
                url: "https://model.example/".into(),
                headers: vec![],
                body: vec![],
            };
            for _ in &answers {
                let _ = metered.send(&out);
            }
            let usage = metered.usage();
            assert_eq!(
                (usage.outage(), usage.refused()),
                (outage, refused),
                "{answers:?}"
            );
        }
        assert!(!Usage::default().outage());
    }

    /// An HTTP 200 may hold no answer at all.
    #[test]
    fn an_error_or_an_empty_body_is_no_output() {
        for body in [
            "",
            r#"{"error":{"message":"overloaded","code":502}}"#,
            "data: {\"error\":{\"message\":\"overloaded\"}}\n\ndata: [DONE]\n\n",
        ] {
            let mut usage = Usage::default();
            usage.add(&response(200, body));
            assert_eq!((usage.output_tokens, usage.unreported), (0, 1), "{body}");
        }
    }

    /// Answers with HTTP 429 once, then with nothing.
    struct Drops(Mutex<bool>);

    impl Upstream for Drops {
        fn send(&self, _: &Outbound) -> Result<Response, Refusal> {
            if std::mem::replace(&mut *self.0.lock().unwrap(), true) {
                return Err(Refusal::Upstream("connection reset".into()));
            }
            Ok(response(429, "{}"))
        }
    }

    /// A call without an answer replaces the status of an earlier failure.
    #[test]
    fn the_last_failure_may_be_no_answer() {
        let metered = Metered::new(Arc::new(Drops(Mutex::new(false))), None);
        let out = Outbound {
            route: "openrouter".into(),
            method: "POST".into(),
            url: String::new(),
            headers: vec![],
            body: vec![],
        };
        assert!(metered.send(&out).is_ok());
        assert_eq!(metered.usage().last_failed.as_deref(), Some("HTTP 429"));
        assert!(metered.send(&out).is_err());
        assert_eq!(metered.usage().last_failed.as_deref(), Some("no answer"));
        assert_eq!(metered.usage().failed, 2);
    }

    #[test]
    fn counts_streams_objects_failures_and_silence_apart() {
        let mut usage = Usage::default();
        usage.add(&response(
            200,
            "data: {\"model\":\"m1\",\"choices\":[]}\n\ndata: {\"model\":\"m1\",\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\ndata: [DONE]\n\n",
        ));
        usage.add(&response(
            200,
            r#"{"model":"m2","usage":{"prompt_tokens":5,"completion_tokens":1}}"#,
        ));
        usage.add(&response(200, "data: {\"model\":\"m1\"}\n\n"));
        usage.add(&response(429, r#"{"error":"slow down"}"#));
        assert_eq!((usage.input_tokens, usage.output_tokens), (15, 4));
        assert_eq!((usage.unreported, usage.failed), (1, 1));
        assert_eq!(usage.denied, None);
        assert_eq!(usage.last_failed.as_deref(), Some("HTTP 429"));
        usage.add(&response(402, "{}"));
        assert_eq!(usage.denied, Some(402));
        assert_eq!(usage.last_failed.as_deref(), Some("HTTP 402"));
        assert_eq!(
            usage.served_models,
            BTreeSet::from(["m1".to_owned(), "m2".to_owned()])
        );
    }
}
