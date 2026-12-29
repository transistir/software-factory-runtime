//! Where external effects go (GitHub, Sentry). The spike never calls one for real:
//! the ledger only talks to the [`Destination`] trait, and tests and the demo use the
//! in-memory [`crate::fake::FakeDestination`].

use serde::{Deserialize, Serialize};

use crate::intent::EffectIntent;

/// A destination holds two answers for every effect: whether it already has the
/// operation, and what happened when it was asked to perform it.
///
/// A destination is not asked to deduplicate by `idempotency_key`. GitHub takes no
/// idempotency key (part 11, "Retries of an effect"): the key identifies one attempt
/// of an operation for the ledger, and nothing else. What keeps an effect from being
/// sent twice is the ledger, which sends an intent again only on the owner's
/// approval, after a fresh recheck. So `send` can be called for an intent that was
/// sent before, and a destination that does not deduplicate applies it twice.
pub trait Destination {
    /// Look for the operation `intent` describes: what the destination would hold if
    /// it had applied it, for example the fork ref, or the comment on the issue.
    fn check(&self, intent: &EffectIntent) -> Check;

    /// Perform the operation. It may not be the first time this intent arrives.
    fn send(&self, intent: &EffectIntent) -> Sent;
}

/// The destination's answer to "do you already have this operation?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// Yes: `0` is the destination's own id for it.
    Found(String),
    /// No. The destination read the question and answered it: it does not have the
    /// operation.
    NotFound,
    /// The destination answered, but not the question: the read cannot tell whether
    /// it has the operation (a listing that came back incomplete, for example).
    /// Nothing was learned, but the destination was read.
    Inconclusive(String),
    /// The destination could not be read at all (an outage, a permissions error).
    /// Not the same as "not found", and not the same as "cannot tell".
    Unreadable(String),
}

/// The destination's answer to "perform this operation".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    /// Applied. `destination_ref` is the destination's own id for it, once known.
    Applied { destination_ref: Option<String> },
    /// The destination refused. The effect did not happen.
    DefiniteFailure(String),
    /// No answer: a timeout or a lost reply. The effect may or may not have happened.
    Unknown(String),
}

/// The result of the recheck that runs immediately before every external call
/// (part 17; part 11, "Effect log, not a generic outbox"). `rule` is the id of the
/// rule that answered, for example the merge router row that authorized the effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recheck {
    Passed { rule: String },
    Failed { rule: String, reason: String },
}

/// The owner's explicit approval to resend a reconciled intent. `who` must be the
/// owner the ledger was opened with (`Ledger::open_with_owner`); anybody else's is
/// refused with `APPROVER_NOT_OWNER`. `reference` names the message or record the
/// approval came from, so it is never asked for twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerApproval {
    pub who: String,
    pub reference: String,
}
