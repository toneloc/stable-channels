//! Only one copy of the app may open a wallet.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("Stable Channels is already open.")]
    AlreadyOpen,
    #[error("The wallet folder can't be locked: {0}")]
    Io(#[from] io::Error),
}

/// Held for as long as the wallet is open; the system frees it if the app dies.
#[derive(Debug)]
pub struct WalletLock {
    _file: File,
}

impl WalletLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, LockError> {
        // Beside the folder, so a restore can move the folder while the lock is held.
        let path = data_dir.with_extension("lock");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(LockError::AlreadyOpen),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_lock_is_refused_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let wallet = dir.path().join("wallet");
        let first = WalletLock::acquire(&wallet).unwrap();
        assert!(matches!(
            WalletLock::acquire(&wallet),
            Err(LockError::AlreadyOpen)
        ));
        drop(first);
        WalletLock::acquire(&wallet).unwrap();
    }

    #[test]
    fn the_lock_file_sits_beside_the_wallet_folder() {
        let dir = tempfile::tempdir().unwrap();
        let wallet = dir.path().join("deeper").join("wallet");
        let _lock = WalletLock::acquire(&wallet).unwrap();
        assert!(dir.path().join("deeper").join("wallet.lock").is_file());
        assert!(
            !wallet.exists(),
            "taking the lock must not create the wallet folder"
        );
    }
}
