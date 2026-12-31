//! Follow-up while a walk runs. A walk holds the ledger's only writer for about half an hour,
//! so between its long steps it looks at the pull requests itself. The look only tells: it
//! records merges and posts cards. A round that is due waits for the next pass.

use std::cell::Cell;
use std::time::{Duration, Instant};

use super::*;
use crate::walk::Job;

/// How often a walk looks, at most.
const EVERY: Duration = Duration::from_secs(10 * 60);

thread_local! {
    /// When the walk on this thread may look next. `None`: nobody asked it to.
    static NEXT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Lets the walks on this thread look, for as long as it is kept.
pub(crate) struct Watch;

/// The pull requests were just followed up on, so the first look is due a while from now.
pub(crate) fn watch() -> Watch {
    NEXT.set(Some(Instant::now() + EVERY));
    Watch
}

impl Drop for Watch {
    fn drop(&mut self) {
        NEXT.set(None);
    }
}

/// What a walk says of a pull request that a round is due for, or has not ended.
pub(super) fn left() -> Followed {
    Followed::Waiting("a repair round waits until the walk has ended".into())
}

/// A safe point of a walk: none of its containers runs, and none of its effects is under way.
/// What goes wrong here is printed, and the walk goes on.
pub(crate) fn look(ledger: &mut Ledger, job: &Job<'_>) {
    // A repair round builds here too, as a part of a pass: no pass runs inside it.
    let due = NEXT.get().is_some_and(|next| Instant::now() >= next);
    if !due || job.earlier.is_some() {
        return;
    }
    let now = OffsetDateTime::now_utc();
    let (policy, profile, cfg, out) = (job.policy, job.profile, job.cfg, job.out);
    match tell(ledger, policy, profile, cfg, out, job.issue_key, now) {
        Ok(all) => {
            for stands in all {
                let number = stands.number;
                match stands.followed {
                    Ok(followed) => eprintln!("factory: #{number}: {followed:?}"),
                    Err(e) => eprintln!("factory: #{number}: failed: {e}"),
                }
                for comment in stands.undelivered {
                    eprintln!("factory: #{number}: a comment did not arrive: {comment}");
                }
            }
        }
        Err(e) => eprintln!("factory: could not follow up during the walk: {e}"),
    }
    NEXT.set(Some(Instant::now() + EVERY));
}

/// A pass that only tells. It runs no recovery: the walk of `walking` has not ended, and only
/// looks dead. Its own pull requests are left to the next pass.
pub(crate) fn tell(
    ledger: &mut Ledger,
    policy: &Policy,
    profile: &Profile,
    cfg: &Config,
    out: &Outside<'_>,
    walking: &str,
    now: OffsetDateTime,
) -> Result<Vec<Stands>, WalkError> {
    let mut all = Vec::new();
    for pr in open_prs(ledger, profile)? {
        if pr.issue == walking {
            continue;
        }
        let one = One {
            policy,
            profile,
            cfg,
            out,
            now,
            pr: &pr,
            tell_only: true,
        };
        let followed = one.follow(ledger, &mut |_, _, _| {
            Err(WalkError::Step("no round runs during a walk".into()))
        });
        all.push(Stands {
            number: pr.number,
            followed,
            undelivered: one.undelivered(ledger)?,
        });
    }
    Ok(all)
}

#[cfg(test)]
pub(crate) fn overdue() {
    NEXT.with(|next| next.set(next.get().map(|_| Instant::now())));
}
