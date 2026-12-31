//! M0-01 "Ledger core" spike (branch `m0-ledger-spike`).
//!
//! A SQLite (WAL) append-only event log with effect intents, fences, snapshots and
//! decisions, as described in part 11 of the software factory specification.
//!
//! - [`Ledger`] is the one writer's handle. Every state change goes through
//!   [`Ledger::transact`] and every event carries the part 11 envelope.
//! - [`effects`](crate) holds the effect log: [`NewIntent`], [`Destination`] and the
//!   operations that move an intent through `held`, `authorized`, `sent`, `done`,
//!   `failed`, `unknown`, `reconciled` and `cancelled`.
//! - `human_decision` records when the owner is asked, as an event
//!   ([`Ledger::open_owner_requests`] lists the questions still open).
//! - [`redact`] keeps secrets out: an event with a token-like string is refused.
//!
//! See `docs/m0-ledger-spike.md` for scope, what is not done, and the places the
//! specification is unclear.

pub mod destination;
mod effects;
mod error;
mod event;
pub mod fake;
mod hash;
mod human_decision;
mod intent;
mod ledger;
pub mod redact;
mod schema;
mod slots;
mod writer_lock;

pub use destination::{Check, Destination, OwnerApproval, Recheck, Sent};
pub use effects::{NotReconciled, RecoveryReport, SendReport};
pub use error::LedgerError;
/// The kinds of event this crate writes.
pub use event::kind as event_kind;
pub use event::{Actor, ActorKind, AppendOutcome, Event, NewEvent};
pub use intent::{
    Bindings, EffectIntent, IntentKind, IntentState, NewIntent, Preconditions, idempotency_key,
};
pub use ledger::{Decision, DecisionContext, EventFilter, Ledger, Tx, Verdict};
pub use schema::{EVENT_SCHEMA_VERSION, MigrateOutcome, SCHEMA_VERSION};
pub use slots::{Amount, NewReservation, Reservation, Share};

/// The schema version a ledger file has. Refuses a newer schema exactly like
/// opening the ledger does, and writes nothing.
pub fn schema_version_of(path: &std::path::Path) -> Result<u32, LedgerError> {
    Ledger::open_readonly(path)?.schema_version()
}
