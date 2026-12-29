//! Rule rows (part 12, Rule rows): an id, a condition over named facts, an action,
//! optional obligations, and at least one fixture. Routers walk their rows top to
//! bottom and the first match wins.

use serde::Deserialize;
use serde_json::Value;

use crate::expression::{self, Expr};

#[derive(Debug, Clone, Deserialize)]
pub struct RawRow {
    pub id: String,
    pub when: String,
    pub then: Value,
    #[serde(default)]
    pub obligations: Vec<String>,
    #[serde(default)]
    pub fixtures: Vec<String>,
}

/// A row whose condition has been parsed.
#[derive(Debug, Clone)]
pub struct RuleRow {
    pub id: String,
    pub when: Expr,
    pub then: Value,
    pub obligations: Vec<String>,
    pub fixtures: Vec<String>,
}

/// Checks one router's rows: unique ids, a fixture on every row, conditions that parse.
pub fn load_router(router: &str, rows: Vec<RawRow>) -> Result<Vec<RuleRow>, String> {
    let mut seen = std::collections::BTreeSet::new();
    rows.into_iter()
        .map(|row| {
            if !seen.insert(row.id.clone()) {
                return Err(format!("router {router}: row {} appears twice", row.id));
            }
            if row.fixtures.iter().all(|f| f.trim().is_empty()) {
                return Err(format!("router {router}: row {} has no fixture", row.id));
            }
            let when = expression::parse(&row.when)
                .map_err(|e| format!("router {router}: row {} condition: {e}", row.id))?;
            Ok(RuleRow {
                id: row.id,
                when,
                then: row.then,
                obligations: row.obligations,
                fixtures: row.fixtures,
            })
        })
        .collect()
}

/// The first row whose condition holds over the facts, or `None` when the station has
/// nothing left to do.
pub fn first_match<'a>(rows: &'a [RuleRow], facts: &Value) -> Option<&'a RuleRow> {
    rows.iter().find(|row| row.when.eval(facts))
}
