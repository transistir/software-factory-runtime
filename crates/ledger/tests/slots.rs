//! Capacity reservations (spec part 20, "Reserve the whole run"): the ledger half.
//!
//! A reservation holds one build share and one verify share on named nodes, all in one
//! transaction. It is released, never deleted or rewritten.

use std::collections::BTreeMap;
use std::sync::{Barrier, Mutex};

use ledger::{Amount, Ledger, LedgerError, NewReservation};
use uuid::Uuid;

const GB: u64 = 1 << 30;
const BUILD: Amount = Amount {
    cpu_milli: 500,
    memory: 4 * GB,
    disk: 4 * GB,
};
const VERIFY: Amount = Amount {
    cpu_milli: 2000,
    memory: 4 * GB,
    disk: 6 * GB,
};

fn reservation(
    repo: &str,
    run: &str,
    run_dir: &str,
    build: (&str, Amount),
    verify: (&str, Amount),
) -> NewReservation {
    NewReservation {
        repo: repo.into(),
        run: run.into(),
        run_dir: run_dir.into(),
        policy_version: "2026.12.01".into(),
        build: (build.0.into(), build.1),
        verify: (verify.0.into(), verify.1),
    }
}

fn offers<const N: usize>(entries: [(&str, Amount); N]) -> BTreeMap<String, Amount> {
    entries
        .into_iter()
        .map(|(node, amount)| (node.to_owned(), amount))
        .collect()
}

fn fresh() -> (tempfile::TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _) = Ledger::init(&dir.path().join("ledger.db")).unwrap();
    (dir, ledger)
}

/// ND5: two tasks ask for the last free slot at the same moment; one reservation
/// succeeds and the other waits with `NO_ROOM`.
#[test]
fn nd5_two_tasks_ask_for_the_last_slot_and_one_gets_it() {
    let (dir, ledger) = fresh();
    let ledger = Mutex::new(ledger);
    let barrier = Barrier::new(2);
    let offers = offers([(
        "lead",
        Amount {
            cpu_milli: 2000,
            memory: 4 * GB,
            disk: 10 * GB,
        },
    )]);
    let ask = |run: &str| -> Result<Uuid, LedgerError> {
        barrier.wait();
        let mut ledger = ledger.lock().unwrap();
        let new = reservation("r", run, "runs/x", ("lead", BUILD), ("lead", VERIFY));
        ledger.transact(|tx| tx.reserve_run(&new, &offers))
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| ask("issue-7"));
        let b = scope.spawn(|| ask("issue-8"));
        (a.join().unwrap(), b.join().unwrap())
    });
    let results = [a, b];
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    let refused = results.iter().find_map(|r| r.as_ref().err()).unwrap();
    // CPU is checked first, and the winner holds all of it.
    assert!(
        matches!(
            refused,
            LedgerError::NoRoom {
                node,
                what: "cpu_milli",
                needed: 2000,
                free: 0,
            } if node == "lead"
        ),
        "{refused}"
    );
    assert_eq!(refused.code(), "NO_ROOM");
    assert!(refused.is_retryable());
    let ledger = ledger.into_inner().unwrap();
    assert_eq!(ledger.open_reservations().unwrap().len(), 1);
    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    let rows: i64 = raw
        .query_row("SELECT COUNT(*) FROM slots", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2, "one build row and one verify row");
}

