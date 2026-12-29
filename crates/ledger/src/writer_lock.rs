//! One writer (part 11, "One writer").
//!
//! A writer holds an exclusive advisory lock on `<db>.writer.lock` for as long as it
//! has the ledger open. The lock is released when the handle is dropped or when the
//! process dies, so a crash never leaves the ledger locked. Read-only handles do not
//! take it: readers never block the writer and are never blocked by it (WAL mode).

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::LedgerError;

/// The lock file that guards `db`.
pub fn lock_path(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}.writer.lock", db.display()))
}

/// Take the writer lock, or fail with `WRITER_LOCKED` if another writer holds it.
/// Any other failure of the lock is what it is, an I/O error: it does not say that
/// another writer has the ledger, and waiting for one to go away cannot fix it.
pub(crate) fn acquire(db: &Path) -> Result<File, LedgerError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(lock_path(db))?;
    file.try_lock().map_err(|error| refused(error, db))?;
    Ok(file)
}

/// What a failed `try_lock` means. Only "the lock is taken" is `WRITER_LOCKED`.
fn refused(error: TryLockError, db: &Path) -> LedgerError {
    match error {
        TryLockError::WouldBlock => LedgerError::WriterLocked {
            path: db.to_path_buf(),
        },
        TryLockError::Error(error) => LedgerError::Io(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{acquire, lock_path, refused};
    use crate::LedgerError;
    use std::fs::TryLockError;
    use std::io::Error;
    use std::path::Path;

    #[test]
    fn only_a_taken_lock_is_writer_locked() {
        let db = Path::new("/nowhere/ledger.db");
        let taken = refused(TryLockError::WouldBlock, db);
        assert!(
            matches!(&taken, LedgerError::WriterLocked { path } if *path == db),
            "{taken}"
        );
        assert_eq!(taken.code(), "WRITER_LOCKED");
        assert!(taken.is_retryable());

        // Any other failure is an I/O error: not another writer, and not retryable
        // as one. `EBADF` is the shape `try_lock` returns for a real OS failure.
        for error in [
            Error::from_raw_os_error(9),
            Error::from(std::io::ErrorKind::PermissionDenied),
            Error::from(std::io::ErrorKind::Unsupported),
        ] {
            let mapped = refused(TryLockError::Error(error), db);
            assert_eq!(mapped.code(), "IO_ERROR", "{mapped}");
            assert!(matches!(mapped, LedgerError::Io(_)));
            assert!(!mapped.is_retryable(), "{mapped}");
        }
    }

    #[test]
    fn second_writer_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ledger.db");
        let first = acquire(&db).unwrap();
        assert!(matches!(
            acquire(&db),
            Err(LedgerError::WriterLocked { .. })
        ));
        drop(first);
        assert!(acquire(&db).is_ok());
        assert!(lock_path(&db).ends_with("ledger.db.writer.lock"));
    }
}
