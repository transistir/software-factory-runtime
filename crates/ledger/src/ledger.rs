//! The ledger handle: opening, the one writer, transactions and reads.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::LedgerError;
use crate::event::{self, AppendOutcome, Event, NewEvent, Slots};
use crate::hash::sha256_hex;
use crate::intent::{EffectIntent, NewIntent};
use crate::schema::{self, MIGRATIONS, MigrateOutcome};
use crate::writer_lock;

/// How long a statement waits for the database file before giving up with a
/// retryable `SQLITE_ERROR` (another process is mid-commit).
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) const EVENT_COLUMNS: &str = "sequence, ordinal, event_id, schema_version, kind, occurred_at, \
     issue, task, actor_kind, actor_id, policy_version, payload";

/// One writer's handle on the ledger. Every state change goes through `transact`.
pub struct Ledger {
    pub(crate) conn: Connection,
    // Held, never read: dropping it releases the one-writer lock.
    _writer_lock: Option<fs::File>,
    path: PathBuf,
    /// The id of the person who may approve the resend of a reconciled intent. It is
    /// configuration, not a record: it is given when the ledger is opened
    /// (`open_with_owner`), and while it is `None` nobody's approval is accepted.
    pub(crate) owner: Option<String>,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger")
            .field("path", &self.path)
            .field("read_only", &self._writer_lock.is_none())
            .field("owner", &self.owner)
            .finish()
    }
}

impl Ledger {
    /// Create a new ledger at `path` and open it for writing. Parent directories are
    /// created 0700 and the database file 0600. An existing file is opened, not reset.
    ///
    /// No owner is configured, so nobody's approval can resend an intent
    /// (`OWNER_NOT_CONFIGURED`). The control plane opens its ledger with its owner
    /// instead: [`Self::init_with_owner`].
    pub fn init(path: &Path) -> Result<(Self, MigrateOutcome), LedgerError> {
        Self::init_inner(path, None)
    }

    /// [`Self::init`], with `owner` the id of the one person whose approval can
    /// resend a reconciled intent (part 11, "Retries of an effect"). An approval from
    /// anybody else is refused with `APPROVER_NOT_OWNER`.
    pub fn init_with_owner(
        path: &Path,
        owner: &str,
    ) -> Result<(Self, MigrateOutcome), LedgerError> {
        Self::init_inner(path, Some(owner_id(owner)?))
    }