/// Both shares or neither: a verify share with no room leaves no row, no event and no
/// consumed commit sequence.
#[test]
fn both_shares_or_neither() {
    let (_dir, mut ledger) = fresh();
    let before = ledger.last_sequence().unwrap();
    let short = Amount {
        disk: VERIFY.disk - 1,
        ..VERIFY
    };
    let offers = offers([("builds", BUILD), ("verifies", short)]);
    let new = reservation(
        "r",
        "issue-7",
        "runs/issue-7",
        ("builds", BUILD),
        ("verifies", VERIFY),
    );
    let result = ledger.transact(|tx| tx.reserve_run(&new, &offers));
    assert!(
        matches!(
            &result,
            Err(LedgerError::NoRoom {
                node,
                what: "disk bytes",
                ..
            }) if node == "verifies"
        ),
        "{result:?}"
    );
    assert_eq!(ledger.last_sequence().unwrap(), before);
    assert!(
        ledger
            .events(ledger::EventFilter::kind("slot.reserved"))
            .unwrap()
            .is_empty()
    );
    assert!(ledger.open_reservations().unwrap().is_empty());
}

/// Memory is the larger share (the build and verifier do not run together) and disk is
/// their sum (both trees exist on the host). Exactly the demand fits; one byte less
/// does not.
#[test]
fn memory_is_the_larger_share_and_disk_the_sum() {
    for (offer, refused) in [
        (
            Amount {
                cpu_milli: 2000,
                memory: 4 * GB,
                disk: 10 * GB,
            },
            None,
        ),
        (
            Amount {
                cpu_milli: 2000,
                memory: 4 * GB - 1,
                disk: 10 * GB,
            },
            Some("memory bytes"),
        ),
        (
            Amount {
                cpu_milli: 2000,
                memory: 4 * GB,
                disk: 10 * GB - 1,
            },
            Some("disk bytes"),
        ),
    ] {
        let (_dir, mut ledger) = fresh();
        let offers = offers([("lead", offer)]);
        let new = reservation(
            "r",
            "issue-7",
            "runs/issue-7",
            ("lead", BUILD),
            ("lead", VERIFY),
        );
        let result = ledger.transact(|tx| tx.reserve_run(&new, &offers));
        match refused {
            None => {
                let id = result.unwrap();
                let open = ledger.open_reservations().unwrap();
                assert_eq!(open.len(), 1);
                assert_eq!(open[0].id, id);
                assert_eq!(open[0].build, ("lead".into(), BUILD));
                assert_eq!(open[0].verify, ("lead".into(), VERIFY));
            }
            Some(what) => assert!(
                matches!(&result, Err(LedgerError::NoRoom { what: got, .. }) if *got == what),
                "{result:?}"
            ),
        }
    }
}

/// A slot is append-only: once released it can be neither updated, deleted nor
/// replaced, also by raw SQL that bypasses the ledger library.
#[test]
fn a_released_slot_cannot_change() {
    let (dir, mut ledger) = fresh();
    let offers = offers([(
        "lead",
        Amount {
            cpu_milli: 2000,
            memory: 4 * GB,
            disk: 10 * GB,
        },
    )]);
    let new = reservation(
        "r",
        "issue-7",
        "runs/issue-7",
        ("lead", BUILD),
        ("lead", VERIFY),
    );
    let id = ledger.transact(|tx| tx.reserve_run(&new, &offers)).unwrap();
    ledger
        .transact(|tx| tx.release_run(id, "2026.12.01", "done"))
        .unwrap();
    drop(ledger);
    let raw = rusqlite::Connection::open(dir.path().join("ledger.db")).unwrap();
    let id = id.to_string();
    for sql in [
        format!("UPDATE slots SET node = 'other' WHERE reservation = '{id}'"),
        format!("UPDATE slots SET released_seq = NULL WHERE reservation = '{id}'"),
        format!("DELETE FROM slots WHERE reservation = '{id}'"),
        format!(
            "INSERT OR REPLACE INTO slots (reservation, share, repo, run, run_dir, node, \
             cpu_milli, memory_bytes, disk_bytes, reserved_seq) \
             VALUES ('{id}', 'build', 'r', 'issue-7', 'runs/issue-7', 'lead', 1, 1, 1, 1)"
        ),
    ] {
        let error = raw.execute(&sql, []).unwrap_err().to_string();
        assert!(error.contains("slots are append-only"), "{sql}: {error}");
    }
}
