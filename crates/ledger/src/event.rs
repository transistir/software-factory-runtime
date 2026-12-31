//! The event envelope (part 11, "Event envelope").
//!
//! Every event carries `schema_version`, `sequence` (the committed transaction),
//! `ordinal` (its place inside the transaction), `event_id`, `kind`, `occurred_at`, the
//! issue and task it concerns, the actor, the policy version and the payload.
//! Duplicate event ids are ignored; an event with an unknown schema version is refused.

use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::error::LedgerError;
use crate::redact;
use crate::schema::EVENT_SCHEMA_VERSION;

/// Event kinds this crate writes. Other kinds are free-form strings.
pub mod kind {
    pub const LEDGER_MIGRATED: &str = "ledger.migrated";
    pub const TASK_FENCE_CHANGED: &str = "task.fence_changed";
    pub const SNAPSHOT_RECORDED: &str = "snapshot.recorded";
    pub const DECISION_RECORDED: &str = "decision.recorded";
    pub const INTENT_CREATED: &str = "intent.created";
    pub const INTENT_HELD: &str = "intent.held";
    pub const INTENT_AUTHORIZED: &str = "intent.authorized";
    pub const INTENT_SENT: &str = "intent.sent";
    pub const INTENT_DONE: &str = "intent.done";
    pub const INTENT_FAILED: &str = "intent.failed";
    pub const INTENT_UNKNOWN: &str = "intent.unknown";
    pub const INTENT_RECONCILED: &str = "intent.reconciled";
    pub const INTENT_CANCELLED: &str = "intent.cancelled";
    /// A question put to the owner, waiting for an answer (see `human_decision`).
    pub const HUMAN_DECISION_REQUESTED: &str = "human_decision.requested";
    pub const SLOT_RESERVED: &str = "slot.reserved";
    pub const SLOT_RELEASED: &str = "slot.released";
}

/// Who or what caused an event. Part 11 names rule, model and person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Rule,
    Model,
    Person,
    /// The control plane itself, when no rule or person decided: sending an effect,
    /// recording the destination's answer, reconciling after a crash.
    System,
}

impl ActorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Model => "model",
            Self::Person => "person",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub kind: ActorKind,
    pub id: String,
}

impl Actor {
    pub fn rule(id: impl Into<String>) -> Self {
        Self {
            kind: ActorKind::Rule,
            id: id.into(),
        }
    }

    pub fn model(id: impl Into<String>) -> Self {
        Self {
            kind: ActorKind::Model,
            id: id.into(),
        }
    }

    pub fn person(id: impl Into<String>) -> Self {
        Self {
            kind: ActorKind::Person,
            id: id.into(),
        }
    }

    pub fn system(id: impl Into<String>) -> Self {
        Self {
            kind: ActorKind::System,
            id: id.into(),
        }
    }
}

/// An event as it is submitted. The ledger assigns the sequence, the ordinal and the
/// time; it assigns the `event_id` unless the caller already has one.
#[derive(Debug, Clone, PartialEq)]
pub struct NewEvent {
    pub schema_version: u32,
    pub event_id: Option<Uuid>,
    pub kind: String,
    pub issue: Option<String>,
    pub task: Option<String>,
    pub actor: Actor,
    pub policy_version: String,
    pub payload: serde_json::Value,
}

impl NewEvent {
    /// A new event in the current envelope schema, with a ledger-assigned id.
    pub fn new(kind: impl Into<String>, actor: Actor, payload: serde_json::Value) -> Self {
        Self {
            schema_version: EVENT_SCHEMA_VERSION,
            event_id: None,
            kind: kind.into(),
            issue: None,
            task: None,
            actor,
            policy_version: String::new(),
            payload,
        }
    }
}

/// The envelope as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u32,
    pub sequence: u64,
    pub ordinal: u32,
    pub event_id: Uuid,
    pub kind: String,
    pub occurred_at: String,
    pub issue: Option<String>,
    pub task: Option<String>,
    pub actor: Actor,
    pub policy_version: String,
    pub payload: serde_json::Value,
}

