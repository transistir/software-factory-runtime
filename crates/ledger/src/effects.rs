//! Effect intents in motion (part 11, "Effect intent", "Effect log, not a generic
//! outbox", "Failure and recovery").
//!
//! Intent before effect. One external action is one intent:
//!
//! 1. `plan_intent` writes it `held`, before anything is called.
//! 2. `authorize` runs the recheck; a failed recheck leaves it `held`.
//! 3. `mark_sent` commits `sent` before the call is made (consuming any resend
//!    approval in the same transaction), so a crash can never leave an effect that
//!    happened without the ledger knowing it might have.
//! 4. `record_outcome` stores the destination's answer. Only that answer moves an
//!    intent to `done` or `failed`; a lost reply makes it `unknown`.
//! 5. `reconcile` asks the destination about an `unknown` intent before anything is
//!    retried. Found is `done`. Not found, or a read that cannot tell, is
//!    `reconciled`. A destination that cannot be read leaves the intent `unknown`. In
//!    the last two cases the owner is asked, and that is a record: a
//!    `human_decision.requested` event.
//! 6. A reconciled intent is resent only with the owner's approval (`resend_reconciled`),
//!    as the same intent with the same idempotency key. It reads the destination
//!    first: found makes it `done`, unreadable leaves it `reconciled` with the
//!    approval kept, and otherwise the fresh recheck runs (a failing recheck leaves
//!    it `reconciled`, voids the approval and asks the owner again). GitHub takes no
//!    idempotency key, so the ledger never resends on its own.
//! 7. `decline` records the owner declining an `unknown` or `reconciled` intent,
//!    moving it to final `cancelled` so reads stop.
//!
//! Every state change is one transaction that also appends its event, so the intents
//! table can always be rebuilt from the event log.

use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::destination::{Check, Destination, OwnerApproval, Recheck, Sent};
use crate::error::LedgerError;
use crate::event::{self, Actor, ActorKind, AppendOutcome, Event, NewEvent};
use crate::human_decision::{self, Because};
use crate::intent::{EffectIntent, IntentState, NewIntent, idempotency_key};
use crate::ledger::{Ledger, Tx};
use crate::redact::storable;

const INTENT_COLUMNS: &str = "effect_id, operation_id, attempt, retry_of, kind, idempotency_key, \
     bindings, preconditions, state, destination_ref, times_sent, resend_approval, issue, task, \
     actor_kind, actor_id, created_seq, updated_seq";

/// The effects runner: the control plane itself, when no rule or person decided.
fn effects() -> Actor {
    Actor::system("effects")
}

/// Recovery after a crash or restart.
fn recover() -> Actor {
    Actor::system("recover")
}

/// The control plane asking the destination what it holds, after a crash or a lost
/// reply.
fn reconciling() -> Actor {
    Actor::system("reconcile")
}

pub(crate) fn load_intent(conn: &Connection, effect_id: Uuid) -> Result<EffectIntent, LedgerError> {
    conn.query_row(
        &format!("SELECT {INTENT_COLUMNS} FROM effect_intents WHERE effect_id = ?1"),
        [effect_id.to_string()],
        EffectIntent::from_row,
    )
    .optional()?
    .ok_or(LedgerError::IntentNotFound { effect_id })
}

fn intents_where(
    conn: &Connection,
    where_clause: &str,
    parameter: Option<&str>,
) -> Result<Vec<EffectIntent>, LedgerError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {INTENT_COLUMNS} FROM effect_intents WHERE {where_clause} ORDER BY created_seq, attempt"
    ))?;
    // No parameter when the clause names none (`1 = 1` binds nothing).
    let rows = statement.query_map(
        rusqlite::params_from_iter(parameter),
        EffectIntent::from_row,
    )?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(LedgerError::from)
}

/// Every attempt of `operation_id`, oldest first.
fn attempts(conn: &Connection, operation_id: &str) -> Result<Vec<EffectIntent>, LedgerError> {
    intents_where(conn, "operation_id = ?1", Some(operation_id))
}

