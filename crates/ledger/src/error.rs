//! Errors with stable codes (part 11, "Diagnostics").
//!
//! Every variant has a stable `code()`, says whether it `is_retryable()`, and its
//! `Display` is a safe detail: it never echoes a value that was refused (for
//! example a token-like string).

use std::path::PathBuf;

use rusqlite::Error as SqliteError;
use uuid::Uuid;

use crate::intent::IntentState;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    /// The database schema is newer than this binary knows. Refused; nothing written.
    #[error("ledger schema {db} is newer than this binary's schema {binary}")]
    SchemaTooNew { db: u32, binary: u32 },

    /// The database schema is older than this binary's and this handle cannot
    /// migrate it (it is read-only). Retryable once a writer has migrated it.
    #[error(
        "ledger schema {db} is older than this binary's schema {binary}; \
         open it for writing once to migrate it"
    )]
    SchemaTooOld { db: u32, binary: u32 },

    /// An event carries a schema version this binary does not know.
    #[error("event schema version {found} is unknown; this binary writes version {known}")]
    EventSchemaUnknown { found: u32, known: u32 },

    /// A token-like string was found in a field that enters the ledger. The event is
    /// refused and nothing is stored; the value itself is never part of the error.
    #[error("token-like string ({shape}) in {field} of a '{kind}' event")]
    SecretDetected {
        kind: String,
        field: String,
        shape: &'static str,
    },

    /// A trigger refused a rewrite of an append-only table.
    #[error("{table} are append-only; the write was refused")]
    AppendOnlyViolation { table: String },

    /// A trigger refused a change to an intent's inputs (part 11: "Any change to an
    /// input or authorization invalidates the intent").
    #[error("intent inputs are immutable; a changed input needs a new intent")]
    IntentInputsImmutable,

    #[error("intent {effect_id}: {from} -> {to} is not an allowed transition")]
    InvalidTransition {
        effect_id: Uuid,
        from: IntentState,
        to: IntentState,
    },

    #[error("intent {effect_id} is {found}, not {expected}")]
    UnexpectedState {
        effect_id: Uuid,
        expected: IntentState,
        found: IntentState,
    },

    #[error("no intent {effect_id}")]
    IntentNotFound { effect_id: Uuid },

    #[error("no task fence for {task}")]
    FenceNotFound { task: String },

    #[error("stale fence for task {task}; the write was refused")]
    StaleFence { task: String },

    #[error("no snapshot {snapshot_hash}")]
    SnapshotNotFound { snapshot_hash: String },

    /// Stored snapshot inputs no longer hash to their recorded hash.
    #[error("snapshot {snapshot_hash} does not match its stored inputs")]
    SnapshotCorrupt { snapshot_hash: String },

    /// Another intent already is this attempt of the operation: `UNIQUE (operation_id,
    /// attempt)`, or the `UNIQUE (idempotency_key)` derived from it, was violated.
    /// `constraint` names the columns; SQLite's message carries no values.
    #[error(
        "another intent already is this attempt of the operation (unique constraint on {constraint})"
    )]
    IdempotencyConflict { constraint: &'static str },

    /// A new attempt was asked for while an earlier attempt of the same operation is
    /// not final or already `done`, or `retry_of` does not name the latest `failed`
    /// or `cancelled` attempt.
    #[error("new attempt for operation {operation_id} refused: attempt {blocked_by} is {state}")]
    RetryBlocked {
        operation_id: String,
        blocked_by: Uuid,
        state: IntentState,
    },

    #[error("intent {effect_id} needs an explicit owner approval before it is resent")]
    ApprovalRequired { effect_id: Uuid },

    /// An approval to resend came from somebody who is not the owner. Nothing was
    /// written. It is built by `approver_not_owner`, which leaves a token-like
    /// approver out of the message.
    #[error("intent {effect_id}: the approval did not come from the owner (approver: {approver})")]
    ApproverNotOwner { effect_id: Uuid, approver: String },

    /// Nobody may approve a resend until the ledger is opened with its owner
    /// (`Ledger::open_with_owner`).
    #[error(
        "no owner is configured for this ledger, so nobody's approval can resend \
         intent {effect_id}"
    )]
    OwnerNotConfigured { effect_id: Uuid },

    /// An intent changed state without pointing at the commit that holds the event
    /// saying so (the schema's trigger; raw SQL cannot change a state on its own).
    #[error("intent {effect_id} changed state without an event in the commit it points at")]
    UnrecordedStateChange { effect_id: Uuid },

    /// The operation already has an intent. Re-planning the same operation after a
    /// restart must not create a second one; look the existing intent up instead.
    #[error("operation {operation_id} is already planned as intent {effect_id} ({state})")]
    OperationAlreadyPlanned {
        operation_id: String,
        effect_id: Uuid,
        state: IntentState,
    },

    /// The destination's answer was lost. The intent is `unknown`: it is not failed,
    /// not done and not safe to retry until it is reconciled.
    #[error("outcome of intent {effect_id} is unknown: {reason}")]
    OutcomeUnknown { effect_id: Uuid, reason: String },

    /// Re-running the decision on the stored inputs gave another answer than the one
    /// recorded, or the inputs no longer hash to their recorded hash.
    #[error("decision {stored} was recorded for snapshot {snapshot_hash}, replay gives {replayed}")]
    ReplayMismatch {
        snapshot_hash: String,
        stored: String,
        replayed: String,
    },

    #[error("{what} must not be empty")]
    Empty { what: &'static str },

    /// The node cannot take the run now. Nothing was reserved.
    #[error("no room on {node}: {needed} {what} needed, {free} free")]
    NoRoom {
        node: String,
        what: &'static str,
        needed: u64,
        free: u64,
    },

    #[error("run {run} already holds a reservation")]
    RunAlreadyReserved { run: String },

    #[error("no open reservation {id}")]
    ReservationNotFound { id: Uuid },

    #[error("{what} must be more than zero and fit the ledger")]
    InvalidAmount { what: &'static str },

    /// An invariant the ledger relies on did not hold. The transaction is not committed.
    #[error("internal ledger error: {detail}")]
    Internal { detail: &'static str },

    #[error("ledger {path} is already held by another writer")]
    WriterLocked { path: PathBuf },

    #[error(transparent)]
    Sqlite(SqliteError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<SqliteError> for LedgerError {
    /// Trigger refusals become typed errors with stable codes instead of raw SQLite
    /// failures; everything else is passed through.
    fn from(error: SqliteError) -> Self {
        if let SqliteError::SqliteFailure(_, Some(message)) = &error {
            const APPEND_ONLY: &str = " are append-only";
            const IMMUTABLE: &str = "intent inputs are immutable";
            // "intent transition <effect id> <from> -> <to> refused"
            const TRANSITION: &str = "intent transition ";
            // "intent state change <effect id> without an event"
            const UNRECORDED: &str = "intent state change ";
            const UNIQUE: &str = "UNIQUE constraint failed: ";
            // The two constraints that make one attempt of one operation one intent.
            const OPERATION_ATTEMPT: &str = "effect_intents.operation_id, effect_intents.attempt";
            const IDEMPOTENCY_KEY: &str = "effect_intents.idempotency_key";
            if let Some(table) = message.strip_suffix(APPEND_ONLY) {
                return Self::AppendOnlyViolation {
                    table: table.to_owned(),
                };
            }
            if message.contains(IMMUTABLE) {
                return Self::IntentInputsImmutable;
            }
            if let Some(columns) = message.strip_prefix(UNIQUE) {
                let constraint = match columns {
                    OPERATION_ATTEMPT => "operation_id, attempt",
                    IDEMPOTENCY_KEY => "idempotency_key",
                    _ => "",
                };
                if !constraint.is_empty() {
                    return Self::IdempotencyConflict { constraint };
                }
            }
            if let Some(id) = message
                .strip_prefix(UNRECORDED)
                .and_then(|rest| rest.strip_suffix(" without an event"))
                && let Ok(effect_id) = Uuid::parse_str(id)
            {
                return Self::UnrecordedStateChange { effect_id };
            }
            if let Some(rest) = message.strip_prefix(TRANSITION) {
                let mut words = rest.split(' ');
                if let (Some(id), Some(from), Some("->"), Some(to), Some("refused"), None) = (
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                ) && let (Ok(effect_id), Some(from), Some(to)) = (
                    Uuid::parse_str(id),
                    IntentState::parse(from),
                    IntentState::parse(to),
                ) {
                    return Self::InvalidTransition {
                        effect_id,
                        from,
                        to,
                    };
                }
            }
        }
        Self::Sqlite(error)
    }
}

impl LedgerError {
    /// `APPROVER_NOT_OWNER`: `approver` is the id the approval named. The error is a
    /// safe detail, so a token-like approver is left out of it.
    pub(crate) fn approver_not_owner(effect_id: Uuid, approver: &str) -> Self {
        Self::ApproverNotOwner {
            effect_id,
            approver: crate::redact::storable(approver),
        }
    }

    /// Stable diagnostic code (SCREAMING_SNAKE_CASE).
    pub fn code(&self) -> &'static str {
        match self {
            Self::SchemaTooNew { .. } => "SCHEMA_TOO_NEW",
            Self::SchemaTooOld { .. } => "SCHEMA_TOO_OLD",
            Self::EventSchemaUnknown { .. } => "EVENT_SCHEMA_UNKNOWN",
            Self::SecretDetected { .. } => "SECRET_DETECTED",
            Self::AppendOnlyViolation { .. } => "APPEND_ONLY_VIOLATION",
            Self::IntentInputsImmutable { .. } => "INTENT_INPUTS_IMMUTABLE",
            Self::InvalidTransition { .. } => "INVALID_TRANSITION",
            Self::UnexpectedState { .. } => "UNEXPECTED_STATE",
            Self::IntentNotFound { .. } => "INTENT_NOT_FOUND",
            Self::FenceNotFound { .. } => "FENCE_NOT_FOUND",
            Self::StaleFence { .. } => "STALE_FENCE",
            Self::SnapshotNotFound { .. } => "SNAPSHOT_NOT_FOUND",
            Self::SnapshotCorrupt { .. } => "SNAPSHOT_CORRUPT",
            Self::IdempotencyConflict { .. } => "IDEMPOTENCY_CONFLICT",
            Self::RetryBlocked { .. } => "RETRY_BLOCKED",
            Self::ReplayMismatch { .. } => "REPLAY_MISMATCH",
            Self::Empty { .. } | Self::InvalidAmount { .. } => "INVALID_INPUT",
            Self::NoRoom { .. } => "NO_ROOM",
            Self::RunAlreadyReserved { .. } => "RUN_ALREADY_RESERVED",
            Self::ReservationNotFound { .. } => "RESERVATION_NOT_FOUND",
            Self::Internal { .. } => "INTERNAL",
            Self::OperationAlreadyPlanned { .. } => "OPERATION_EXISTS",
            Self::ApprovalRequired { .. } => "APPROVAL_REQUIRED",
            Self::ApproverNotOwner { .. } => "APPROVER_NOT_OWNER",
            Self::OwnerNotConfigured { .. } => "OWNER_NOT_CONFIGURED",
            Self::UnrecordedStateChange { .. } => "UNRECORDED_STATE_CHANGE",
            // The one code part 11 names for the effect log.
            Self::OutcomeUnknown { .. } => "EFFECT_OUTCOME_UNKNOWN",
            Self::WriterLocked { .. } => "WRITER_LOCKED",
            Self::Sqlite(_) => "SQLITE_ERROR",
            Self::Json(_) => "JSON_ERROR",
            Self::Io(_) => "IO_ERROR",
        }
    }

    /// Whether the same call may simply be tried again.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::WriterLocked { .. } | Self::SchemaTooOld { .. } | Self::NoRoom { .. } => true,
            Self::Sqlite(e) => matches!(
                e,
                SqliteError::SqliteFailure(code, _)
                    if code.code == rusqlite::ffi::ErrorCode::DatabaseBusy
                        || code.code == rusqlite::ffi::ErrorCode::DatabaseLocked
            ),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{IntentState, LedgerError, SqliteError};
    use uuid::Uuid;

    fn sqlite(code: i32, message: &str) -> LedgerError {
        LedgerError::from(SqliteError::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            Some(message.to_owned()),
        ))
    }

    #[test]
    fn trigger_refusals_become_typed_errors_with_stable_codes() {
        let trigger = rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER;
        let error = sqlite(trigger, "events are append-only");
        assert_eq!(error.code(), "APPEND_ONLY_VIOLATION");
        assert!(matches!(
            sqlite(trigger, "snapshots are append-only"),
            LedgerError::AppendOnlyViolation { table } if table == "snapshots"
        ));
        assert_eq!(
            sqlite(trigger, "intent inputs are immutable").code(),
            "INTENT_INPUTS_IMMUTABLE"
        );
        // A state change with no event behind it.
        let id = Uuid::nil();
        assert!(matches!(
            sqlite(
                trigger,
                "intent state change 00000000-0000-0000-0000-000000000000 without an event"
            ),
            LedgerError::UnrecordedStateChange { effect_id } if effect_id == id
        ));
        assert_eq!(
            sqlite(trigger, "intent state change not-an-id without an event").code(),
            "SQLITE_ERROR"
        );

        // Two intents claiming one attempt of one operation is an idempotency
        // conflict, whichever of the two unique constraints caught it. These are the
        // messages SQLite gives, table name and all ...
        for (message, constraint) in [
            (
                "UNIQUE constraint failed: effect_intents.operation_id, effect_intents.attempt",
                "operation_id, attempt",
            ),
            (
                "UNIQUE constraint failed: effect_intents.idempotency_key",
                "idempotency_key",
            ),
        ] {
            let error = sqlite(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE, message);
            assert!(
                matches!(
                    &error,
                    LedgerError::IdempotencyConflict { constraint: found } if *found == constraint
                ),
                "{error}"
            );
            assert_eq!(error.code(), "IDEMPOTENCY_CONFLICT");
        }
        // ... and any other unique constraint stays a raw SQLite error.
        assert_eq!(
            sqlite(
                rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE,
                "UNIQUE constraint failed: events.event_id"
            )
            .code(),
            "SQLITE_ERROR"
        );
        assert_eq!(
            sqlite(
                rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE,
                "UNIQUE constraint failed: effect_intents.effect_id"
            )
            .code(),
            "SQLITE_ERROR"
        );
    }

    #[test]
    fn a_busy_database_is_retryable_and_no_refusal_is() {
        assert!(sqlite(rusqlite::ffi::SQLITE_BUSY, "database is locked").is_retryable());
        let id = Uuid::nil();
        for error in [
            LedgerError::SchemaTooNew { db: 2, binary: 1 },
            LedgerError::SecretDetected {
                kind: "model.output".to_owned(),
                field: "payload.output".to_owned(),
                shape: "github-token",
            },
            LedgerError::StaleFence {
                task: "task-7".to_owned(),
            },
            LedgerError::InvalidTransition {
                effect_id: id,
                from: IntentState::Unknown,
                to: IntentState::Failed,
            },
            LedgerError::RetryBlocked {
                operation_id: "op".to_owned(),
                blocked_by: id,
                state: IntentState::Unknown,
            },
            LedgerError::OutcomeUnknown {
                effect_id: id,
                reason: "connection reset".to_owned(),
            },
            LedgerError::ApproverNotOwner {
                effect_id: id,
                approver: "somebody-else".to_owned(),
            },
            LedgerError::OwnerNotConfigured { effect_id: id },
            LedgerError::UnrecordedStateChange { effect_id: id },
            LedgerError::IdempotencyConflict {
                constraint: "idempotency_key",
            },
        ] {
            assert!(!error.is_retryable(), "{error}");
        }
    }

    #[test]
    fn a_refused_approver_is_named_unless_it_is_token_like() {
        let id = Uuid::nil();
        let named = LedgerError::approver_not_owner(id, "somebody-else");
        assert!(named.to_string().contains("somebody-else"), "{named}");
        assert_eq!(named.code(), "APPROVER_NOT_OWNER");

        let token = "ghp_16C7e42F292c6912E7710c838347Ae178B4aXk9T";
        let error = LedgerError::approver_not_owner(id, token);
        assert!(!error.to_string().contains(token), "{error}");
        assert!(!format!("{error:?}").contains(token), "{error:?}");
        assert!(error.to_string().contains("omitted"), "{error}");
    }

    #[test]
    fn codes_are_stable_and_screaming_snake_case() {
        let id = Uuid::nil();
        let errors = [
            LedgerError::SchemaTooNew { db: 2, binary: 1 },
            LedgerError::EventSchemaUnknown { found: 2, known: 1 },
            LedgerError::StaleFence {
                task: String::new(),
            },
            LedgerError::FenceNotFound {
                task: String::new(),
            },
            LedgerError::IntentNotFound { effect_id: id },
            LedgerError::ApprovalRequired { effect_id: id },
            LedgerError::WriterLocked {
                path: std::path::PathBuf::new(),
            },
            LedgerError::OutcomeUnknown {
                effect_id: id,
                reason: String::new(),
            },
            LedgerError::ApproverNotOwner {
                effect_id: id,
                approver: String::new(),
            },
            LedgerError::OwnerNotConfigured { effect_id: id },
            LedgerError::UnrecordedStateChange { effect_id: id },
            LedgerError::IdempotencyConflict {
                constraint: "operation_id, attempt",
            },
        ];
        for error in &errors {
            let code = error.code();
            assert_eq!(
                code,
                code.to_uppercase(),
                "{code} is not stable across processes"
            );
            assert!(!code.contains(' '), "{code}");
        }
        assert_eq!(errors[7].code(), "EFFECT_OUTCOME_UNKNOWN");
        let codes: Vec<&str> = errors.iter().map(LedgerError::code).collect();
        assert_eq!(
            &codes[8..],
            [
                "APPROVER_NOT_OWNER",
                "OWNER_NOT_CONFIGURED",
                "UNRECORDED_STATE_CHANGE",
                "IDEMPOTENCY_CONFLICT",
            ]
        );
    }
}
