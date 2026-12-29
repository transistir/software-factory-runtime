//! The skeleton's decisions, as one pure function of their recorded inputs.

use ledger::{EventFilter, Ledger, LedgerError, Verdict, event_kind};
use policy::Policy;
use serde_json::Value;

use crate::selection;

/// `inputs.stage` names the station:
/// - `route`: the policy's build router over the intake facts.
/// - `select_builder`: which free model builds, from the snapshot alone, never the policy.
/// - `accept`: G2 (gate GREEN) and G1 (proof PROVEN) decide push and PR or reject.
pub fn rules(policy: &Policy, inputs: &Value) -> Verdict {
    let verdict = |rule: &str, action: &str, reason: String| Verdict {
        rule_id: rule.into(),
        action: action.into(),
        reason,
    };
    match inputs["stage"].as_str() {
        Some("route") => match policy.decide("build", &inputs["facts"]) {
            Some(row) => verdict(
                &row.id,
                row.then["action"].as_str().unwrap_or("none"),
                "first matching build row".into(),
            ),
            None => verdict("none", "skip", "no build row matches".into()),
        },
        Some(selection::STAGE) => selection::verdict(inputs),
        Some("accept") => {
            let gate = inputs["gate"]["gate"].as_str().unwrap_or("MISSING");
            let proof = inputs["proof"]["proof"].as_str().unwrap_or("MISSING");
            if gate != "GREEN" {
                verdict("G2", "reject", format!("gate {gate}"))
            } else if proof != "PROVEN" {
                verdict("G1", "reject", format!("proof {proof}"))
            } else {
                verdict("G2", "push_and_pr", "gate GREEN and proof PROVEN".into())
            }
        }
        other => verdict("none", "skip", format!("unknown stage {other:?}")),
    }
}

/// Re-runs every recorded decision from its stored inputs. Returns how many matched; a
/// mismatch is an error.
pub fn replay(ledger: &Ledger, policy: &Policy) -> Result<usize, LedgerError> {
    let decisions = ledger.events(EventFilter::kind(event_kind::DECISION_RECORDED))?;
    for event in &decisions {
        let hash = event.payload["snapshot_hash"].as_str().unwrap_or_default();
        let mut reason = String::new();
        ledger.replay(hash, |inputs| {
            let verdict = rules(policy, inputs);
            reason.clone_from(&verdict.reason);
            verdict
        })?;
        // A selection's reason is its readable result, and the ledger compares only actions.
        // Each event's own: several decisions can share a snapshot.
        let stored = event.payload["reason"].as_str().unwrap_or_default();
        if event.payload["rule_id"] == selection::STAGE && stored != reason {
            return Err(LedgerError::ReplayMismatch {
                snapshot_hash: hash.to_owned(),
                stored: stored.to_owned(),
                replayed: reason,
            });
        }
    }
    Ok(decisions.len())
}
