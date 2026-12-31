//! The factory's policy file (spec part 12): `policy/factory.toml`, validated by
//! `policy/factory.schema.json` before it is loaded.
//!
//! Walking skeleton slice of M0-03: the loader, the schema check, the rule-row loader
//! with its fixture requirement, and the automation ceiling per type. A version that
//! fails is refused and the old one stays ([`PolicyStore::offer`]).

pub mod expression;
pub mod paths;
pub mod profile;
pub mod role;
pub mod rules;

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::format_description::well_known::Iso8601;
use time::{Date, OffsetDateTime};

pub use rules::{RuleRow, first_match};

/// The schema every version must pass.
pub const SCHEMA: &str = include_str!("../../../policy/factory.schema.json");

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(SCHEMA).expect("policy schema is valid JSON");
    jsonschema::validator_for(&schema).expect("policy schema compiles")
});

/// Every schema error, joined, or nothing.
pub(crate) fn schema_errors(validator: &jsonschema::Validator, json: &Value) -> Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(json)
        .map(|e| format!("{} at {}", e, e.instance_path))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("policy is not valid TOML: {0}")]
    Toml(String),
    #[error("policy fails the schema: {0}")]
    Schema(String),
    #[error("policy rule rows refused: {0}")]
    Rules(String),
    #[error("policy version {offered} is not newer than the loaded version {loaded}")]
    NotNewer { offered: u32, loaded: u32 },
}

/// The most a type may reach. The ledger holds the effective level; an autopilot
/// ceiling still starts in shadow and needs an owner grant (part 09).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Automation {
    Manual,
    Autopilot,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoPolicy {
    pub data_class: String,
    /// GitHub logins whose labels count as decisions; other labels are context.
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default = "default_diff_limit")]
    pub autopilot_diff_limit: u32,
    #[serde(default)]
    pub automation: BTreeMap<String, Automation>,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    /// Whether the factory may act on what review bots find on its own pull requests.
    #[serde(default)]
    pub review_bots: ReviewBots,
}

/// The review bots the factory hears. Only an app the owner installed on the repository can
/// comment there as a bot, so the installation is the approval of each one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBots {
    #[default]
    None,
    All,
}

fn default_diff_limit() -> u32 {
    150
}

#[derive(Deserialize)]
struct Document {
    version: u32,
    #[serde(default)]
    repos: BTreeMap<String, RepoPolicy>,
    #[serde(default)]
    routers: BTreeMap<String, Vec<rules::RawRow>>,
    build: Option<Build>,
    strong_build: Option<Build>,
    #[serde(default)]
    evaluation: Evaluation,
    #[serde(default)]
    nodes: Nodes,
}

/// Which of the policy's builders a run uses. The owner picks by hand; choosing one from
/// the issue (part 13) comes after the first ten issues.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Builder {
    #[default]
    Default,
    Strong,
}

/// One harness and model the skeleton builds with.
#[derive(Debug, Clone, Deserialize)]
pub struct Build {
    pub harness: String,
    pub route: String,
    pub model: String,
    #[serde(default = "default_build_timeout")]
    pub timeout_minutes: u32,
    /// Where the default builder's model comes from. `model` is then the fallback. The
    /// schema refuses it on the strong builder.
    pub source: Option<Source>,
    /// Last UTC day covered by the strong builder's zero-retention agreement.
    #[serde(default, deserialize_with = "retention_date")]
    pub zero_retention_through: Option<Date>,
    /// The strong builder's stand-in from the day after [`Self::zero_retention_through`]. The
    /// schema refuses it on the default builder.
    pub fallback: Option<Fallback>,
    /// Set only by [`Self::on`], never by the policy file: this is the stand-in.
    #[serde(skip)]
    pub listed: bool,
}

/// Another model on the same route, whose zero retention has no last day.
#[derive(Debug, Clone, Deserialize)]
pub struct Fallback {
    pub model: String,
}

/// What says that a build's provider keeps nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// The policy, up to and including this UTC day; `None` when it names no day.
    Through(Option<Date>),
    /// The provider's public model list, read before each run.
    Listed,
}

impl From<Option<Date>> for Retention {
    fn from(through: Option<Date>) -> Self {
        Self::Through(through)
    }
}

