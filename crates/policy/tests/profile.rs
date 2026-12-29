//! Part 18 fixtures for the walking skeleton: RP1, plus the shipped guia-la profile.

use policy::Policy;
use policy::profile::{Profile, ProfileError, onboard};

const POLICY: &str = include_str!("../../../policy/factory.toml");
const GUIA_LA: &str = include_str!("../../../targets/guia-la/profile.toml");

#[test]
fn guia_la_profile_onboards_against_the_shipped_policy() {
    let policy = Policy::parse(POLICY).unwrap();
    let repo = onboard(&policy, Profile::parse(GUIA_LA).unwrap()).expect("guia-la is onboarded");
    assert_eq!(repo.profile.commands["test"], "pnpm vitest run");
    assert_eq!(repo.policy.data_class, "public");
    assert_eq!(
        repo.profile.missing_provides(),
        ["build", "run-app", "feature-map"]
    );
}

/// RP1: a new repository with an approved profile and policy entry runs in shadow,
/// with data changes only and no code change.
#[test]
fn rp1_new_repository_runs_in_shadow_with_no_code_change() {
    let policy = Policy::parse(&format!(
        "{POLICY}\n[repos.\"example/new\"]\ndata_class = \"public\"\nprotected_paths = [\".github/**\"]\n\
         [repos.\"example/new\".automation]\nmaintenance = \"autopilot\"\n"
    ))
    .unwrap();
    let profile = Profile::parse(
        "version = 1\nrepo = \"example/new\"\nbase_branch = \"main\"\nprovides = [\"test\"]\n\
         protected_paths = []\n[commands]\ntest = \"cargo test\"\n\
         [[systems]]\nname = \"github-actions\"\nruns_on = [\"pull_request\"]\nconfig = [\".github/**\"]\n",
    )
    .unwrap();
    onboard(&policy, profile).expect("onboarded from data alone");
    assert!(
        policy.merge_asks_person("example/new", "maintenance", false),
        "an autopilot ceiling starts in shadow until the owner grants it"
    );
}

#[test]
fn a_profile_cannot_raise_automation_or_drop_protection() {
    let raises = format!("{GUIA_LA}\n[automation]\nfeature = \"autopilot\"\n");
    assert!(matches!(
        Profile::parse(&raises),
        Err(ProfileError::Schema(_))
    ));

    let dropped = POLICY.replace(", \"apps/app/eas.json\"", "");
    assert_ne!(dropped, POLICY);
    let policy = Policy::parse(&dropped).unwrap();
    let refused = onboard(&policy, Profile::parse(GUIA_LA).unwrap()).unwrap_err();
    assert!(
        matches!(&refused, ProfileError::Unprotected { path, .. } if path == "apps/app/eas.json"),
        "{refused}"
    );
}

#[test]
fn a_profile_without_a_policy_entry_is_refused() {
    let policy = Policy::parse(POLICY).unwrap();
    let other = Profile::parse(&GUIA_LA.replace("luandro/guia-la", "someone/else")).unwrap();
    assert_eq!(
        onboard(&policy, other).unwrap_err(),
        ProfileError::NoPolicyEntry("someone/else".into())
    );
}