    /// Open for writing: takes the one-writer lock, refuses a newer schema, migrates
    /// an older one. The file must exist (`init` creates it).
    ///
    /// No owner is configured, so nobody's approval can resend an intent
    /// (`OWNER_NOT_CONFIGURED`); see [`Self::open_with_owner`].
    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        Self::open_inner(path, false, None).map(|(ledger, _)| ledger)
    }

    /// [`Self::open`], with `owner` the id of the one person whose approval can
    /// resend a reconciled intent. An approval from anybody else is refused with
    /// `APPROVER_NOT_OWNER`.
    pub fn open_with_owner(path: &Path, owner: &str) -> Result<Self, LedgerError> {
        Self::open_inner(path, false, Some(owner_id(owner)?)).map(|(ledger, _)| ledger)
    }

    /// Open read-only. No lock is taken and nothing is migrated; a newer schema is
    /// still refused.
    pub fn open_readonly(path: &Path) -> Result<Self, LedgerError> {
        Self::open_inner(path, true, None).map(|(ledger, _)| ledger)
    }

    fn init_inner(path: &Path, owner: Option<&str>) -> Result<(Self, MigrateOutcome), LedgerError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        Self::open_inner(path, false, owner)
    }

    fn open_inner(
        path: &Path,
        read_only: bool,
        owner: Option<&str>,
    ) -> Result<(Self, MigrateOutcome), LedgerError> {
        if !path.is_file() {
            return Err(LedgerError::Io(std::io::Error::new(
                ErrorKind::NotFound,
                format!("no ledger at {}", path.display()),
            )));
        }
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(path, flags)?;

        // Refuse a database from a newer binary before anything else is done: when
        // this returns an error no lock file, pragma or migration has touched it.
        let version = schema::schema_version(&conn)?;
        let pending = schema::pending(version, MIGRATIONS)?;
        if read_only && !pending.is_empty() {
            // A read-only handle only reads the current schema: it cannot migrate.
            return Err(LedgerError::SchemaTooOld {
                db: version,
                binary: schema::SCHEMA_VERSION,
            });
        }
        let mut migrated = MigrateOutcome::UpToDate;
        let writer_lock = if read_only {
            None
        } else {
            let lock = writer_lock::acquire(path)?;
            // Re-checked under the lock: another writer may have migrated in between.
            migrated = schema::migrate(&mut conn, MIGRATIONS)?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            // Part 11 asks for `synchronous=FULL` on commits that authorize a dispatch
            // or an effect. The spike uses it for every commit: slower, never less safe.
            conn.pragma_update(None, "synchronous", "FULL")?;
            Some(lock)
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;

        Ok((
            Self {
                conn,
                _writer_lock: writer_lock,
                path: path.to_path_buf(),
                owner: owner.map(str::to_owned),
            },
            migrated,
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `f` inside one `BEGIN IMMEDIATE` transaction. Everything it appends gets
    /// the same `sequence`; if it returns an error, nothing is kept. The sequence is
    /// allocated by the first event actually stored, so a transaction that stores
    /// nothing consumes no sequence.
    pub fn transact<T>(
        &mut self,
        f: impl FnOnce(&mut Tx<'_>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        let owner = self.owner.clone();
        let inner = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut tx = Tx {
            inner,
            slots: Slots::default(),
            owner,
        };
        let value = f(&mut tx)?;
        tx.inner.commit()?;
        Ok(value)
    }

    /// Append events in one transaction. Duplicate ids are ignored.
    pub fn append(&mut self, events: Vec<NewEvent>) -> Result<Vec<AppendOutcome>, LedgerError> {
        self.transact(|tx| events.into_iter().map(|event| tx.append(event)).collect())
    }

    /// Record a decision: its inputs are hashed into a snapshot and the verdict is
    /// stored against that hash, in one transaction.
    pub fn decide(
        &mut self,
        inputs: &Value,
        next_action: impl FnOnce(&Value) -> Verdict,
        context: DecisionContext,
    ) -> Result<Decision, LedgerError> {
        self.transact(|tx| tx.record_decision(inputs, &next_action(inputs), &context))
    }

    /// Replay: re-run `next_action` on the stored inputs of `snapshot_hash` and check
    /// that the recorded decision still matches. Reads only.
    pub fn replay(
        &self,
        snapshot_hash: &str,
        next_action: impl FnOnce(&Value) -> Verdict,
    ) -> Result<Decision, LedgerError> {
        let inputs =
            self.snapshot_inputs(snapshot_hash)?
                .ok_or_else(|| LedgerError::SnapshotNotFound {
                    snapshot_hash: snapshot_hash.to_owned(),
                })?;
        let canonical = canonical_json(&inputs)?;
        if sha256_hex(canonical.as_bytes()) != snapshot_hash {
            return Err(LedgerError::SnapshotCorrupt {
                snapshot_hash: snapshot_hash.to_owned(),
            });
        }
        let replayed = next_action(&inputs).describe();
        let stored = self.decisions_for(snapshot_hash)?;
        let Some(first) = stored.first() else {
            return Err(LedgerError::SnapshotNotFound {
                snapshot_hash: snapshot_hash.to_owned(),
            });
        };
        if stored
            .iter()
            .any(|decision| decision.describe() != replayed)
        {
            return Err(LedgerError::ReplayMismatch {
                snapshot_hash: snapshot_hash.to_owned(),
                stored: first.describe(),
                replayed,
            });
        }
        Ok(first.clone())
    }

    /// The first decision recorded for `snapshot_hash`.
    pub fn decision(&self, snapshot_hash: &str) -> Result<Option<Decision>, LedgerError> {
        Ok(self.decisions_for(snapshot_hash)?.into_iter().next())
    }

    /// The inputs recorded for `snapshot_hash`.
    pub fn snapshot_inputs(&self, snapshot_hash: &str) -> Result<Option<Value>, LedgerError> {
        let text: Option<String> = self
            .conn
            .query_row(
                "SELECT inputs FROM snapshots WHERE snapshot_hash = ?1",
                [snapshot_hash],
                |row| row.get(0),
            )
            .optional()?;
        text.map(|text| Ok(serde_json::from_str(&text)?))
            .transpose()
    }

    fn decisions_for(&self, snapshot_hash: &str) -> Result<Vec<Decision>, LedgerError> {
        let mut statement = self.conn.prepare(
            "SELECT event_id, snapshot_hash, rule_id, action, reason
             FROM decisions WHERE snapshot_hash = ?1
             ORDER BY (SELECT sequence FROM events WHERE event_id = decisions.event_id)",
        )?;
        let rows = statement.query_map([snapshot_hash], |row| {
            Ok(Decision {
                event_id: event::uuid_from_sql(row.get("event_id")?)?,
                snapshot_hash: row.get("snapshot_hash")?,
                rule_id: row.get("rule_id")?,
                action: row.get("action")?,
                reason: row.get("reason")?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::from)
    }

    /// Events in ledger order, narrowed by `filter`.
    pub fn events(&self, filter: EventFilter) -> Result<Vec<Event>, LedgerError> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events
             WHERE (?1 IS NULL OR kind = ?1)
               AND (?2 IS NULL OR issue = ?2)
               AND (?3 IS NULL OR task = ?3)
             ORDER BY sequence, ordinal"
        ))?;
        let rows = statement.query_map(
            rusqlite::params![filter.kind, filter.issue, filter.task],
            Event::from_row,
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::from)
    }

    pub fn event(&self, event_id: Uuid) -> Result<Option<Event>, LedgerError> {
        self.conn
            .query_row(
                &format!("SELECT {EVENT_COLUMNS} FROM events WHERE event_id = ?1"),
                [event_id.to_string()],
                Event::from_row,
            )
            .optional()
            .map_err(LedgerError::from)
    }

    /// The sequence of the last committed transaction (0 when the ledger is empty).
    pub fn last_sequence(&self) -> Result<u64, LedgerError> {
        let sequence: Option<u64> =
            self.conn
                .query_row("SELECT MAX(sequence) FROM commits", [], |row| row.get(0))?;
        Ok(sequence.unwrap_or(0))
    }

    pub fn schema_version(&self) -> Result<u32, LedgerError> {
        schema::schema_version(&self.conn)
    }

    /// The current fence of `task`, if it has one.
    pub fn fence(&self, task: &str) -> Result<Option<String>, LedgerError> {
        self.conn
            .query_row(
                "SELECT fence FROM task_fences WHERE task = ?1",
                [task],
                |row| row.get(0),
            )
            .optional()
            .map_err(LedgerError::from)
    }
}

/// Which events `Ledger::events` returns.
#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub kind: Option<String>,
    pub issue: Option<String>,
    pub task: Option<String>,
}

impl EventFilter {
    /// Every event.
    pub fn all() -> Self {
        Self::default()
    }

    pub fn kind(kind: impl Into<String>) -> Self {
        Self {
            kind: Some(kind.into()),
            ..Self::default()
        }
    }

    pub fn issue(issue: impl Into<String>) -> Self {
        Self {
            issue: Some(issue.into()),
            ..Self::default()
        }
    }
}

/// What a decision function returns: the rule id that decided, the action and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub rule_id: String,
    pub action: String,
    pub reason: String,
}

impl Verdict {
    fn describe(&self) -> String {
        format!("{} -> {}", self.rule_id, self.action)
    }
}

/// A recorded decision: rule id, inputs snapshot hash, chosen action, reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub event_id: Uuid,
    pub snapshot_hash: String,
    pub rule_id: String,
    pub action: String,
    pub reason: String,
}

impl Decision {
    fn describe(&self) -> String {
        Verdict {
            rule_id: self.rule_id.clone(),
            action: self.action.clone(),
            reason: self.reason.clone(),
        }
        .describe()
    }
}

/// Where a decision belongs: the issue and task it concerns, who decided, and under
/// which policy version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionContext {
    pub issue: Option<String>,
    pub task: Option<String>,
    /// The rule that decided.
    pub actor: event::Actor,
    pub policy_version: String,
}

