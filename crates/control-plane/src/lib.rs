//! The control plane (SK-01): one decision cycle that walks one labelled issue through
//! the skeleton stations in order: a builder entry that passed smoke ([`smoke`], or
//! [`selection`] when the policy names a source of free models), eligibility, intake, the build rule, a build in a sandbox through the broker, the independent verifier, then the push to the fork and
//! the PR, each through the permit gate. The owner merges by hand; [`record_merge`]
//! writes that into the ledger.
//!
//! Every decision goes through `Ledger::decide` with [`rules`], so [`replay`] can
//! re-run each one from its stored inputs and get the same rule id and action.

mod base_report;
pub mod follow_up;
pub mod pass;
pub mod provider;
mod recovery;
pub mod rules;
pub mod selection;
mod slots;
pub mod smoke;
pub mod source;
mod update;
pub mod usage;
pub mod walk;
pub mod work;

pub use pass::{Followed, follow_up};
pub use rules::{replay, rules};
pub use smoke::{Smoked, smoke};
pub use walk::{Config, Outside, Reason, WalkError, Walked, record_merge, walk};
pub use work::{Turn, turn};

/// The disk each sandbox run may use up on a factory host, unless the run config says
/// otherwise.
pub const DEFAULT_DISK: u64 = sandbox::DISK;