/// Why `retry_of` may not start a new attempt: an earlier attempt is not final or is
/// already `done`, or `retry_of` does not name the latest attempt (which must be
/// `failed` or `cancelled`).
fn refusal(
    previous: &[EffectIntent],
    latest: &EffectIntent,
    retry_of: Uuid,
) -> Option<LedgerError> {
    let blocked = previous
        .iter()
        .find(|intent| !intent.state.is_settled() || intent.state == IntentState::Done)
        .or_else(|| {
            (latest.effect_id != retry_of
                || !matches!(latest.state, IntentState::Failed | IntentState::Cancelled))
            .then_some(latest)
        })?;
    Some(LedgerError::RetryBlocked {
        operation_id: blocked.operation_id.clone(),
        blocked_by: blocked.effect_id,
        state: blocked.state,
    })
}

/// The event a ledger-made append stored.
fn stored(outcome: AppendOutcome) -> Result<Event, LedgerError> {
    match outcome {
        AppendOutcome::Stored(event) => Ok(event),
        AppendOutcome::DuplicateIgnored => Err(LedgerError::Internal {
            detail: "a ledger-made event was ignored as a duplicate",
        }),
    }
}

/// Where a state change by the destination's answer leads.
struct Answer {
    to: IntentState,
    detail: Value,
    /// The destination's own id, when it gave one that can be stored.
    destination_ref: Option<String>,
}

impl Answer {
    fn into_step(self, actor: Actor) -> Step {
        Step {
            to: self.to,
            actor,
            detail: self.detail,
            destination_ref: self.destination_ref,
            approval: ApprovalChange::Keep,
        }
    }
}

fn answer(sent: &Sent) -> Answer {
    match sent {
        Sent::Applied { destination_ref } => {
            let omitted = destination_ref
                .as_deref()
                .is_some_and(|reference| crate::redact::find(reference).is_some());
            let mut detail = json!({
                "answer": "applied",
                "destination_ref": if omitted { None } else { destination_ref.clone() },
            });
            if omitted {
                detail["destination_ref_omitted"] = json!(true);
            }
            Answer {
                to: IntentState::Done,
                detail,
                destination_ref: if omitted {
                    None
                } else {
                    destination_ref.clone()
                },
            }
        }
        // The destination's text, made storable: a token-like reason never enters
        // the ledger, and an outcome must be recordable.
        Sent::DefiniteFailure(reason) => Answer {
            to: IntentState::Failed,
            detail: json!({ "answer": "refused", "reason": storable(reason) }),
            destination_ref: None,
        },
        Sent::Unknown(reason) => Answer {
            to: IntentState::Unknown,
            detail: json!({ "answer": "none", "reason": storable(reason) }),
            destination_ref: None,
        },
    }
}

/// What the `intent.reconciled` event says: how the destination answered when it was
/// asked whether it has the effect. That the owner is asked is not said here; it is
/// the `human_decision.requested` event written with it.
fn reconciled_detail(because: &Because) -> Value {
    let mut detail = json!({ "via": "reconciliation", "answer": because.name() });
    if let Some(reason) = because.reason() {
        detail["reason"] = json!(reason);
    }
    detail
}

