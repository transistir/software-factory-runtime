//! Reserving the whole run's capacity before the first model call (spec part 20).
//!
//! The control plane puts both shares of a run on the one factory node [`LEAD`]. Before a
//! run starts it clears the reservations a dead process left behind, measures what the host
//! can still give, and asks the ledger to reserve both shares in one transaction. A run that
//! cannot fit waits before intake: no attempt is counted and no model is called.

use std::collections::BTreeMap;
use std::path::Path;

use ledger::{Amount, Ledger, LedgerError, NewReservation};
use policy::Policy;
use uuid::Uuid;

use crate::walk::{Config, WalkError, Walked};

/// The single node this factory runs builds and verifies on.
pub(crate) const LEAD: &str = "lead";

const GB: u64 = 1 << 30;

/// What the build share holds. CPU and memory are the spec's defaults.
const BUILD: Amount = Amount {
    cpu_milli: 500,
    memory: 4 * GB,
    disk: 4 * GB,
};

/// What the verify share holds.
const VERIFY: Amount = Amount {
    cpu_milli: 2000,
    memory: 4 * GB,
    disk: 6 * GB,
};

/// What one run asks of the node it shares are on: the larger CPU and memory of the two
/// shares (they never run together), and the sum of their disks (both trees are on disk).
fn run_need() -> Amount {
    Amount {
        cpu_milli: BUILD.cpu_milli.max(VERIFY.cpu_milli),
        memory: BUILD.memory.max(VERIFY.memory),
        disk: BUILD.disk.saturating_add(VERIFY.disk),
    }
}

/// What this node can give all factory runs together, before the ledger subtracts what open
/// reservations hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Offer {
    /// What it can give now.
    now: Amount,
    /// The same with the memory other programs use given back. A run whose CPU or memory
    /// does not fit in this never fits here.
    idle: Amount,
}

/// Measures the offer. A fixed [`Config::offer`] is used as-is (tests).
pub(crate) fn offer(policy: &Policy, cfg: &Config) -> Result<Offer, WalkError> {
    if let Some(fixed) = cfg.offer {
        return Ok(Offer {
            now: fixed,
            idle: fixed,
        });
    }
    let host = sandbox::host(&cfg.run_dir)
        .map_err(|e| WalkError::Step(format!("read the host capacity: {e}")))?;
    Ok(left(&host, &policy.nodes, sandbox::room_to_start(cfg.disk)))
}

/// What is left of the host after what is kept back for it and for later sandbox starts.
fn left(host: &sandbox::Host, nodes: &policy::Nodes, room_to_start: u64) -> Offer {
    // `keep_cpu` is whole cores; the host count is thousandths of a core.
    let keep_cpu = nodes.keep_cpu.saturating_mul(1000);
    let keep_memory = nodes.keep_memory_gb.saturating_mul(GB);
    let keep_disk = nodes.keep_disk_gb.saturating_mul(GB);
    // Keep the larger of the policy's disk reserve and the room every later sandbox start
    // still checks for, so those checks keep passing.
    let disk = host.disk_free.saturating_sub(keep_disk.max(room_to_start));
    let idle = Amount {
        cpu_milli: host.cpu_milli.saturating_sub(keep_cpu),
        memory: host.memory_total.saturating_sub(keep_memory),
        disk,
    };
    Offer {
        // The reserve comes off what is available, so a run never uses the host's part.
        now: Amount {
            memory: host.memory_available.saturating_sub(keep_memory),
            ..idle
        },
        idle,
    }
}

/// Whether a run is too large for this host even when nothing else uses it.
fn never_fits(offer: &Offer) -> bool {
    let need = run_need();
    need.cpu_milli > offer.idle.cpu_milli || need.memory > offer.idle.memory
}

