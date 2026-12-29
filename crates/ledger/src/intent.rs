//! Effect intents (part 11, "Effect intent" and "Effect log, not a generic outbox").
//!
//! Every external action is one intent record, written before the call, with the
//! fields of the part 11 table plus the attempt identity: `operation_id`, `attempt`
//! (starting at 1) and `retry_of`. `idempotency_key` is derived from
//! `operation_id` and `attempt`, and `(operation_id, attempt)` is unique.
//!
//! The operations that move an intent between states live in [`crate::effects`].

use rusqlite::Row;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::destination::OwnerApproval;
use crate::event::{Actor, NewEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentKind {
    CandidatePush,
    PrCreate,
    PrUpdate,
    Comment,
    Label,
    Merge,
    Revert,
}

impl IntentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CandidatePush => "candidate_push",
            Self::PrCreate => "pr_create",
            Self::PrUpdate => "pr_update",
            Self::Comment => "comment",
            Self::Label => "label",
            Self::Merge => "merge",
            Self::Revert => "revert",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "candidate_push" => Self::CandidatePush,
            "pr_create" => Self::PrCreate,
            "pr_update" => Self::PrUpdate,
            "comment" => Self::Comment,
            "label" => Self::Label,
            "merge" => Self::Merge,
            "revert" => Self::Revert,
            _ => return None,
        })
    }
}

/// The states part 11 lists. `unknown` is a state of its own: it never counts as
/// failed, succeeded or safe to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentState {
    Held,
    Authorized,
    Sent,
    Done,
    Failed,
    Unknown,
    Reconciled,
    Cancelled,
}

impl std::fmt::Display for IntentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl IntentState {
    pub const ALL: [Self; 8] = [
        Self::Held,
        Self::Authorized,
        Self::Sent,
        Self::Done,
        Self::Failed,
        Self::Unknown,
        Self::Reconciled,
        Self::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Authorized => "authorized",
            Self::Sent => "sent",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Reconciled => "reconciled",
            Self::Cancelled => "cancelled",
        }
    }

    /// The state a stored row names.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// The event kind that records arrival in this state.
    pub fn event_kind(self) -> &'static str {
        match self {
            Self::Held => crate::event::kind::INTENT_HELD,
            Self::Authorized => crate::event::kind::INTENT_AUTHORIZED,
            Self::Sent => crate::event::kind::INTENT_SENT,
            Self::Done => crate::event::kind::INTENT_DONE,
            Self::Failed => crate::event::kind::INTENT_FAILED,
            Self::Unknown => crate::event::kind::INTENT_UNKNOWN,
            Self::Reconciled => crate::event::kind::INTENT_RECONCILED,
            Self::Cancelled => crate::event::kind::INTENT_CANCELLED,
        }
    }

    /// The only transitions part 11 allows:
    ///
    /// - `held -> authorized`: the recheck passed.
    /// - `held -> cancelled`: the control plane drops a never-sent intent.
    /// - `authorized -> sent`: committed before the external call is made, consuming
    ///   any resend approval.
    /// - `authorized -> held`: the recheck failed or went stale for a never-sent
    ///   intent.
    /// - `authorized -> reconciled`: the recheck failed or went stale for a resend;
    ///   the approval is voided and the owner is asked again.
    /// - `authorized -> cancelled`: the control plane drops a never-sent intent.
    /// - `sent -> done | failed`: only the destination's answer.
    /// - `sent -> unknown`: a timeout, a lost reply or a crash.
    /// - `unknown -> done`: reconciliation found the effect at the destination.
    /// - `unknown -> reconciled`: the destination was read and does not have the
    ///   effect, or the read cannot tell. The owner is asked.
    /// - `unknown -> cancelled`: the owner declines; reads stop.
    /// - `reconciled -> done`: the pre-resend destination read found the effect.
    /// - `reconciled -> authorized`: the owner approved a resend, the destination
    ///   did not confirm the effect, and the fresh recheck passed.
    /// - `reconciled -> cancelled`: the owner declines; reads stop.
    ///
    /// An `unknown` intent whose destination cannot be read stays `unknown`; a
    /// `reconciled` intent whose destination cannot be read on resend stays
    /// `reconciled` with its approval kept; a `reconciled` resend whose fresh
    /// recheck fails stays `reconciled` with its approval voided.
    ///
    /// Final states (`done`, `failed`, `cancelled`) never move again; a new attempt
    /// after `failed` or `cancelled` is a new intent (see `NewIntent::retry_of`).
    pub fn can_go(self, to: Self) -> bool {
        use IntentState::*;
        matches!(
            (self, to),
            (Held, Authorized | Cancelled)
                | (Authorized, Sent | Held | Reconciled | Cancelled)
                | (Sent, Done | Failed | Unknown)
                | (Unknown, Done | Reconciled | Cancelled)
                | (Reconciled, Done | Authorized | Cancelled)
        )
    }

    /// The intent is final (`done`, `failed`, or `cancelled`): it never moves again
    /// and nothing is left to reconcile.
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }

    /// The effect may have happened and nobody knows yet: it blocks any retry of the
    /// same operation until it is reconciled.
    pub fn is_unresolved(self) -> bool {
        matches!(self, Self::Unknown | Self::Reconciled)
    }
}