/// Write an intent (`held`) before its effect runs. With `retry_of: None` it must be
/// the first attempt of the operation. With `retry_of: Some(id)` it is the next
/// attempt after `id` (the latest attempt, which must be `failed` or `cancelled`),
/// and is refused if any earlier attempt is not final or is already `done`.
pub(crate) fn plan_intent(tx: &mut Tx<'_>, new: NewIntent) -> Result<EffectIntent, LedgerError> {
    if new.operation_id.is_empty() {
        return Err(LedgerError::Empty {
            what: "operation_id",
        });
    }
    let previous = attempts(tx.conn(), &new.operation_id)?;
    let (attempt, retry_of) = match (new.retry_of, previous.last()) {
        (None, None) => (1, None),
        (None, Some(existing)) => {
            return Err(LedgerError::OperationAlreadyPlanned {
                operation_id: new.operation_id.clone(),
                effect_id: existing.effect_id,
                state: existing.state,
            });
        }
        (Some(retry_of), None) => {
            return Err(LedgerError::IntentNotFound {
                effect_id: retry_of,
            });
        }
        (Some(retry_of), Some(latest)) => {
            if !previous.iter().any(|intent| intent.effect_id == retry_of) {
                return Err(LedgerError::IntentNotFound {
                    effect_id: retry_of,
                });
            }
            if let Some(error) = refusal(&previous, latest, retry_of) {
                return Err(error);
            }
            // After a cancelled intent that had been sent, only an explicit request
            // from the owner starts a new attempt (part 11, LG14).
            if latest.state == IntentState::Cancelled && latest.times_sent > 0 {
                let Some(owner) = tx.owner.as_deref() else {
                    return Err(LedgerError::OwnerNotConfigured {
                        effect_id: latest.effect_id,
                    });
                };
                if new.actor.kind != ActorKind::Person || new.actor.id != owner {
                    return Err(LedgerError::approver_not_owner(
                        latest.effect_id,
                        &new.actor.id,
                    ));
                }
            }
            (latest.attempt + 1, Some(retry_of))
        }
    };

    let effect_id = Uuid::new_v4();
    let idempotency_key = idempotency_key(&new.operation_id, attempt);
    let mut created = NewEvent::new(
        event::kind::INTENT_CREATED,
        new.actor.clone(),
        json!({
            "effect_id": effect_id,
            "operation_id": new.operation_id,
            "attempt": attempt,
            "retry_of": retry_of,
            "kind": new.kind,
            "idempotency_key": idempotency_key,
            "bindings": new.bindings,
            "preconditions": new.preconditions,
            "state": "held",
        }),
    );
    created.issue = new.issue.clone();
    created.task = new.task.clone();
    created.policy_version = new.bindings.policy_version.clone();
    let created = stored(tx.append(created)?)?;
    tx.conn().execute(
        "INSERT INTO effect_intents (effect_id, operation_id, attempt, retry_of, issue, task,
             actor_kind, actor_id, kind, idempotency_key, bindings, preconditions, state,
             created_seq, updated_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'held', ?13, ?13)",
        rusqlite::params![
            effect_id.to_string(),
            new.operation_id,
            attempt,
            retry_of.map(|id| id.to_string()),
            new.issue,
            new.task,
            new.actor.kind.as_str(),
            new.actor.id,
            new.kind.as_str(),
            idempotency_key,
            serde_json::to_string(&new.bindings)?,
            serde_json::to_string(&new.preconditions)?,
            created.sequence,
        ],
    )?;
    load_intent(tx.conn(), effect_id)
}

/// How one step updates the intent's stored `resend_approval` and event payload.
enum ApprovalChange {
    /// Leave `resend_approval` as it is; do not carry it onto this event.
    Keep,
    /// Store `approval` on the intent and record it on this event.
    Set(OwnerApproval),
    /// Record any stored `resend_approval` on this event, then clear it on the
    /// intent so later events do not carry it (`mark_sent`).
    Consume,
    /// Clear `resend_approval` on the intent and do not carry it onto this event.
    Clear,
}

/// One recorded step of an intent.
struct Step {
    to: IntentState,
    actor: Actor,
    detail: Value,
    /// The destination's own id, once it gave one.
    destination_ref: Option<String>,
    /// How this step treats the intent's `resend_approval`.
    approval: ApprovalChange,
}