fn retention_date<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Date>, D::Error> {
    Date::parse(&String::deserialize(d)?, &Iso8601::DATE)
        .map(Some)
        .map_err(|e| serde::de::Error::custom(format!("strong_build.zero_retention_through: {e}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RetentionExpired {
    #[error(
        "Set strong_build.zero_retention_through in policy/factory.toml before using the paid builder."
    )]
    Missing,
    #[error(
        "The strong builder's zero-retention agreement was valid through {0} (UTC). Check https://opencode.ai/docs/go/ and update strong_build.zero_retention_through in policy/factory.toml."
    )]
    Expired(Date),
}

impl RetentionExpired {
    pub fn check(route: &str, by: impl Into<Retention>, today: Date) -> Result<(), Self> {
        match by.into() {
            Retention::Through(None) if route == "opencode-go" => Err(Self::Missing),
            Retention::Through(Some(last_day)) if today > last_day => Err(Self::Expired(last_day)),
            _ => Ok(()),
        }
    }
}

impl Build {
    /// The build to use on `today`: this one, or its stand-in once the last day of the
    /// zero-retention agreement is over. A policy that names no day gets no stand-in.
    pub fn on(&self, today: Date) -> Self {
        match (&self.fallback, self.zero_retention_through) {
            (Some(_), Some(last_day)) if today > last_day => {
                self.stand_in().unwrap_or_else(|| self.clone())
            }
            _ => self.clone(),
        }
    }

    /// [`Self::on`] this UTC day.
    pub fn now(&self) -> Self {
        self.on(OffsetDateTime::now_utc().date())
    }

    /// The stand-in, whatever the day, if the policy names one.
    pub fn stand_in(&self) -> Option<Self> {
        self.fallback.as_ref().map(|other| Self {
            model: other.model.clone(),
            zero_retention_through: None,
            fallback: None,
            listed: true,
            ..self.clone()
        })
    }

    pub fn retention(&self) -> Retention {
        match self.listed {
            true => Retention::Listed,
            false => Retention::Through(self.zero_retention_through),
        }
    }

    pub fn check_retention(&self) -> Result<(), RetentionExpired> {
        RetentionExpired::check(
            &self.route,
            self.retention(),
            OffsetDateTime::now_utc().date(),
        )
    }
}

/// A program outside the factory that reports which free models exist and answer. The
/// factory decides what to do with the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub name: String,
    /// A report older than this is not used.
    #[serde(default = "default_source_age")]
    pub max_age_minutes: u32,
    /// The most smoke runs one selection may start.
    #[serde(default = "default_source_candidates")]
    pub max_candidates: u32,
    /// The least coding score of a model that is not ranked. Smoke shows that a model can be
    /// reached and used, not that it can fix a bug.
    #[serde(default = "default_min_coding")]
    pub min_coding: u32,
}

fn default_source_age() -> u32 {
    120
}

fn default_source_candidates() -> u32 {
    3
}

fn default_min_coding() -> u32 {
    25
}

fn default_build_timeout() -> u32 {
    30
}

/// The evaluation allowance (part 13, Evaluation jobs). Smoke, suites and shadow runs
/// are jobs of the factory, not of an issue, and reserve against this allowance, never
/// against an issue's budget. Until live quota readings exist (M2), it is a fixed number
/// of runs per day.
#[derive(Debug, Clone, Deserialize)]
pub struct Evaluation {
    #[serde(default = "default_runs_per_day")]
    pub runs_per_day: u32,
}

impl Default for Evaluation {
    fn default() -> Self {
        Self {
            runs_per_day: default_runs_per_day(),
        }
    }
}

fn default_runs_per_day() -> u32 {
    20
}

/// Capacity the factory leaves free on a node (part 20): CPU cores kept for the host,
/// memory kept in GiB and disk kept in GiB. The `[nodes]` section is optional and every
/// field falls back to its default.
#[derive(Debug, Clone, Deserialize)]
pub struct Nodes {
    #[serde(default = "default_keep_cpu")]
    pub keep_cpu: u64,
    #[serde(default = "default_keep_memory_gb")]
    pub keep_memory_gb: u64,
    #[serde(default = "default_keep_disk_gb")]
    pub keep_disk_gb: u64,
}

impl Default for Nodes {
    fn default() -> Self {
        Self {
            keep_cpu: default_keep_cpu(),
            keep_memory_gb: default_keep_memory_gb(),
            keep_disk_gb: default_keep_disk_gb(),
        }
    }
}

