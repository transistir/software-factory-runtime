//! Human decisions (part 11, "Core records"): a question put to a person, with its
//! answer, who gave it and when. A question that was already asked is reused, not
//! asked again.
//!
//! The spike writes one kind of question. When the ledger cannot settle an effect
//! intent from the destination, the owner is asked: that is an event, not a flag on
//! the intent.
//!
//! - `human_decision.requested` holds the question, the intent it is about
//!   (`effect_id`) and the operation (`operation_id`, `attempt`, `kind`).
//! - A question stays open until the intent moves on from the state it was asked
//!   about. While it is open the owner is not asked again, however many times
//!   recovery runs.
//! - An answer is recorded where it takes effect. An approval to resend is accepted
//!   only from the owner, recorded on `intent.authorized` (or `intent.reconciled`
//!   when the destination is unreadable and the approval is kept), and consumed on
//!   `intent.sent`. A decline is recorded on `intent.cancelled` (`Ledger::decline`).
//!
//! Not built: owner fresh-read requests, and the other questions the factory puts to
//! people (see `docs/m0-ledger-spike.md`).

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::LedgerError;
use crate::event::{self, Actor, AppendOutcome, Event};
use crate::intent::EffectIntent;
use crate::ledger::{EVENT_COLUMNS, Ledger, Tx};
use crate::redact::storable;

/// Why the owner is asked about an intent (part 11, "Retries of an effect").
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Because {
    /// The destination answered, and it does not have the operation.
    NotFound,
    /// The destination was read, but the read cannot tell whether it has the
    /// operation.
    Inconclusive(String),
    /// The destination could not be read.
    Unreadable(String),
    /// A fresh permit recheck failed for an approved resend, voiding the approval.
    RecheckFailed(String),
    /// A restart happened while a resend was authorized, voiding the approval.
    Restart,
}

impl Because {
    /// The name stored with the question.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Inconclusive(_) => "inconclusive",
            Self::Unreadable(_) => "unreadable",
            Self::RecheckFailed(_) => "recheck_failed",
            Self::Restart => "restart",
        }
    }

    /// What the owner is asked to do. A destination that was read but did not confirm
    /// the effect (or a resend whose approval was voided) leaves the decision to
    /// resend or decline; one that could not be read leaves the intent `unknown`, and
    /// there is nothing to approve until it can.
    fn asks(&self) -> &'static str {
        match self {
            Self::NotFound | Self::Inconclusive(_) | Self::RecheckFailed(_) | Self::Restart => {
                "resend"
            }
            Self::Unreadable(_) => "check",
        }
    }

    /// The destination's or rule's own words, when any were given, made storable.
    pub(crate) fn reason(&self) -> Option<String> {
        match self {
            Self::Inconclusive(reason) | Self::Unreadable(reason) | Self::RecheckFailed(reason) => {
                Some(storable(reason))
            }
            Self::NotFound | Self::Restart => None,
        }
    }
}

/// " for issue 42, task task-7": what the question names of the intent's scope.
fn scope(intent: &EffectIntent) -> String {
    let mut scope = String::new();
    if let Some(issue) = &intent.issue {
        scope.push_str(&format!(" for issue {issue}"));
    }
    if let Some(task) = &intent.task {
        scope.push_str(&format!(", task {task}"));
    }
    scope
}

/// The question in words: what a digest or a message to the owner shows.
fn question(intent: &EffectIntent, because: &Because) -> String {
    let kind = intent.kind.as_str();
    let operation = &intent.operation_id;
    let attempt = intent.attempt;
    let scope = scope(intent);
    match because {
        Because::NotFound => format!(
            "The destination does not have {kind} '{operation}' (attempt {attempt}){scope}: \
             it may never have arrived. Send it again?"
        ),
        Because::Inconclusive(_) => format!(
            "The destination cannot say whether it has {kind} '{operation}' \
             (attempt {attempt}){scope}. Send it again?"
        ),
        Because::Unreadable(_) => format!(
            "The destination could not be read, so the ledger cannot tell whether {kind} \
             '{operation}' (attempt {attempt}){scope} was applied. Check the destination."
        ),
        Because::RecheckFailed(_) => format!(
            "The permit recheck failed before resending {kind} '{operation}' \
             (attempt {attempt}){scope}, so the previous approval was voided. Send it again?"
        ),
        Because::Restart => format!(
            "A restart voided the pending resend approval for {kind} '{operation}' \
             (attempt {attempt}){scope}. Send it again?"
        ),
    }
}

fn payload(intent: &EffectIntent, because: &Because) -> Value {
    let mut payload = json!({
        "question": question(intent, because),
        "asks": because.asks(),
        "because": because.name(),
        "effect_id": intent.effect_id,
        "operation_id": intent.operation_id,
        "attempt": intent.attempt,
        "kind": intent.kind,
        "idempotency_key": intent.idempotency_key,
        "times_sent": intent.times_sent,
    });
    if let Some(reason) = because.reason() {
        payload["reason"] = json!(reason);
    }
    payload
}

/// Whether a question about `effect_id` is open: one was asked in the commit that
/// put the intent in its current state, or after it.
fn is_open(conn: &Connection, effect_id: Uuid, updated_seq: u64) -> Result<bool, LedgerError> {
    let asked: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM events
             WHERE kind = ?1 AND sequence >= ?2
               AND json_extract(payload, '$.effect_id') = ?3
             LIMIT 1",
            rusqlite::params![
                event::kind::HUMAN_DECISION_REQUESTED,
                updated_seq,
                effect_id.to_string()
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(asked.is_some())
}

/// Put the question to the owner, unless it is already open. Returns the event that
/// was stored, or `None` when an open question about the intent already stands.
pub(crate) fn ask(
    tx: &mut Tx<'_>,
    intent: &EffectIntent,
    because: Because,
) -> Result<Option<Event>, LedgerError> {
    if is_open(tx.conn(), intent.effect_id, intent.updated_seq)? {
        return Ok(None);
    }
    let asked = intent.event_about(
        event::kind::HUMAN_DECISION_REQUESTED,
        Actor::system("reconcile"),
        payload(intent, &because),
    );
    match tx.append(asked)? {
        AppendOutcome::Stored(event) => Ok(Some(event)),
        AppendOutcome::DuplicateIgnored => Err(LedgerError::Internal {
            detail: "a ledger-made event was ignored as a duplicate",
        }),
    }
}

impl Ledger {
    /// The questions put to the owner that are still open, oldest first: every
    /// `human_decision.requested` event whose intent has not moved on since it was
    /// asked. This is what a digest reads to know what is waiting for a person.
    pub fn open_owner_requests(&self) -> Result<Vec<Event>, LedgerError> {
        let columns: Vec<String> = EVENT_COLUMNS
            .split(',')
            .map(|column| format!("e.{}", column.trim()))
            .collect();
        let mut statement = self.conn.prepare(&format!(
            "SELECT {} FROM events AS e
             JOIN effect_intents AS i ON json_extract(e.payload, '$.effect_id') = i.effect_id
             WHERE e.kind = ?1 AND e.sequence >= i.updated_seq
             ORDER BY e.sequence, e.ordinal",
            columns.join(", ")
        ))?;
        let rows = statement.query_map([event::kind::HUMAN_DECISION_REQUESTED], Event::from_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::from)
    }
}
