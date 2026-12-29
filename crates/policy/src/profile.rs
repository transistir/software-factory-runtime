//! Repository profiles (spec part 18): the facts about one repository, in TOML
//! validated by `profiles/repository-profile.schema.json`.
//!
//! The profile describes and the policy decides. [`onboard`] joins a profile to its
//! policy entry, and refuses when the policy has no entry or when a path the profile
//! proposes as protected, or a configuration file of a system that runs code on push,
//! is not protected in the policy. A profile has no automation field, so it can never
//! raise automation.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use crate::{Policy, RepoPolicy, schema_errors};

pub const SCHEMA: &str = include_str!("../../../profiles/repository-profile.schema.json");

/// What the factory expects each repository to provide, sooner or later.
pub const EXPECTED_PROVIDES: [&str; 4] = ["test", "build", "run-app", "feature-map"];

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(SCHEMA).expect("profile schema is valid JSON");
    jsonschema::validator_for(&schema).expect("profile schema compiles")
});

#[derive(Debug, Clone, Deserialize)]
pub struct System {
    pub name: String,
    pub runs_on: Vec<String>,
    pub config: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Profile {
    pub version: u32,
    pub repo: String,
    pub base_branch: String,
    pub provides: Vec<String>,
    pub commands: BTreeMap<String, String>,
    pub protected_paths: Vec<String>,
    pub systems: Vec<System>,
    #[serde(default)]
    pub ci: Ci,
}

/// What helps to tell why a check on a pull request is red. Without it, every red check
/// that was green on the base counts as caused by the change.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Ci {
    /// Failed checks that need a person's judgment instead of a builder round.
    pub human_review: Vec<String>,
    /// Checks that only report whether other checks passed. CI has not reported on a
    /// commit before each of these has.
    pub aggregates: Vec<Aggregate>,
    pub steps: Vec<CiStep>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Aggregate {
    pub check: String,
    /// The one step that looks at the other checks.
    pub step: String,
    /// Every check it looks at.
    pub sums_up: Vec<String>,
}

/// A step whose result depends only on some of the repository's files and on the outside
/// world, for example an audit of the locked dependencies.
#[derive(Debug, Clone, Deserialize)]
pub struct CiStep {
    pub check: String,
    pub step: String,
    /// Patterns for every file in the repository that can change the step's result.
    pub reads: Vec<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProfileError {
    #[error("profile is not valid TOML: {0}")]
    Toml(String),
    #[error("profile fails the schema: {0}")]
    Schema(String),
    #[error("policy has no entry for {0}")]
    NoPolicyEntry(String),
    #[error("{repo}: {path} ({why}) is not a protected path in the policy")]
    Unprotected {
        repo: String,
        path: String,
        why: String,
    },
}

impl Profile {
    pub fn parse(text: &str) -> Result<Self, ProfileError> {
        let table: toml::Table =
            toml::from_str(text).map_err(|e| ProfileError::Toml(e.to_string()))?;
        let json = serde_json::to_value(&table).map_err(|e| ProfileError::Toml(e.to_string()))?;
        schema_errors(&VALIDATOR, &json).map_err(ProfileError::Schema)?;
        serde_json::from_value(json).map_err(|e| ProfileError::Schema(e.to_string()))
    }

    /// What the factory expects that this profile does not provide yet (RP6 reports it).
    pub fn missing_provides(&self) -> Vec<&'static str> {
        EXPECTED_PROVIDES
            .into_iter()
            .filter(|p| !self.provides.iter().any(|have| have == p))
            .collect()
    }
}

/// A repository the factory may work on: its profile and its policy entry.
#[derive(Debug, Clone)]
pub struct Onboarded<'p> {
    pub profile: Profile,
    pub policy: &'p RepoPolicy,
}

/// Joins a profile to the policy. Every proposed protected path and every
/// configuration file of a system that runs code must be protected in the policy.
pub fn onboard(policy: &Policy, profile: Profile) -> Result<Onboarded<'_>, ProfileError> {
    let repo = profile.repo.clone();
    let entry = policy
        .repos
        .get(&repo)
        .ok_or_else(|| ProfileError::NoPolicyEntry(repo.clone()))?;
    let proposed = profile
        .protected_paths
        .iter()
        .map(|p| (p, "proposed by the profile".to_owned()));
    let configs = profile.systems.iter().flat_map(|s| {
        s.config
            .iter()
            .map(move |c| (c, format!("config of {}", s.name)))
    });
    for (path, why) in proposed.chain(configs) {
        if !entry.protected_paths.contains(path) {
            return Err(ProfileError::Unprotected {
                repo,
                path: path.clone(),
                why,
            });
        }
    }
    Ok(Onboarded {
        profile,
        policy: entry,
    })
}