/// One open transaction. Everything appended through it commits together.
pub struct Tx<'a> {
    inner: Transaction<'a>,
    slots: Slots,
    /// The owner the ledger was opened with, for rules that only the owner may start.
    pub(crate) owner: Option<String>,
}

impl Tx<'_> {
    pub(crate) fn conn(&self) -> &Connection {
        &self.inner
    }

    /// Store one event. Refuses an unknown schema version or a token-like string
    /// (which fails the whole transaction); ignores a duplicate event id.
    pub fn append(&mut self, event: NewEvent) -> Result<AppendOutcome, LedgerError> {
        self.slots.append(&self.inner, event)
    }

    /// Give `task` a new owner fence. Whoever still holds the old one is stale: their
    /// writes are refused from now on.
    pub fn set_fence(
        &mut self,
        task: &str,
        fence: &str,
        actor: event::Actor,
    ) -> Result<Event, LedgerError> {
        if task.is_empty() || fence.is_empty() {
            return Err(LedgerError::Empty {
                what: "task and fence",
            });
        }
        let previous = self.fence(task)?;
        let mut changed = NewEvent::new(
            event::kind::TASK_FENCE_CHANGED,
            actor,
            serde_json::json!({ "fence": fence, "previous": previous }),
        );
        changed.task = Some(task.to_owned());
        let event = stored(self.append(changed)?)?;
        self.conn().execute(
            "INSERT INTO task_fences (task, fence, changed_seq) VALUES (?1, ?2, ?3)
             ON CONFLICT (task) DO UPDATE SET fence = excluded.fence, changed_seq = excluded.changed_seq",
            rusqlite::params![task, fence, event.sequence],
        )?;
        Ok(event)
    }

    /// Append an event on behalf of the current owner of `task`. The fence is compared
    /// inside the transaction, so a fence change can never interleave with the write.
    pub fn append_fenced(
        &mut self,
        task: &str,
        fence: &str,
        mut event: NewEvent,
    ) -> Result<AppendOutcome, LedgerError> {
        match self.fence(task)? {
            None => {
                return Err(LedgerError::FenceNotFound {
                    task: task.to_owned(),
                });
            }
            Some(current) if current != fence => {
                return Err(LedgerError::StaleFence {
                    task: task.to_owned(),
                });
            }
            Some(_) => {}
        }
        event.task = Some(task.to_owned());
        self.append(event)
    }

    pub fn fence(&self, task: &str) -> Result<Option<String>, LedgerError> {
        self.conn()
            .query_row(
                "SELECT fence FROM task_fences WHERE task = ?1",
                [task],
                |row| row.get(0),
            )
            .optional()
            .map_err(LedgerError::from)
    }

    /// Hash `inputs` into a snapshot (once per distinct inputs) and record the
    /// `Verdict` decided from it.
    pub fn record_decision(
        &mut self,
        inputs: &Value,
        verdict: &Verdict,
        context: &DecisionContext,
    ) -> Result<Decision, LedgerError> {
        let canonical = canonical_json(inputs)?;
        let snapshot_hash = sha256_hex(canonical.as_bytes());
        // One `snapshot.recorded` event per distinct inputs: the same inputs always
        // give the same hash, so a later decision on them reuses the snapshot.
        let known: Option<String> = self
            .conn()
            .query_row(
                "SELECT snapshot_hash FROM snapshots WHERE snapshot_hash = ?1",
                [&snapshot_hash],
                |row| row.get(0),
            )
            .optional()?;
        if known.is_none() {
            let event = stored(self.append(context_event(
                event::kind::SNAPSHOT_RECORDED,
                context,
                serde_json::json!({ "snapshot_hash": snapshot_hash, "inputs": inputs }),
            ))?)?;
            self.conn().execute(
                "INSERT INTO snapshots (snapshot_hash, inputs, sequence) VALUES (?1, ?2, ?3)",
                rusqlite::params![snapshot_hash, canonical, event.sequence],
            )?;
        }

        let event = stored(self.append(context_event(
            event::kind::DECISION_RECORDED,
            context,
            serde_json::json!({
                "snapshot_hash": snapshot_hash,
                "rule_id": verdict.rule_id,
                "action": verdict.action,
                "reason": verdict.reason,
            }),
        ))?)?;
        let decision = Decision {
            event_id: event.event_id,
            snapshot_hash,
            rule_id: verdict.rule_id.clone(),
            action: verdict.action.clone(),
            reason: verdict.reason.clone(),
        };
        self.conn().execute(
            "INSERT INTO decisions (event_id, snapshot_hash, rule_id, action, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                decision.event_id.to_string(),
                decision.snapshot_hash,
                decision.rule_id,
                decision.action,
                decision.reason,
            ],
        )?;
        Ok(decision)
    }

    /// The current state of an intent, read inside this transaction.
    pub fn intent(&self, effect_id: Uuid) -> Result<EffectIntent, LedgerError> {
        crate::effects::load_intent(self.conn(), effect_id)
    }

    /// Write an intent (`held`) before its effect runs.
    pub fn plan_intent(&mut self, intent: NewIntent) -> Result<EffectIntent, LedgerError> {
        crate::effects::plan_intent(self, intent)
    }
}