/// Move an intent to `step.to` and append the event that says so, in the caller's
/// transaction. A state it cannot go to is refused and nothing is written.
fn move_to(tx: &mut Tx<'_>, effect_id: Uuid, step: Step) -> Result<EffectIntent, LedgerError> {
    let intent = load_intent(tx.conn(), effect_id)?;
    // Staying `held` (failed recheck) or `reconciled` (unreadable destination or
    // failed resend recheck) is not a transition, and still records an event.
    let staying = step.to == intent.state
        && matches!(intent.state, IntentState::Held | IntentState::Reconciled);
    if !staying && !intent.state.can_go(step.to) {
        return Err(LedgerError::InvalidTransition {
            effect_id,
            from: intent.state,
            to: step.to,
        });
    }
    let mut payload = step.detail;
    payload["effect_id"] = json!(effect_id);
    payload["operation_id"] = json!(intent.operation_id);
    payload["attempt"] = json!(intent.attempt);
    payload["kind"] = json!(intent.kind);
    payload["idempotency_key"] = json!(intent.idempotency_key);
    payload["from"] = json!(intent.state);
    payload["state"] = json!(step.to);
    let event_approval = match &step.approval {
        ApprovalChange::Set(approval) => Some(approval),
        ApprovalChange::Consume => intent.resend_approval.as_ref(),
        ApprovalChange::Keep | ApprovalChange::Clear => None,
    };
    if let Some(approval) = event_approval {
        payload["resend"] = json!(intent.times_sent > 0);
        payload["owner_approval"] = json!(approval);
    }
    let event =
        stored(tx.append(intent.event_about(step.to.event_kind(), step.actor, payload))?)?;
    // `sent` is counted when it is committed, which is before the external call.
    let sending = u32::from(step.to == IntentState::Sent);
    let next_approval = match &step.approval {
        ApprovalChange::Keep => intent.resend_approval.as_ref(),
        ApprovalChange::Set(approval) => Some(approval),
        ApprovalChange::Consume | ApprovalChange::Clear => None,
    };
    let approval_json = next_approval.map(serde_json::to_string).transpose()?;
    tx.conn().execute(
        "UPDATE effect_intents
         SET state = ?2,
             destination_ref = COALESCE(?3, destination_ref),
             resend_approval = ?4,
             times_sent = times_sent + ?5,
             updated_seq = ?6
         WHERE effect_id = ?1",
        rusqlite::params![
            effect_id.to_string(),
            step.to.as_str(),
            step.destination_ref,
            approval_json,
            sending,
            event.sequence,
        ],
    )?;
    load_intent(tx.conn(), effect_id)
}

impl Ledger {
    /// Write an intent (`held`) in its own transaction. To write it in the same
    /// transaction as the decision, use `Tx::plan_intent` inside `transact`.
    pub fn plan_intent(&mut self, intent: NewIntent) -> Result<EffectIntent, LedgerError> {
        self.transact(|tx| tx.plan_intent(intent))
    }

    /// Every intent, oldest first.
    pub fn intents(&self) -> Result<Vec<EffectIntent>, LedgerError> {
        intents_where(&self.conn, "1 = 1", None)
    }

    /// Every intent currently in `state`.
    pub fn intents_in_state(&self, state: IntentState) -> Result<Vec<EffectIntent>, LedgerError> {
        intents_where(&self.conn, "state = ?1", Some(state.as_str()))
    }

    /// Every attempt of one operation, oldest first. A caller that restarts finds the
    /// intent it already planned here instead of planning it twice.
    pub fn attempts(&self, operation_id: &str) -> Result<Vec<EffectIntent>, LedgerError> {
        attempts(&self.conn, operation_id)
    }

    pub fn intent(&self, effect_id: Uuid) -> Result<EffectIntent, LedgerError> {
        load_intent(&self.conn, effect_id)
    }

    /// Run the recheck that precedes a never-sent external call. A passed recheck
    /// authorizes the intent; a failed one leaves it `held`, and it is never sent
    /// without a fresh recheck. An intent that was sent before can only be resent
    /// through [`resend_reconciled`](Self::resend_reconciled).
    pub fn authorize(
        &mut self,
        effect_id: Uuid,
        recheck: impl FnOnce(&EffectIntent) -> Recheck,
    ) -> Result<EffectIntent, LedgerError> {
        let intent = self.intent(effect_id)?;
        if intent.state != IntentState::Held {
            return Err(LedgerError::UnexpectedState {
                effect_id,
                expected: IntentState::Held,
                found: intent.state,
            });
        }
        if intent.times_sent > 0 {
            return Err(LedgerError::ApprovalRequired { effect_id });
        }
        let (to, actor, detail) = match recheck(&intent) {
            Recheck::Passed { rule } => (
                IntentState::Authorized,
                Actor::rule(rule.clone()),
                json!({ "recheck": "passed", "rule": rule }),
            ),
            Recheck::Failed { rule, reason } => (
                IntentState::Held,
                Actor::rule(rule.clone()),
                json!({ "recheck": "failed", "rule": rule, "reason": reason }),
            ),
        };
        self.step(
            effect_id,
            Step {
                to,
                actor,
                detail,
                destination_ref: None,
                approval: ApprovalChange::Keep,
            },
        )
    }

