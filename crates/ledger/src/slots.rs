//! Capacity reservations (spec part 20, "Reserve the whole run"): the CPU, memory and disk
//! a run holds while it lasts. Both shares of a run are reserved in one transaction. A
//! reservation is released, never deleted.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::LedgerError;
use crate::event::{self, Actor, AppendOutcome, NewEvent, uuid_from_sql};
use crate::ledger::{Ledger, Tx};

/// An amount of each thing a run holds. Memory and disk are in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Amount {
    pub cpu_milli: u64,
    pub memory: u64,
    pub disk: u64,
}

const NOTHING: Amount = Amount {
    cpu_milli: 0,
    memory: 0,
    disk: 0,
};

impl Amount {
    /// Each part with the name an error gives it.
    fn parts(self) -> [(&'static str, u64); 3] {
        [
            ("cpu_milli", self.cpu_milli),
            ("memory bytes", self.memory),
            ("disk bytes", self.disk),
        ]
    }

    /// What two runs, or two shares, hold together.
    fn plus(self, other: Self) -> Self {
        Self {
            cpu_milli: self.cpu_milli.saturating_add(other.cpu_milli),
            memory: self.memory.saturating_add(other.memory),
            disk: self.disk.saturating_add(other.disk),
        }
    }
}

/// The half of a run a slot is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Share {
    Build,
    Verify,
}

impl Share {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Verify => "verify",
        }
    }
}

/// A run that asks for room: each share names its node and what it needs there.
#[derive(Debug, Clone)]
pub struct NewReservation {
    pub repo: String,
    pub run: String,
    pub run_dir: String,
    pub policy_version: String,
    pub build: (String, Amount),
    pub verify: (String, Amount),
}

/// The room a run holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub id: Uuid,
    pub repo: String,
    pub run: String,
    pub run_dir: String,
    pub build: (String, Amount),
    pub verify: (String, Amount),
}

/// What one run takes from each node it has a share on. Its two shares never run at the
/// same time, so CPU and memory are the larger one; the trees of both are on the disk.
fn per_node<'a>(
    build: &'a (String, Amount),
    verify: &'a (String, Amount),
) -> BTreeMap<&'a str, Amount> {
    let mut nodes = BTreeMap::from([(build.0.as_str(), build.1)]);
    let (node, amount) = (verify.0.as_str(), verify.1);
    let held = nodes.entry(node).or_insert(NOTHING);
    *held = Amount {
        cpu_milli: held.cpu_milli.max(amount.cpu_milli),
        memory: held.memory.max(amount.memory),
        disk: held.disk.saturating_add(amount.disk),
    };
    nodes
}