/// An event that belongs to a decision: same issue, task, actor and policy version.
fn context_event(kind: &str, context: &DecisionContext, payload: Value) -> NewEvent {
    let mut event = NewEvent::new(kind, context.actor.clone(), payload);
    event.issue = context.issue.clone();
    event.task = context.task.clone();
    event.policy_version = context.policy_version.clone();
    event
}

/// The one byte string a set of inputs is hashed from: the compact JSON of the value.
/// Object keys come out sorted, so the same inputs always give the same bytes.
fn canonical_json(inputs: &Value) -> Result<String, LedgerError> {
    Ok(serde_json::to_string(inputs)?)
}

/// The event a ledger-made append stored. These events always carry a fresh id, so
/// "ignored as a duplicate" would mean an invariant broke.
fn stored(outcome: AppendOutcome) -> Result<Event, LedgerError> {
    match outcome {
        AppendOutcome::Stored(event) => Ok(event),
        AppendOutcome::DuplicateIgnored => Err(LedgerError::Internal {
            detail: "a ledger-made event was ignored as a duplicate",
        }),
    }
}

/// The owner's id as it was configured, or `INVALID_INPUT` when none was given.
fn owner_id(owner: &str) -> Result<&str, LedgerError> {
    if owner.is_empty() {
        return Err(LedgerError::Empty { what: "owner" });
    }
    Ok(owner)
}