    /// Commit `sent` before the external call is made. Consumes any resend approval
    /// in the same transaction so later events do not carry it.
    pub fn mark_sent(&mut self, effect_id: Uuid) -> Result<EffectIntent, LedgerError> {
        self.step(
            effect_id,
            Step {
                to: IntentState::Sent,
                actor: effects(),
                detail: json!({}),
                destination_ref: None,
                approval: ApprovalChange::Consume,
            },
        )
    }

    /// Store the destination's answer to a `sent` call. Once an intent is `unknown`,
    /// only [`reconcile`](Self::reconcile) can settle it.
    pub fn record_outcome(
        &mut self,
        effect_id: Uuid,
        sent: Sent,
    ) -> Result<EffectIntent, LedgerError> {
        let intent = self.intent(effect_id)?;
        if intent.state != IntentState::Sent {
            return Err(LedgerError::UnexpectedState {
                effect_id,
                expected: IntentState::Sent,
                found: intent.state,
            });
        }
        let answer = answer(&sent);
        self.step(effect_id, answer.into_step(effects()))
    }

    /// Ask the destination about an `unknown` intent, before anything is retried
    /// (part 11, "Retries of an effect").
    ///
    /// - The destination has the effect: `done`.
    /// - It does not, or the read cannot tell: `reconciled`.
    /// - It cannot be read at all: the intent stays `unknown`. Nothing was learned.
    ///
    /// In the last two cases the owner is asked, and that is a record: a
    /// `human_decision.requested` event, written with the move to `reconciled` in one
    /// transaction. A question that is still open is not asked again.
    pub fn reconcile(
        &mut self,
        effect_id: Uuid,
        destination: &dyn Destination,
    ) -> Result<EffectIntent, LedgerError> {
        let intent = self.intent(effect_id)?;
        if intent.state != IntentState::Unknown {
            return Err(LedgerError::UnexpectedState {
                effect_id,
                expected: IntentState::Unknown,
                found: intent.state,
            });
        }
        match destination.check(&intent) {
            Check::Found(destination_ref) => {
                let mut found = answer(&Sent::Applied {
                    destination_ref: Some(destination_ref),
                });
                found.detail["via"] = json!("reconciliation");
                self.step(effect_id, found.into_step(reconciling()))
            }
            Check::NotFound => self.reconcile_asking(effect_id, Because::NotFound),
            Check::Inconclusive(reason) => {
                self.reconcile_asking(effect_id, Because::Inconclusive(reason))
            }
            Check::Unreadable(reason) => self.leave_unknown_asking(effect_id, reason),
        }
    }

    /// To `reconciled`, and the owner is asked why. One transaction: an intent is
    /// never reconciled without its question being on record.
    fn reconcile_asking(
        &mut self,
        effect_id: Uuid,
        because: Because,
    ) -> Result<EffectIntent, LedgerError> {
        self.transact(|tx| {
            let step = Answer {
                to: IntentState::Reconciled,
                detail: reconciled_detail(&because),
                destination_ref: None,
            }
            .into_step(reconciling());
            let reconciled = move_to(tx, effect_id, step)?;
            human_decision::ask(tx, &reconciled, because)?;
            Ok(reconciled)
        })
    }

