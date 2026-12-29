//! Versioned SQL migrations, embedded in the binary (part 11, "Storage details").
//!
//! - The database's schema version lives in `PRAGMA user_version`.
//! - A database with a newer schema than this binary is refused before anything is
//!   written; an older one is migrated.
//! - Each migration runs in one transaction, so a failed migration leaves the database
//!   unchanged. A migration is recorded as a `ledger.migrated` event.

use rusqlite::{Connection, TransactionBehavior};

use crate::error::LedgerError;
use crate::event;

/// Newest schema version this binary knows.
pub const SCHEMA_VERSION: u32 = 1;

/// Schema version of the event envelope itself: the `schema_version` every event
/// carries. An event with any other version is refused.
pub const EVENT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone)]
pub struct Migration {
    pub version: u32,
    pub sql: &'static str,
}

/// Append-only guards for one table, as triggers.
///
/// - UPDATE and DELETE are refused.
/// - An insert whose `$occupied` condition says its slot is taken is refused before
///   SQLite's conflict resolution runs, so `INSERT OR REPLACE` cannot rewrite a row.
/// - An insert that matches `$duplicate` is ignored (part 11: duplicate event ids are
///   ignored). Pass `"0"` for a table that has no such case.
///
/// The two insert cases live in one trigger, so which one wins does not depend on
/// the order SQLite fires same-time triggers in (the last created fires first, in
/// practice): an occupied slot is always refused, a duplicate always ignored.
macro_rules! append_only {
    ($table:ident, $occupied:expr, $duplicate:expr) => {
        concat!(
            "CREATE TRIGGER ",
            stringify!($table),
            "_no_update BEFORE UPDATE ON ",
            stringify!($table),
            " BEGIN SELECT RAISE(ABORT, '",
            stringify!($table),
            " are append-only'); END;\n",
            "CREATE TRIGGER ",
            stringify!($table),
            "_no_delete BEFORE DELETE ON ",
            stringify!($table),
            " BEGIN SELECT RAISE(ABORT, '",
            stringify!($table),
            " are append-only'); END;\n",
            "CREATE TRIGGER ",
            stringify!($table),
            "_before_insert BEFORE INSERT ON ",
            stringify!($table),
            "\n    WHEN EXISTS (SELECT 1 FROM ",
            stringify!($table),
            " WHERE ",
            $occupied,
            ")\n      OR EXISTS (SELECT 1 FROM ",
            stringify!($table),
            " WHERE ",
            $duplicate,
            ")\n    BEGIN SELECT CASE\n",
            "        WHEN EXISTS (SELECT 1 FROM ",
            stringify!($table),
            " WHERE ",
            $occupied,
            ") THEN RAISE(ABORT, '",
            stringify!($table),
            " are append-only')\n",
            "        ELSE RAISE(IGNORE)\n    END; END;\n"
        )
    };
    ($table:ident, $occupied:expr) => {
        append_only!($table, $occupied, "0")
    };
}