#[cfg(test)]
mod tests {
    use super::Ledger;
    use crate::destination::Recheck;
    use crate::fake::FakeDestination;
    use crate::{Actor, Bindings, EffectIntent, IntentKind, NewIntent, Preconditions, SendReport};

    /// `PRAGMA synchronous` as SQLite reports it: 0 is OFF, 1 NORMAL, 2 FULL.
    fn synchronous(ledger: &Ledger) -> i64 {
        ledger
            .conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap()
    }

    fn journal_mode(ledger: &Ledger) -> String {
        ledger
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap()
    }

    /// Part 11, "Storage details": the writer connection commits in WAL mode with
    /// `synchronous=FULL`.
    #[test]
    fn the_writer_connection_commits_with_synchronous_full() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ledger.db");
        let (mut ledger, _) = Ledger::init(&db).unwrap();
        assert_eq!(synchronous(&ledger), 2, "PRAGMA synchronous must be FULL");
        assert_eq!(journal_mode(&ledger).to_lowercase(), "wal");

        // Still FULL after commits that store an event and move an intent.
        let pushed = ledger
            .plan_intent(NewIntent {
                operation_id: "push:org/repo:main".to_owned(),
                kind: IntentKind::CandidatePush,
                bindings: Bindings {
                    candidate_commit: "0f3a5c7d9b1e3f5a7c9d1b3e5f7a9c1d3e5f7a9b".to_owned(),
                    base_commit: "1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e".to_owned(),
                    spec_hash: "9d8c7b6a5f4e3d2c1b0a99887766554433221100aabbccddeeff00112233445566"
                        .to_owned(),
                    policy_version: "2026.12.01".to_owned(),
                    grant: "grant-1".to_owned(),
                },
                preconditions: Preconditions::none(),
                retry_of: None,
                issue: Some("42".to_owned()),
                task: Some("task-7".to_owned()),
                actor: Actor::rule("M1"),
            })
            .unwrap();
        let SendReport::Done(done) = ledger
            .send(
                pushed.effect_id,
                &FakeDestination::new(),
                |_: &EffectIntent| Recheck::Passed {
                    rule: "permit".to_owned(),
                },
            )
            .unwrap()
        else {
            panic!("the push is applied");
        };
        assert_eq!(done.state, crate::IntentState::Done);
        assert_eq!(synchronous(&ledger), 2);

        // And on a writer that opens the ledger again.
        drop(ledger);
        let ledger = Ledger::open(&db).unwrap();
        assert_eq!(synchronous(&ledger), 2);
    }

    #[test]
    fn an_owner_is_configured_or_refused_never_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ledger.db");
        let error = Ledger::init_with_owner(&db, "").unwrap_err();
        assert_eq!(error.code(), "INVALID_INPUT");
        assert!(!db.exists(), "a refused configuration touches nothing");

        let (ledger, _) = Ledger::init_with_owner(&db, "luandro").unwrap();
        assert_eq!(ledger.owner.as_deref(), Some("luandro"));
        drop(ledger);

        // The owner is configuration, not a record: opening without it configures none.
        let ledger = Ledger::open(&db).unwrap();
        assert_eq!(ledger.owner, None);
    }
}
