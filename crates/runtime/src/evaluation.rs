//! Evaluation jobs (spec part 13), walking skeleton slice: the builder's smoke run and
//! the fixed evaluation allowance it reserves against (fixture MR30).
//!
//! Smoke, suites and shadow runs are jobs of the factory, not of an issue. Each one
//! reserves a run against the evaluation allowance before it starts, and never against
//! an issue's budget: the reservation carries no issue. Until live quota readings exist
//! (M2), the allowance is `policy.evaluation.runs_per_day` runs per UTC day; with none
//! left, the job waits for the next day.
//!
//! The walking skeleton's one builder works after a smoke run only (owner, 2026-12-16),
//! so the walk asks [`smoke_passed`] for the exact entry it is about to use. An entry is
//! the harness and its version, the route, the model, the build that model id points at
//! (where the provider says) and the role version: a change to any of them needs a new
//! smoke run.
//!
//! The count and the reservation are not one SQL statement; they are safe because the
//! ledger has one writer at a time (`ledger::writer_lock`).

use ledger::{Actor, Event, EventFilter, Ledger, LedgerError, NewEvent};
use policy::Policy;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

/// A run reserved against the evaluation allowance. Payload: `job`, `entry`, `day`,
/// `allowance`, `reservation`. Never has an issue.
pub const EVALUATION_RESERVED: &str = "evaluation.reserved";
/// A smoke run finished. Payload: `entry`, `passed`, `detail`, `reservation`.
pub const SMOKE_FINISHED: &str = "smoke.finished";

/// Who does the work: one registry entry, as the skeleton knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub harness: String,
    /// A hash of the harness binary, so a new version needs a new smoke run (MR7).
    pub harness_version: String,
    pub route: String,
    pub model: String,
    /// The role version the entry was smoked with.
    pub role_version: String,
    /// The build the model id points at, as the provider lists it, for a provider whose
    /// ids carry no version.
    pub canonical_model: Option<String>,
}

impl Entry {
    pub fn to_json(&self) -> Value {
        let mut entry = json!({
            "harness": self.harness,
            "harness_version": self.harness_version,
            "route": self.route,
            "model": self.model,
            "role_version": self.role_version,
        });
        // Left out when unknown, so entries smoked before this field existed still match.
        if let Some(canonical) = &self.canonical_model {
            entry["canonical_model"] = json!(canonical);
        }
        entry
    }
}

/// A reservation the job holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub id: Uuid,
    pub day: String,
    /// Runs reserved today, this one included.
    pub used: u32,
    pub allowance: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum EvaluationError {
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error(
        "the evaluation allowance for {day} is used up ({allowance} runs); the job waits for the next day"
    )]
    AllowanceUsed { day: String, allowance: u32 },
}

fn day_of(now: OffsetDateTime) -> String {
    let d = now.to_offset(time::UtcOffset::UTC).date();
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

/// Runs reserved against the allowance on `day`.
pub fn reserved_on(ledger: &Ledger, day: &str) -> Result<u32, LedgerError> {
    Ok(ledger
        .events(EventFilter::kind(EVALUATION_RESERVED))?
        .iter()
        .filter(|e| e.payload["day"] == json!(day))
        .count() as u32)
}

/// Reserves one run of `job` for `entry` against the evaluation allowance, or refuses
/// when the day's allowance is used up. No issue is charged.
pub fn reserve(
    ledger: &mut Ledger,
    policy: &Policy,
    job: &str,
    entry: &Entry,
    now: OffsetDateTime,
) -> Result<Reservation, EvaluationError> {
    let day = day_of(now);
    let allowance = policy.evaluation.runs_per_day;
    let used = reserved_on(ledger, &day)?;
    if used >= allowance {
        return Err(EvaluationError::AllowanceUsed { day, allowance });
    }
    let id = Uuid::new_v4();
    let mut event = NewEvent::new(
        EVALUATION_RESERVED,
        Actor::system("evaluation"),
        json!({
            "job": job, "entry": entry.to_json(), "day": day,
            "allowance": allowance, "reservation": id.to_string(),
        }),
    );
    event.policy_version = policy.version_label();
    ledger.append(vec![event])?;
    Ok(Reservation {
        id,
        day,
        used: used + 1,
        allowance,
    })
}

/// Records how a smoke run ended.
pub fn record_smoke(
    ledger: &mut Ledger,
    policy: &Policy,
    entry: &Entry,
    reservation: &Reservation,
    passed: bool,
    detail: &str,
) -> Result<(), LedgerError> {
    let mut event = NewEvent::new(
        SMOKE_FINISHED,
        Actor::system("evaluation"),
        json!({
            "entry": entry.to_json(), "passed": passed, "detail": detail,
            "reservation": reservation.id.to_string(),
        }),
    );
    event.policy_version = policy.version_label();
    ledger.append(vec![event])?;
    Ok(())
}

/// The newest smoke run of exactly this entry among `finished`, the ledger's
/// [`SMOKE_FINISHED`] events.
pub fn newest_smoke<'a>(finished: &'a [Event], entry: &Entry) -> Option<&'a Event> {
    let wanted = entry.to_json();
    finished.iter().rev().find(|e| e.payload["entry"] == wanted)
}

/// Whether the newest smoke run of exactly this entry passed.
pub fn smoke_passed(ledger: &Ledger, entry: &Entry) -> Result<bool, LedgerError> {
    let finished = ledger.events(EventFilter::kind(SMOKE_FINISHED))?;
    Ok(newest_smoke(&finished, entry).is_some_and(|e| e.payload["passed"] == json!(true)))
}