const MIGRATION_001: &str = concat!(
    "-- One row per committed transaction: `sequence` is the committed transaction.\n",
    "CREATE TABLE commits (\n",
    "    sequence     INTEGER PRIMARY KEY,\n",
    "    committed_at TEXT NOT NULL\n",
    ");\n",
    append_only!(commits, "sequence = NEW.sequence"),
    "\n",
    "-- The event envelope: exactly the fields part 11 lists.\n",
    "CREATE TABLE events (\n",
    "    sequence       INTEGER NOT NULL REFERENCES commits(sequence),\n",
    "    ordinal        INTEGER NOT NULL CHECK (ordinal >= 0),\n",
    "    event_id       TEXT NOT NULL,\n",
    "    schema_version INTEGER NOT NULL,\n",
    "    kind           TEXT NOT NULL,\n",
    "    occurred_at    TEXT NOT NULL,\n",
    "    issue          TEXT,\n",
    "    task           TEXT,\n",
    "    actor_kind     TEXT NOT NULL CHECK (actor_kind IN ('rule','model','person','system')),\n",
    "    actor_id       TEXT NOT NULL,\n",
    "    policy_version TEXT NOT NULL,\n",
    "    payload        TEXT NOT NULL CHECK (json_valid(payload)),\n",
    "    PRIMARY KEY (sequence, ordinal),\n",
    "    UNIQUE (event_id)\n",
    ") WITHOUT ROWID;\n",
    append_only!(
        events,
        "sequence = NEW.sequence AND ordinal = NEW.ordinal",
        "event_id = NEW.event_id"
    ),
    "CREATE INDEX events_by_kind ON events(kind, sequence, ordinal);\n",
    "CREATE INDEX events_by_issue ON events(issue, sequence, ordinal);\n",
    "\n",
    "-- Owner fence per task: a stale owner's writes are refused.\n",
    "CREATE TABLE task_fences (\n",
    "    task        TEXT PRIMARY KEY,\n",
    "    fence       TEXT NOT NULL,\n",
    "    changed_seq INTEGER NOT NULL REFERENCES commits(sequence)\n",
    ");\n",
    "\n",
    "-- A decision records the hash of its inputs so it can be replayed.\n",
    "CREATE TABLE snapshots (\n",
    "    snapshot_hash TEXT PRIMARY KEY,\n",
    "    inputs        TEXT NOT NULL CHECK (json_valid(inputs)),\n",
    "    sequence      INTEGER NOT NULL REFERENCES commits(sequence)\n",
    ");\n",
    append_only!(
        snapshots,
        "snapshot_hash = NEW.snapshot_hash AND inputs <> NEW.inputs",
        "snapshot_hash = NEW.snapshot_hash"
    ),
    "CREATE TABLE decisions (\n",
    "    event_id      TEXT PRIMARY KEY REFERENCES events(event_id),\n",
    "    snapshot_hash TEXT NOT NULL REFERENCES snapshots(snapshot_hash),\n",
    "    rule_id       TEXT NOT NULL,\n",
    "    action        TEXT NOT NULL,\n",
    "    reason        TEXT NOT NULL\n",
    ");\n",
    append_only!(decisions, "event_id = NEW.event_id"),
    "\n",
    "-- An external action persisted before it runs (part 11, 'Effect intent').\n",
    "CREATE TABLE effect_intents (\n",
    "    effect_id       TEXT PRIMARY KEY,\n",
    "    operation_id    TEXT NOT NULL,\n",
    "    attempt         INTEGER NOT NULL CHECK (attempt >= 1),\n",
    "    retry_of        TEXT REFERENCES effect_intents(effect_id),\n",
    "    issue           TEXT,\n",
    "    task            TEXT,\n",
    "    actor_kind      TEXT NOT NULL CHECK (actor_kind IN ('rule','model','person','system')),\n",
    "    actor_id        TEXT NOT NULL,\n",
    "    kind            TEXT NOT NULL CHECK (kind IN\n",
    "        ('candidate_push','pr_create','pr_update','comment','label','merge','revert')),\n",
    "    idempotency_key TEXT NOT NULL UNIQUE,\n",
    "    bindings        TEXT NOT NULL CHECK (json_valid(bindings)),\n",
    "    preconditions   TEXT NOT NULL CHECK (json_valid(preconditions)),\n",
    "    state           TEXT NOT NULL CHECK (state IN\n",
    "        ('held','authorized','sent','done','failed','unknown','reconciled','cancelled')),\n",
    "    destination_ref TEXT,\n",
    "    times_sent      INTEGER NOT NULL DEFAULT 0 CHECK (times_sent >= 0),\n",
    "    resend_approval TEXT CHECK (resend_approval IS NULL OR json_valid(resend_approval)),\n",
    "    created_seq     INTEGER NOT NULL REFERENCES commits(sequence),\n",
    "    updated_seq     INTEGER NOT NULL REFERENCES commits(sequence),\n",
    "    UNIQUE (operation_id, attempt)\n",
    ");\n",
    "-- A changed input needs a new intent; an intent is never deleted.\n",
    "CREATE TRIGGER effect_intents_inputs_immutable BEFORE UPDATE OF\n",
    "    effect_id, operation_id, attempt, retry_of, issue, task, actor_kind, actor_id,\n",
    "    kind, idempotency_key, bindings, preconditions, created_seq\n",
    "ON effect_intents\n",
    "    BEGIN SELECT RAISE(ABORT, 'intent inputs are immutable'); END;\n",
    "CREATE TRIGGER effect_intents_no_delete BEFORE DELETE ON effect_intents\n",
    "    BEGIN SELECT RAISE(ABORT, 'effect_intents are append-only'); END;\n",
    "-- Only the transitions part 11 allows, in the database itself and not only in the\n",
    "-- library (`IntentState::can_go`). A test keeps the two in step.\n",
    "CREATE TRIGGER effect_intents_legal_transition BEFORE UPDATE OF state ON effect_intents\n",
    "    WHEN NEW.state <> OLD.state AND NOT (\n",
    "           (OLD.state = 'held'       AND NEW.state IN ('authorized', 'cancelled'))\n",
    "        OR (OLD.state = 'authorized'\n",
    "            AND NEW.state IN ('sent', 'held', 'reconciled', 'cancelled'))\n",
    "        OR (OLD.state = 'sent'       AND NEW.state IN ('done', 'failed', 'unknown'))\n",
    "        OR (OLD.state = 'unknown'    AND NEW.state IN ('done', 'reconciled', 'cancelled'))\n",
    "        OR (OLD.state = 'reconciled' AND NEW.state IN ('done', 'authorized', 'cancelled')))\n",
    "    BEGIN\n",
    "        SELECT RAISE(ABORT, 'intent transition ' || NEW.effect_id || ' ' ||\n",
    "                               OLD.state || ' -> ' || NEW.state || ' refused');\n",
    "    END;\n",
    "-- A state change points at the commit that records it: `updated_seq` must advance\n",
    "-- to a committed sequence, and that commit must hold an event. So raw SQL cannot\n",
    "-- move an intent to another state on its own, and the intents table can always be\n",
    "-- rebuilt from the event log.\n",
    "CREATE TRIGGER effect_intents_state_needs_event\n",
    "    BEFORE UPDATE OF state, updated_seq ON effect_intents\n",
    "    WHEN NEW.state <> OLD.state AND NOT (\n",
    "            NEW.updated_seq > OLD.updated_seq\n",
    "        AND EXISTS (SELECT 1 FROM commits WHERE sequence = NEW.updated_seq)\n",
    "        AND EXISTS (SELECT 1 FROM events WHERE sequence = NEW.updated_seq))\n",
    "    BEGIN\n",
    "        SELECT RAISE(ABORT, 'intent state change ' || NEW.effect_id || ' without an event');\n",
    "    END;\n",
    "CREATE INDEX effect_intents_by_state ON effect_intents(state);\n",
);

