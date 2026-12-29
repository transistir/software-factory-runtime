//! The permit gate (spec part 17, "Permit gate"), walking skeleton slice of M0-05.
//!
//! [`issue`] runs the five gate steps on a proposed effect and, when they pass, writes
//! the intent (`held`) and consumes any single-use grant in one transaction. The
//! permit is that intent. [`recheck`] runs immediately before the effect, through
//! `Ledger::send`, so a candidate whose decision or bindings changed is never sent.
//!
//! Protected paths: a change that touches one needs a protected-change grant bound to
//! the exact candidate commit, and even then only reaches the fork (push, PR create
//! or update); it is never merged or labelled through this gate.

use ledger::{
    Actor, Bindings, EffectIntent, IntentKind, Ledger, LedgerError, NewEvent, NewIntent,
    Preconditions, Recheck,
};
use policy::Policy;
use serde_json::json;

pub const PERMIT_ISSUED: &str = "permit.issued";
pub const PERMIT_DENIED: &str = "permit.denied";
/// A person's grant, recorded with exact bindings (`grant`, `scope`, `candidate_commit`).
pub const GRANT_RECORDED: &str = "grant.recorded";
pub const GRANT_CONSUMED: &str = "grant.consumed";
pub const PROTECTED_CHANGE: &str = "protected_change";
/// The rule id the gate's own checks answer with.
pub const RULE: &str = "permit.gate";

/// A proposed external effect.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub repo: String,
    pub issue: String,
    pub task: String,
    pub kind: IntentKind,
    pub operation_id: String,
    /// The rule that decided the action.
    pub decided_by: String,
    pub bindings: Bindings,
    pub changed_paths: Vec<String>,
}

/// What is true now, read by the control plane just before the gate or the effect.
#[derive(Debug, Clone)]
pub struct Live {
    /// The rule id of the task's current decision, if it has one.
    pub current_decision: Option<String>,
    pub candidate_commit: String,
    pub base_commit: String,
    pub spec_hash: String,
    pub policy_version: String,
    pub quota_ok: bool,
    pub fence_ok: bool,
    /// The last eligibility check passed (`eligibility::check` returned no failures).
    pub eligible: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Denied {
    #[error("{0}")]
    Gate(String),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

/// Steps 1 to 3, the checks the recheck repeats: the action is the current decision,
/// the bindings are current, quota and the owner fence allow it, and the repository
/// is eligible.
fn current(rule: &str, bindings: &Bindings, live: &Live) -> Result<(), String> {
    if live.current_decision.as_deref() != Some(rule) {
        return Err(format!("{rule} is not the current decision"));
    }
    let stale = [
        (
            "candidate commit",
            &bindings.candidate_commit,
            &live.candidate_commit,
        ),
        ("base commit", &bindings.base_commit, &live.base_commit),
        ("spec hash", &bindings.spec_hash, &live.spec_hash),
        (
            "policy version",
            &bindings.policy_version,
            &live.policy_version,
        ),
    ];
    if let Some((name, _, _)) = stale.iter().find(|(_, bound, now)| bound != now) {
        return Err(format!("{name} changed since the permit"));
    }
    if !live.quota_ok {
        return Err("plan quota does not allow it".into());
    }
    if !live.fence_ok {
        return Err("the owner fence holds the task".into());
    }
    if !live.eligible {
        return Err("the repository is not eligible".into());
    }
    Ok(())
}

/// The protected paths the change touches, and the grant that covers them, if any.
fn protected(ledger: &Ledger, policy: &Policy, p: &Proposal) -> Result<Option<String>, String> {
    let hits = policy.protected_hits(&p.repo, &p.changed_paths);
    if hits.is_empty() {
        return Ok(None);
    }
    if !matches!(
        p.kind,
        IntentKind::CandidatePush | IntentKind::PrCreate | IntentKind::PrUpdate
    ) {
        return Err(format!(
            "protected change ({}) goes to the fork only",
            hits.join(", ")
        ));
    }
    let held = |kind: &str| {
        ledger
            .events(ledger::EventFilter::kind(kind))
            .map_err(|e| e.to_string())
    };
    let grant = &p.bindings.grant;
    let recorded = held(GRANT_RECORDED)?.into_iter().any(|e| {
        e.payload["grant"] == json!(grant)
            && e.payload["scope"] == json!(PROTECTED_CHANGE)
            && e.payload["candidate_commit"] == json!(p.bindings.candidate_commit)
    });
    let consumed = held(GRANT_CONSUMED)?
        .into_iter()
        .any(|e| e.payload["grant"] == json!(grant));
    if !recorded || consumed {
        return Err(format!(
            "held until a protected-change grant: {}",
            hits.join(", ")
        ));
    }
    Ok(Some(grant.clone()))
}

fn event(kind: &str, p: &Proposal, payload: serde_json::Value) -> NewEvent {
    let mut event = NewEvent::new(kind, Actor::rule(RULE), payload);
    event.issue = Some(p.issue.clone());
    event.task = Some(p.task.clone());
    event.policy_version = p.bindings.policy_version.clone();
    event
}

/// Runs the gate. On success the intent is written `held` and is the one-time permit;
/// on denial a `permit.denied` event says why and nothing else is written.
pub fn issue(
    ledger: &mut Ledger,
    policy: &Policy,
    p: &Proposal,
    live: &Live,
) -> Result<EffectIntent, Denied> {
    let checked =
        current(&p.decided_by, &p.bindings, live).and_then(|()| protected(ledger, policy, p));
    let grant = match checked {
        Ok(grant) => grant,
        Err(reason) => {
            ledger.append(vec![event(
                PERMIT_DENIED,
                p,
                json!({ "operation_id": p.operation_id, "reason": reason }),
            )])?;
            return Err(Denied::Gate(reason));
        }
    };
    let intent = ledger.transact(|tx| {
        if let Some(grant) = &grant {
            tx.append(event(GRANT_CONSUMED, p, json!({ "grant": grant })))?;
        }
        let intent = tx.plan_intent(NewIntent {
            operation_id: p.operation_id.clone(),
            kind: p.kind,
            bindings: p.bindings.clone(),
            preconditions: Preconditions::none(),
            retry_of: None,
            issue: Some(p.issue.clone()),
            task: Some(p.task.clone()),
            actor: Actor::rule(p.decided_by.clone()),
        })?;
        tx.append(event(
            PERMIT_ISSUED,
            p,
            json!({ "effect_id": intent.effect_id, "grant": grant }),
        ))?;
        Ok(intent)
    })?;
    Ok(intent)
}

/// The recheck immediately before the effect. Pass it to `Ledger::send`.
pub fn recheck(intent: &EffectIntent, live: &Live) -> Recheck {
    match current(&intent.actor.id, &intent.bindings, live) {
        Ok(()) => Recheck::Passed { rule: RULE.into() },
        Err(reason) => Recheck::Failed {
            rule: RULE.into(),
            reason,
        },
    }
}