fn default_keep_cpu() -> u64 {
    1
}

fn default_keep_memory_gb() -> u64 {
    3
}

fn default_keep_disk_gb() -> u64 {
    20
}

/// One validated version of the policy file.
#[derive(Debug, Clone)]
pub struct Policy {
    pub version: u32,
    pub repos: BTreeMap<String, RepoPolicy>,
    pub routers: BTreeMap<String, Vec<RuleRow>>,
    /// The default builder.
    pub build: Option<Build>,
    /// The stronger one, for work the default one is not good enough for.
    pub strong_build: Option<Build>,
    pub evaluation: Evaluation,
    pub nodes: Nodes,
}

impl Policy {
    /// Parses and validates a version: TOML, then the schema, then every rule row.
    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        let table: toml::Table =
            toml::from_str(text).map_err(|e| PolicyError::Toml(e.to_string()))?;
        let json = serde_json::to_value(&table).map_err(|e| PolicyError::Toml(e.to_string()))?;
        schema_errors(&VALIDATOR, &json).map_err(PolicyError::Schema)?;
        let doc: Document =
            serde_json::from_value(json).map_err(|e| PolicyError::Schema(e.to_string()))?;
        let routers = doc
            .routers
            .into_iter()
            .map(|(name, rows)| rules::load_router(&name, rows).map(|rows| (name, rows)))
            .collect::<Result<_, _>>()
            .map_err(PolicyError::Rules)?;
        Ok(Self {
            version: doc.version,
            repos: doc.repos,
            routers,
            build: doc.build,
            strong_build: doc.strong_build,
            evaluation: doc.evaluation,
            nodes: doc.nodes,
        })
    }

    /// The version as the ledger records it on every event and decision.
    pub fn version_label(&self) -> String {
        self.version.to_string()
    }

    /// The entry the policy names for `builder`, if any.
    pub fn builder(&self, builder: Builder) -> Option<&Build> {
        match builder {
            Builder::Default => self.build.as_ref(),
            Builder::Strong => self.strong_build.as_ref(),
        }
    }

    /// The automation ceiling for a work type in a repository. A repository or type
    /// the policy does not list is manual.
    pub fn ceiling(&self, repo: &str, work_type: &str) -> Automation {
        self.repos
            .get(repo)
            .and_then(|r| r.automation.get(work_type).copied())
            .unwrap_or(Automation::Manual)
    }

    /// Whether merging work of this type needs a person. True for a manual ceiling,
    /// and for an autopilot ceiling the owner has not granted yet (shadow).
    pub fn merge_asks_person(&self, repo: &str, work_type: &str, owner_granted: bool) -> bool {
        self.ceiling(repo, work_type) == Automation::Manual || !owner_granted
    }

    /// The changed paths that a protected-path pattern of the repository covers.
    pub fn protected_hits<'a>(&self, repo: &str, changed: &'a [String]) -> Vec<&'a str> {
        let Some(entry) = self.repos.get(repo) else {
            return changed.iter().map(String::as_str).collect();
        };
        changed
            .iter()
            .filter(|path| {
                entry
                    .protected_paths
                    .iter()
                    .any(|p| paths::matches(p, path))
            })
            .map(String::as_str)
            .collect()
    }

    /// Walks one router: the first row that matches the facts, if any.
    pub fn decide(&self, router: &str, facts: &Value) -> Option<&RuleRow> {
        first_match(self.routers.get(router)?, facts)
    }
}

/// Holds the loaded version. A new version is validated before it replaces the old
/// one; a refused version leaves the old one in place.
#[derive(Debug, Default)]
pub struct PolicyStore {
    current: Option<Arc<Policy>>,
}

impl PolicyStore {
    pub fn current(&self) -> Option<Arc<Policy>> {
        self.current.clone()
    }

    /// Offers a merged version. Returns the loaded version number, or the reason it was
    /// refused; on refusal the current version is unchanged.
    pub fn offer(&mut self, text: &str) -> Result<u32, PolicyError> {
        let policy = Policy::parse(text)?;
        if let Some(loaded) = &self.current
            && policy.version <= loaded.version
        {
            return Err(PolicyError::NotNewer {
                offered: policy.version,
                loaded: loaded.version,
            });
        }
        let version = policy.version;
        self.current = Some(Arc::new(policy));
        Ok(version)
    }
}