    /// Left `unknown`, and the owner is asked: the destination could not be read, so
    /// nothing was learned about the effect. Only the destination's answer moves an
    /// intent on from here.
    fn leave_unknown_asking(
        &mut self,
        effect_id: Uuid,
        reason: String,
    ) -> Result<EffectIntent, LedgerError> {
        self.transact(|tx| {
            // Read again inside the transaction, as every write is.
            let intent = load_intent(tx.conn(), effect_id)?;
            if intent.state != IntentState::Unknown {
                return Err(LedgerError::UnexpectedState {
                    effect_id,
                    expected: IntentState::Unknown,
                    found: intent.state,
                });
            }
            human_decision::ask(tx, &intent, Because::Unreadable(reason))?;
            Ok(intent)
        })
    }

    /// Whose approval may resend an intent: the owner's, and nobody else's. No
    /// approval at all is `APPROVAL_REQUIRED`. With no owner configured nobody's is
    /// accepted (`OWNER_NOT_CONFIGURED`). An approval from anybody else is
    /// `APPROVER_NOT_OWNER`.
    fn check_approver(&self, effect_id: Uuid, approval: &OwnerApproval) -> Result<(), LedgerError> {
        if approval.who.is_empty() || approval.reference.is_empty() {
            return Err(LedgerError::ApprovalRequired { effect_id });
        }
        let Some(owner) = self.owner.as_deref() else {
            return Err(LedgerError::OwnerNotConfigured { effect_id });
        };
        if approval.who != owner {
            return Err(LedgerError::approver_not_owner(effect_id, &approval.who));
        }
        Ok(())
    }

    /// Record that the owner declined to continue an `unknown` or `reconciled` intent
    /// (part 11, "Retries of an effect"). Moves the intent to final `cancelled`,
    /// clears any kept resend approval, and closes any open owner question. Reads
    /// stop: recovery does not touch a `cancelled` intent.
    pub fn decline(
        &mut self,
        effect_id: Uuid,
        owner: &str,
        reference: &str,
        reason: &str,
    ) -> Result<EffectIntent, LedgerError> {
        let intent = self.intent(effect_id)?;
        if !matches!(intent.state, IntentState::Unknown | IntentState::Reconciled) {
            return Err(LedgerError::InvalidTransition {
                effect_id,
                from: intent.state,
                to: IntentState::Cancelled,
            });
        }
        if owner.is_empty() || reference.is_empty() {
            return Err(LedgerError::Empty {
                what: "owner and reference",
            });
        }
        let Some(configured) = self.owner.as_deref() else {
            return Err(LedgerError::OwnerNotConfigured { effect_id });
        };
        if owner != configured {
            return Err(LedgerError::approver_not_owner(effect_id, owner));
        }
        let mut detail = json!({
            "via": "owner_decline",
            "reference": reference,
        });
        if !reason.is_empty() {
            detail["reason"] = json!(reason);
        }
        self.step(
            effect_id,
            Step {
                to: IntentState::Cancelled,
                actor: Actor::person(owner),
                detail,
                destination_ref: None,
                approval: ApprovalChange::Clear,
            },
        )
    }