#[cfg(test)]
mod tests {
    use super::IntentState::{self, *};

    /// Every transition the ledger may make, and no other.
    const ALLOWED: &[(IntentState, IntentState)] = &[
        (Held, Authorized),
        (Held, Cancelled),
        (Authorized, Sent),
        (Authorized, Held),
        (Authorized, Reconciled),
        (Authorized, Cancelled),
        (Sent, Done),
        (Sent, Failed),
        (Sent, Unknown),
        (Unknown, Done),
        (Unknown, Reconciled),
        (Unknown, Cancelled),
        (Reconciled, Done),
        (Reconciled, Authorized),
        (Reconciled, Cancelled),
    ];

    #[test]
    fn transition_table_is_exactly_the_allowed_one() {
        for from in IntentState::ALL {
            for to in IntentState::ALL {
                let expected = ALLOWED.contains(&(from, to));
                assert_eq!(
                    from.can_go(to),
                    expected,
                    "{from} -> {to} is {}",
                    if expected { "allowed" } else { "not allowed" }
                );
            }
        }
    }

    #[test]
    fn unknown_is_neither_settled_nor_retryable_alone() {
        assert!(!Unknown.is_settled());
        assert!(Unknown.is_unresolved());
        assert!(Reconciled.is_unresolved());
        assert!(Done.is_settled());
        assert!(Failed.is_settled());
        assert!(!Failed.is_unresolved());
        assert!(Cancelled.is_settled());
        assert!(!Cancelled.is_unresolved());
    }
}

/// Exact inputs: candidate commit, base commit, spec hash, policy version, and the
/// grant the effect uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bindings {
    pub candidate_commit: String,
    pub base_commit: String,
    pub spec_hash: String,
    pub policy_version: String,
    pub grant: String,
}

/// What must still hold at the destination when the effect is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preconditions {
    /// The destination's main branch is still at this commit.
    pub main_is_at: Option<String>,
}

impl Preconditions {
    pub fn none() -> Self {
        Self { main_is_at: None }
    }
}

/// The idempotency key of one attempt of one operation.
pub fn idempotency_key(operation_id: &str, attempt: u32) -> String {
    format!("{operation_id}#{attempt}")
}

/// An intent as it is submitted. With `retry_of: None` it is the first attempt of an
/// operation; with `retry_of: Some(id)` it is the next attempt after `id` (the
/// latest attempt, which must be `failed` or `cancelled`).
#[derive(Debug, Clone, PartialEq)]
pub struct NewIntent {
    /// The stable id of the logical operation, for example
    /// `push:<repo>:<branch>:<candidate commit>`. Shared by every attempt.
    pub operation_id: String,
    pub kind: IntentKind,
    pub bindings: Bindings,
    pub preconditions: Preconditions,
    /// The failed or cancelled intent this one retries, if any.
    pub retry_of: Option<Uuid>,
    pub issue: Option<String>,
    pub task: Option<String>,
    /// The rule that decided the effect. It is the actor of the `intent.created` event.
    pub actor: Actor,
}