/// Cleans up dead runs, measures the offer and reserves the run. `Ok(Ok(id))` holds the
/// slot; `Ok(Err(waiting))` says the run must wait for room; an outer error is a real fault.
pub(crate) fn reserve(
    ledger: &mut Ledger,
    policy: &Policy,
    cfg: &Config,
    repo: &str,
    run: &str,
) -> Result<Result<Uuid, Walked>, WalkError> {
    // This process holds the only writer lock and starts one run at a time, so every open
    // reservation belongs to a process that died. End its containers, tidy its trees, then
    // free the slot.
    for dead in ledger.open_reservations()? {
        let dir = Path::new(&dead.run_dir);
        if dir.exists() {
            if let Err(e) = sandbox::end_run(&dead.run, dir) {
                // Keep the reservation: its containers may still be running and the next
                // reserve tries again.
                return Err(WalkError::Step(format!(
                    "end the dead run {}: {e}",
                    dead.run
                )));
            }
            if let Err(e) = sandbox::tidy(&dead.run, &cfg.image, dir) {
                eprintln!("factory: could not tidy {}: {e}", dir.display());
            }
        }
        release(ledger, policy, dead.id, "the factory stopped");
    }

    let offered = offer(policy, cfg)?;
    let mut offers = BTreeMap::new();
    offers.insert(LEAD.to_owned(), offered.now);

    let new = NewReservation {
        repo: repo.to_owned(),
        run: run.to_owned(),
        run_dir: cfg.run_dir.join(run).display().to_string(),
        policy_version: policy.version_label(),
        build: (LEAD.to_owned(), BUILD),
        verify: (LEAD.to_owned(), VERIFY),
    };

    match ledger.transact(|tx| tx.reserve_run(&new, &offers)) {
        Ok(id) => Ok(Ok(id)),
        Err(LedgerError::NoRoom {
            node,
            what,
            needed,
            free,
        }) => {
            let mut text =
                format!("no_room: this run needs {needed} {what} on {node}, {free} free");
            if never_fits(&offered) {
                text.push_str("; this machine can never run it with these settings");
            }
            Ok(Err(Walked::Waiting(text)))
        }
        Err(e) => Err(e.into()),
    }
}

/// Gives a reservation back. Never changes how the walk ended: a failure is printed and the
/// next [`reserve`] clears the slot as a dead one.
pub(crate) fn release(ledger: &mut Ledger, policy: &Policy, id: Uuid, why: &str) {
    let version = policy.version_label();
    if let Err(e) = ledger.transact(|tx| tx.release_run(id, &version, why)) {
        eprintln!("factory: could not release slot {id}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::{GB, left, never_fits};

    const NODES: policy::Nodes = policy::Nodes {
        keep_cpu: 1,
        keep_memory_gb: 3,
        keep_disk_gb: 20,
    };

    fn host(memory_total: u64, memory_available: u64) -> sandbox::Host {
        sandbox::Host {
            cpu_milli: 4000,
            memory_total,
            memory_available,
            disk_free: 50 * GB,
        }
    }

    /// Memory other programs use now may come back; a machine too small for a run stays so.
    #[test]
    fn a_busy_host_is_not_called_too_small() {
        let busy = left(&host(16 * GB, 5 * GB), &NODES, 0);
        assert_eq!((busy.now.memory, busy.idle.memory), (2 * GB, 13 * GB));
        assert!(!never_fits(&busy));

        let small = left(&host(6 * GB, 6 * GB), &NODES, 0);
        assert_eq!(small.now.memory, 3 * GB);
        assert!(never_fits(&small));
    }

    /// The larger of the two disk reserves is kept, and nothing goes below zero.
    #[test]
    fn what_the_host_keeps_is_taken_off_the_offer() {
        let offer = left(&host(16 * GB, 16 * GB), &NODES, 0);
        assert_eq!((offer.now.cpu_milli, offer.now.disk), (3000, 30 * GB));
        assert_eq!(left(&host(GB, GB), &NODES, 40 * GB).now.disk, 10 * GB);
        assert_eq!(left(&host(GB, GB), &NODES, 60 * GB).now.disk, 0);
        assert_eq!(left(&host(GB, GB), &NODES, 0).now.memory, 0);
    }
}