    /// Resend a reconciled intent on the owner's explicit approval (part 11,
    /// "Retries of an effect").
    ///
    /// Reads `destination` first:
    /// - `Found`: moves directly to `done` (clearing any kept approval) without
    ///   running the recheck or sending.
    /// - `Unreadable`: stays `reconciled` with the approval kept and records an
    ///   `intent.reconciled` event.
    ///   TODO(part 11): repeat reads with backoff until the read window ends, then
    ///   tell the owner to check by hand.
    /// - `NotFound` or `Inconclusive`: runs the fresh recheck. Only a passing
    ///   recheck moves the intent to `authorized`; a failed recheck leaves it
    ///   `reconciled`, voids the approval and asks the owner again.
    ///
    /// The approval must come from the owner the ledger was opened with
    /// (`Ledger::open_with_owner`); `check_approver` says what is refused. GitHub
    /// takes no idempotency key, so each approval that reaches `mark_sent` is one
    /// more send, and one more application at a destination that does not
    /// deduplicate.
    pub fn resend_reconciled(
        &mut self,
        effect_id: Uuid,
        destination: &dyn Destination,
        approval: OwnerApproval,
        recheck: impl FnOnce(&EffectIntent) -> Recheck,
    ) -> Result<EffectIntent, LedgerError> {
        let intent = self.intent(effect_id)?;
        if intent.state != IntentState::Reconciled {
            return Err(LedgerError::UnexpectedState {
                effect_id,
                expected: IntentState::Reconciled,
                found: intent.state,
            });
        }
        self.check_approver(effect_id, &approval)?;
        match destination.check(&intent) {
            Check::Found(destination_ref) => {
                let mut found = answer(&Sent::Applied {
                    destination_ref: Some(destination_ref),
                });
                found.detail["via"] = json!("reconciliation");
                let mut step = found.into_step(reconciling());
                // The read settled it: nothing is left to approve.
                step.approval = ApprovalChange::Clear;
                self.step(effect_id, step)
            }
            Check::Unreadable(reason) => {
                // TODO(part 11): repeat reads with backoff until the read window
                // ends, then tell the owner to check by hand.
                self.step(
                    effect_id,
                    Step {
                        to: IntentState::Reconciled,
                        actor: reconciling(),
                        detail: json!({
                            "via": "resend_check",
                            "answer": "unreadable",
                            "reason": storable(&reason),
                        }),
                        destination_ref: None,
                        approval: ApprovalChange::Set(approval),
                    },
                )
            }
            Check::NotFound | Check::Inconclusive(_) => match recheck(&intent) {
                Recheck::Passed { rule } => self.step(
                    effect_id,
                    Step {
                        to: IntentState::Authorized,
                        actor: Actor::rule(rule.clone()),
                        detail: json!({ "recheck": "passed", "rule": rule }),
                        destination_ref: None,
                        approval: ApprovalChange::Set(approval),
                    },
                ),
                Recheck::Failed { rule, reason } => self.transact(|tx| {
                    let reconciled = move_to(
                        tx,
                        effect_id,
                        Step {
                            to: IntentState::Reconciled,
                            actor: Actor::rule(rule.clone()),
                            detail: json!({
                                "recheck": "failed",
                                "rule": rule,
                                "reason": reason,
                                "approval_voided": true,
                            }),
                            destination_ref: None,
                            approval: ApprovalChange::Clear,
                        },
                    )?;
                    human_decision::ask(tx, &reconciled, Because::RecheckFailed(reason))?;
                    Ok(reconciled)
                }),
            },
        }
    }

    /// The normal path of one effect: recheck, mark `sent`, call, record the answer.
    /// The intent is `sent` on disk before `destination.send` is called.
    pub fn send(
        &mut self,
        effect_id: Uuid,
        destination: &dyn Destination,
        recheck: impl FnOnce(&EffectIntent) -> Recheck,
    ) -> Result<SendReport, LedgerError> {
        let intent = self.authorize(effect_id, recheck)?;
        if intent.state != IntentState::Authorized {
            return Ok(SendReport::Held(intent));
        }
        let intent = self.mark_sent(effect_id)?;
        let sent = destination.send(&intent);
        let intent = self.step(effect_id, answer(&sent).into_step(effects()))?;
        match sent {
            Sent::Applied { .. } => Ok(SendReport::Done(intent)),
            Sent::DefiniteFailure(_) => Ok(SendReport::Failed(intent)),
            // The reason is the destination's text. It is not stored, but it is
            // shown and logged, so it gets the same care as what is stored.
            Sent::Unknown(reason) => Err(LedgerError::OutcomeUnknown {
                effect_id,
                reason: storable(&reason),
            }),
        }
    }

    fn step(&mut self, effect_id: Uuid, step: Step) -> Result<EffectIntent, LedgerError> {
        self.transact(|tx| move_to(tx, effect_id, step))
    }