/// Every migration this binary can apply, in order.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    sql: MIGRATION_001,
}];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateOutcome {
    UpToDate,
    Migrated { from: u32, to: u32 },
}

/// The database's schema version (`PRAGMA user_version`).
pub fn schema_version(conn: &Connection) -> Result<u32, LedgerError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(u32::try_from(version).unwrap_or(u32::MAX))
}

/// Dry run: the versions `migrate` would apply, or an error if the database is newer
/// than `migrations` knows.
pub fn pending(current: u32, migrations: &[Migration]) -> Result<Vec<u32>, LedgerError> {
    let newest = newest(migrations);
    if current > newest {
        return Err(LedgerError::SchemaTooNew {
            db: current,
            binary: newest,
        });
    }
    Ok(migrations
        .iter()
        .filter(|m| m.version > current)
        .map(|m| m.version)
        .collect())
}

/// Bring the database up to the newest version in `migrations`.
pub fn migrate(
    conn: &mut Connection,
    migrations: &[Migration],
) -> Result<MigrateOutcome, LedgerError> {
    let from = schema_version(conn)?;
    if pending(from, migrations)?.is_empty() {
        return Ok(MigrateOutcome::UpToDate);
    }
    for step in migrations.iter().filter(|m| m.version > from) {
        // One transaction per migration: DDL in SQLite is transactional, so a failure
        // leaves the database exactly as it was.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(step.sql)?;
        event::record_migration(&tx, step.version)?;
        tx.pragma_update(None, "user_version", step.version)?;
        tx.commit()?;
    }
    Ok(MigrateOutcome::Migrated {
        from,
        to: newest(migrations),
    })
}

fn newest(migrations: &[Migration]) -> u32 {
    migrations.iter().map(|m| m.version).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{LedgerError, MIGRATIONS, MigrateOutcome, migrate, pending, schema_version};
    use rusqlite::Connection;

    fn tables(conn: &Connection) -> Vec<String> {
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn migrated_versions(conn: &Connection) -> Vec<u32> {
        conn.prepare("SELECT payload FROM events WHERE kind = 'ledger.migrated' ORDER BY sequence")
            .unwrap()
            .query_map([], |row| {
                let payload: String = row.get(0)?;
                Ok(
                    serde_json::from_str::<serde_json::Value>(&payload).unwrap()["schema_version"]
                        .as_u64()
                        .unwrap() as u32,
                )
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn dry_run_says_what_would_be_applied() {
        assert_eq!(pending(0, MIGRATIONS).unwrap(), [1]);
        assert_eq!(pending(1, MIGRATIONS).unwrap(), Vec::<u32>::new());
        assert_eq!(MIGRATIONS.last().unwrap().version, super::SCHEMA_VERSION);
        assert!(matches!(
            pending(super::SCHEMA_VERSION + 1, MIGRATIONS),
            Err(LedgerError::SchemaTooNew { db, binary })
                if db == super::SCHEMA_VERSION + 1 && binary == super::SCHEMA_VERSION
        ));
    }

    #[test]
    fn a_failed_migration_leaves_the_database_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(dir.path().join("ledger.db")).unwrap();
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push(super::Migration {
            version: 2,
            sql: "CREATE TABLE half (y);\nTHIS IS NOT SQL;",
        });

        assert!(migrate(&mut conn, &migrations).is_err());
        // Still version 1, with nothing of the failed step.
        assert_eq!(schema_version(&conn).unwrap(), 1);
        assert!(!tables(&conn).contains(&"half".to_owned()));
        assert_eq!(migrated_versions(&conn), [1]);

        // The same database migrates once the step is fixed.
        migrations.pop();
        migrations.push(super::Migration {
            version: 2,
            sql: "CREATE TABLE half (y);",
        });
        assert_eq!(
            migrate(&mut conn, &migrations).unwrap(),
            MigrateOutcome::Migrated { from: 1, to: 2 }
        );
        assert_eq!(schema_version(&conn).unwrap(), 2);
        assert!(tables(&conn).contains(&"half".to_owned()));
        assert_eq!(migrated_versions(&conn), [1, 2]);
        assert_eq!(
            migrate(&mut conn, &migrations).unwrap(),
            MigrateOutcome::UpToDate
        );
    }
}