/// The intent as stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectIntent {
    pub effect_id: Uuid,
    pub operation_id: String,
    pub attempt: u32,
    pub retry_of: Option<Uuid>,
    pub kind: IntentKind,
    pub idempotency_key: String,
    pub bindings: Bindings,
    pub preconditions: Preconditions,
    pub state: IntentState,
    /// The destination's own id for the operation, once known.
    pub destination_ref: Option<String>,
    /// How many times `sent` was committed for this intent.
    pub times_sent: u32,
    /// The owner's approval to resend it, once given. A resend needs one.
    pub resend_approval: Option<OwnerApproval>,
    pub issue: Option<String>,
    pub task: Option<String>,
    pub actor: Actor,
    pub created_seq: u64,
    pub updated_seq: u64,
}

impl EffectIntent {
    /// True once the effect was sent and its outcome was never confirmed: from then
    /// on only the owner can have it sent again.
    pub fn needs_owner_to_resend(&self) -> bool {
        !self.state.is_settled() && self.times_sent > 0 && self.resend_approval.is_none()
    }

    /// An event about this intent: it concerns the intent's issue and task, under
    /// the intent's policy version.
    pub(crate) fn event_about(
        &self,
        kind: &str,
        actor: Actor,
        payload: serde_json::Value,
    ) -> NewEvent {
        let mut event = NewEvent::new(kind, actor, payload);
        event.issue = self.issue.clone();
        event.task = self.task.clone();
        event.policy_version = self.bindings.policy_version.clone();
        event
    }

    pub(crate) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let kind: String = row.get("kind")?;
        let state: String = row.get("state")?;
        let actor_kind: String = row.get("actor_kind")?;
        let malformed = |what: &str, value: String| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                format!("unknown intent {what} {value}").into(),
            )
        };
        let bindings: String = row.get("bindings")?;
        let preconditions: String = row.get("preconditions")?;
        let resend_approval: Option<String> = row.get("resend_approval")?;
        let parse = |error: serde_json::Error| {
            rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, error.into())
        };
        Ok(Self {
            effect_id: crate::event::uuid_from_sql(row.get("effect_id")?)?,
            operation_id: row.get("operation_id")?,
            attempt: row.get("attempt")?,
            retry_of: row
                .get::<_, Option<String>>("retry_of")?
                .map(crate::event::uuid_from_sql)
                .transpose()?,
            kind: IntentKind::parse(&kind).ok_or_else(|| malformed("kind", kind))?,
            idempotency_key: row.get("idempotency_key")?,
            bindings: serde_json::from_str(&bindings).map_err(parse)?,
            preconditions: serde_json::from_str(&preconditions).map_err(parse)?,
            state: IntentState::parse(&state).ok_or_else(|| malformed("state", state))?,
            destination_ref: row.get("destination_ref")?,
            times_sent: row.get("times_sent")?,
            resend_approval: resend_approval
                .map(|text| serde_json::from_str(&text))
                .transpose()
                .map_err(parse)?,
            issue: row.get("issue")?,
            task: row.get("task")?,
            actor: Actor {
                kind: match actor_kind.as_str() {
                    "rule" => crate::event::ActorKind::Rule,
                    "model" => crate::event::ActorKind::Model,
                    "person" => crate::event::ActorKind::Person,
                    "system" => crate::event::ActorKind::System,
                    _ => return Err(malformed("actor kind", actor_kind)),
                },
                id: row.get("actor_id")?,
            },
            created_seq: row.get("created_seq")?,
            updated_seq: row.get("updated_seq")?,
        })
    }
}