    /// After a crash or restart, before anything is retried. Never sends anything.
    ///
    /// One intent that cannot be reconciled does not stop the others: its failure is
    /// in the report and it stays `unknown` for the next recovery.
    pub fn recover(
        &mut self,
        destination: &dyn Destination,
    ) -> Result<RecoveryReport, LedgerError> {
        let mut report = RecoveryReport::default();
        // An authorization does not survive a restart: nothing is sent without a
        // fresh recheck (LG7). Never-sent intents go back to `held`; resends go
        // back to `reconciled` with their approval voided and the owner asked again.
        for intent in self.intents_in_state(IntentState::Authorized)? {
            if intent.times_sent > 0 {
                let reconciled = self.transact(|tx| {
                    let reconciled = move_to(
                        tx,
                        intent.effect_id,
                        Step {
                            to: IntentState::Reconciled,
                            actor: recover(),
                            detail: json!({
                                "reason": "restart: resend approval voided",
                                "approval_voided": true,
                            }),
                            destination_ref: None,
                            approval: ApprovalChange::Clear,
                        },
                    )?;
                    human_decision::ask(tx, &reconciled, Because::Restart)?;
                    Ok(reconciled)
                })?;
                report.reconciled.push(reconciled);
            } else {
                let intent = self.step(
                    intent.effect_id,
                    Step {
                        to: IntentState::Held,
                        actor: recover(),
                        detail: json!({ "reason": "restart: a fresh recheck is required" }),
                        destination_ref: None,
                        approval: ApprovalChange::Clear,
                    },
                )?;
                report.held_again.push(intent);
            }
        }
        // `sent` with no outcome: the process that was waiting for the answer is gone.
        for intent in self.intents_in_state(IntentState::Sent)? {
            let intent = self.step(
                intent.effect_id,
                Step {
                    to: IntentState::Unknown,
                    actor: recover(),
                    detail: json!({
                        "reason": "restart: the outcome was not recorded before the crash",
                    }),
                    destination_ref: None,
                    approval: ApprovalChange::Keep,
                },
            )?;
            report.marked_unknown.push(intent);
        }
        for intent in self.intents_in_state(IntentState::Unknown)? {
            match self.reconcile(intent.effect_id, destination) {
                Ok(after) if after.state == IntentState::Done => report.done.push(after),
                Ok(after) if after.state == IntentState::Reconciled => {
                    report.reconciled.push(after)
                }
                // The destination could not be read: still `unknown`, the owner asked.
                Ok(after) => report.unreadable.push(after),
                Err(error) => report.not_reconciled.push(NotReconciled {
                    intent,
                    code: error.code(),
                    detail: error.to_string(),
                }),
            }
        }
        Ok(report)
    }
}

/// What `Ledger::send` came to. An unknown outcome is not a report: it is the error
/// `EFFECT_OUTCOME_UNKNOWN`, so no caller can mistake it for success or failure.
#[derive(Debug, Clone, PartialEq)]
pub enum SendReport {
    Done(EffectIntent),
    Failed(EffectIntent),
    /// The recheck failed; the intent stays `held` and nothing was sent.
    Held(EffectIntent),
}

/// An intent recovery could not reconcile. It is still `unknown`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotReconciled {
    pub intent: EffectIntent,
    /// The error's stable code.
    pub code: &'static str,
    pub detail: String,
}

/// What one `recover` did. Every intent is in at most one list; none was sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RecoveryReport {
    /// Never-sent intents that were `authorized` and are `held` again.
    pub held_again: Vec<EffectIntent>,
    /// Intents that were `sent` and are now `unknown`.
    pub marked_unknown: Vec<EffectIntent>,
    /// Reconciled: the destination has them.
    pub done: Vec<EffectIntent>,
    /// Moved to `reconciled`, and the owner is asked: either the destination does
    /// not have them (or could not tell), or an authorized resend had its approval
    /// voided on restart.
    pub reconciled: Vec<EffectIntent>,
    /// Left `unknown`: the destination could not be read. The owner is asked, and
    /// only the next reconciliation that can read it moves them.
    pub unreadable: Vec<EffectIntent>,
    /// Left `unknown` because reconciling them failed.
    pub not_reconciled: Vec<NotReconciled>,
}