impl Event {
    pub(crate) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let actor_kind: String = row.get("actor_kind")?;
        let kind = match actor_kind.as_str() {
            "rule" => ActorKind::Rule,
            "model" => ActorKind::Model,
            "person" => ActorKind::Person,
            "system" => ActorKind::System,
            other => {
                return Err(rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    format!("unknown actor kind {other}").into(),
                ));
            }
        };
        Ok(Self {
            schema_version: row.get("schema_version")?,
            sequence: row.get("sequence")?,
            ordinal: row.get("ordinal")?,
            event_id: uuid_from_sql(row.get("event_id")?)?,
            kind: row.get("kind")?,
            occurred_at: row.get("occurred_at")?,
            issue: row.get("issue")?,
            task: row.get("task")?,
            actor: Actor {
                kind,
                id: row.get("actor_id")?,
            },
            policy_version: row.get("policy_version")?,
            payload: serde_json::from_str(&row.get::<_, String>("payload")?).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Text,
                    error.into(),
                )
            })?,
        })
    }
}

/// What one append did.
// Returned by value once per append. Boxing the event would add an allocation to
// every event the ledger stores, for a type that is moved and dropped right away.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AppendOutcome {
    Stored(Event),
    /// An event with the same id is already stored; nothing was written.
    DuplicateIgnored,
}

/// Ids are stored as text (the hyphenated form), so a query with `sqlite3` reads them.
pub(crate) fn uuid_from_sql(text: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Text, error.into())
    })
}

/// The current time, in the one format the ledger stores.
pub fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("Rfc3339 formats every representable UTC date")
}

/// Places the events of one transaction: the sequence is allocated at the first event
/// that is actually stored, so a transaction that stores nothing consumes no sequence.
#[derive(Default)]
pub(crate) struct Slots {
    sequence: Option<u64>,
    next_ordinal: u32,
}

impl Slots {
    /// Store one event. Refuses an unknown schema version and a token-like string
    /// before touching the database; ignores a duplicate event id.
    pub(crate) fn append(
        &mut self,
        conn: &Connection,
        event: NewEvent,
    ) -> Result<AppendOutcome, LedgerError> {
        if event.schema_version != EVENT_SCHEMA_VERSION {
            return Err(LedgerError::EventSchemaUnknown {
                found: event.schema_version,
                known: EVENT_SCHEMA_VERSION,
            });
        }
        redact::check(&event)?;
        let event_id = event.event_id.unwrap_or_else(Uuid::new_v4);
        let known: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM events WHERE event_id = ?1",
                [event_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if known.is_some() {
            return Ok(AppendOutcome::DuplicateIgnored);
        }

        let occurred_at = now();
        let (sequence, ordinal) = match self.sequence {
            Some(sequence) => (sequence, self.next_ordinal),
            None => {
                conn.execute(
                    "INSERT INTO commits (sequence, committed_at)
                     VALUES ((SELECT COALESCE(MAX(sequence), 0) + 1 FROM commits), ?1)",
                    [&occurred_at],
                )?;
                let sequence = u64::try_from(conn.last_insert_rowid()).map_err(|_| {
                    LedgerError::AppendOnlyViolation {
                        table: "commits".into(),
                    }
                })?;
                self.sequence = Some(sequence);
                (sequence, 0)
            }
        };
        self.next_ordinal = ordinal + 1;

        conn.execute(
            "INSERT INTO events (sequence, ordinal, event_id, schema_version, kind, occurred_at,
                                  issue, task, actor_kind, actor_id, policy_version, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                sequence,
                ordinal,
                event_id.to_string(),
                event.schema_version,
                event.kind,
                occurred_at,
                event.issue,
                event.task,
                event.actor.kind.as_str(),
                event.actor.id,
                event.policy_version,
                serde_json::to_string(&event.payload)?,
            ],
        )?;
        Ok(AppendOutcome::Stored(Event {
            schema_version: event.schema_version,
            sequence,
            ordinal,
            event_id,
            kind: event.kind,
            occurred_at,
            issue: event.issue,
            task: event.task,
            actor: event.actor,
            policy_version: event.policy_version,
            payload: event.payload,
        }))
    }
}

/// Record `ledger.migrated` inside the migration's own transaction.
pub(crate) fn record_migration(conn: &Connection, version: u32) -> Result<(), LedgerError> {
    let mut slots = Slots::default();
    slots.append(
        conn,
        NewEvent::new(
            kind::LEDGER_MIGRATED,
            Actor::system("ledger"),
            serde_json::json!({ "schema_version": version }),
        ),
    )?;
    Ok(())
}