/// The reservations not released yet, oldest first.
fn open(conn: &Connection) -> Result<Vec<Reservation>, LedgerError> {
    let mut statement = conn.prepare(
        "SELECT b.reservation, b.repo, b.run, b.run_dir,
                b.node, b.cpu_milli, b.memory_bytes, b.disk_bytes,
                v.node, v.cpu_milli, v.memory_bytes, v.disk_bytes
         FROM slots AS b
         JOIN slots AS v ON v.reservation = b.reservation AND v.share = 'verify'
         WHERE b.share = 'build' AND b.released_seq IS NULL
         ORDER BY b.reserved_seq, b.reservation",
    )?;
    let rows = statement.query_map([], |row| {
        let share = |first: usize| -> rusqlite::Result<(String, Amount)> {
            let amount = Amount {
                cpu_milli: row.get(first + 1)?,
                memory: row.get(first + 2)?,
                disk: row.get(first + 3)?,
            };
            Ok((row.get(first)?, amount))
        };
        Ok(Reservation {
            id: uuid_from_sql(row.get(0)?)?,
            repo: row.get(1)?,
            run: row.get(2)?,
            run_dir: row.get(3)?,
            build: share(4)?,
            verify: share(8)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(LedgerError::from)
}

impl Tx<'_> {
    /// Reserves both shares of a run, or nothing. `offers` is what each node can give to all
    /// runs together; what open reservations hold is taken off it here.
    pub fn reserve_run(
        &mut self,
        new: &NewReservation,
        offers: &BTreeMap<String, Amount>,
    ) -> Result<Uuid, LedgerError> {
        let shares = [(Share::Build, &new.build), (Share::Verify, &new.verify)];
        for (what, value) in [
            ("repo", &new.repo),
            ("run", &new.run),
            ("run_dir", &new.run_dir),
            ("node", &new.build.0),
            ("node", &new.verify.0),
        ] {
            if value.is_empty() {
                return Err(LedgerError::Empty { what });
            }
        }
        for (_, (_, amount)) in shares {
            for (what, value) in amount.parts() {
                if value == 0 || i64::try_from(value).is_err() {
                    return Err(LedgerError::InvalidAmount { what });
                }
            }
        }

        let open = open(self.conn())?;
        if open.iter().any(|r| r.repo == new.repo && r.run == new.run) {
            return Err(LedgerError::RunAlreadyReserved {
                run: new.run.clone(),
            });
        }
        let mut held: BTreeMap<&str, Amount> = BTreeMap::new();
        for reservation in &open {
            for (node, amount) in per_node(&reservation.build, &reservation.verify) {
                let sum = held.entry(node).or_insert(NOTHING);
                *sum = sum.plus(amount);
            }
        }
        let asked = per_node(&new.build, &new.verify);
        for (_, (node, _)) in shares {
            let node = node.as_str();
            let offered = offers.get(node).copied().unwrap_or(NOTHING);
            let taken = held.get(node).copied().unwrap_or(NOTHING);
            for (((what, needed), (_, offered)), (_, taken)) in asked[node]
                .parts()
                .into_iter()
                .zip(offered.parts())
                .zip(taken.parts())
            {
                let free = offered.saturating_sub(taken);
                if needed > free {
                    return Err(LedgerError::NoRoom {
                        node: node.to_owned(),
                        what,
                        needed,
                        free,
                    });
                }
            }
        }

        let id = Uuid::new_v4();
        let listed: Vec<Value> = shares
            .iter()
            .map(|(share, (node, amount))| {
                json!({
                    "share": share.as_str(), "node": node, "cpu_milli": amount.cpu_milli,
                    "memory_bytes": amount.memory, "disk_bytes": amount.disk,
                })
            })
            .collect();
        let sequence = self.slot_event(
            event::kind::SLOT_RESERVED,
            &new.policy_version,
            json!({ "reservation": id, "repo": new.repo, "run": new.run, "shares": listed }),
        )?;
        for (share, (node, amount)) in shares {
            self.conn().execute(
                "INSERT INTO slots (reservation, share, repo, run, run_dir, node, cpu_milli,
                                    memory_bytes, disk_bytes, reserved_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![
                    id.to_string(),
                    share.as_str(),
                    new.repo,
                    new.run,
                    new.run_dir,
                    node,
                    amount.cpu_milli,
                    amount.memory,
                    amount.disk,
                    sequence,
                ],
            )?;
        }
        Ok(id)
    }

    /// Gives back what the reservation `id` holds.
    pub fn release_run(
        &mut self,
        id: Uuid,
        policy_version: &str,
        why: &str,
    ) -> Result<(), LedgerError> {
        let (repo, run): (String, String) = self
            .conn()
            .query_row(
                "SELECT repo, run FROM slots WHERE reservation = ?1 AND released_seq IS NULL",
                [id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(LedgerError::ReservationNotFound { id })?;
        let sequence = self.slot_event(
            event::kind::SLOT_RELEASED,
            policy_version,
            json!({ "reservation": id, "repo": repo, "run": run, "why": why }),
        )?;
        self.conn().execute(
            "UPDATE slots SET released_seq = ?1 WHERE reservation = ?2 AND released_seq IS NULL",
            rusqlite::params![sequence, id.to_string()],
        )?;
        Ok(())
    }

    /// Appends one event about a reservation and gives the sequence it was stored at.
    fn slot_event(
        &mut self,
        kind: &str,
        policy_version: &str,
        payload: Value,
    ) -> Result<u64, LedgerError> {
        let mut event = NewEvent::new(kind, Actor::system("slots"), payload);
        event.policy_version = policy_version.to_owned();
        match self.append(event)? {
            AppendOutcome::Stored(event) => Ok(event.sequence),
            AppendOutcome::DuplicateIgnored => Err(LedgerError::Internal {
                detail: "a ledger-made event was ignored as a duplicate",
            }),
        }
    }
}

impl Ledger {
    /// The reservations that still hold room, oldest first.
    pub fn open_reservations(&self) -> Result<Vec<Reservation>, LedgerError> {
        open(&self.conn)
    }
}
