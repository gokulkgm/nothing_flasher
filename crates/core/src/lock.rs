use crate::error::{CoreError, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LockOwner {
    pid: u32,
    mode: String,
    started_unix_secs: u64,
}

pub struct FlashLock {
    file: File,
    info_path: Option<PathBuf>,
}

impl Drop for FlashLock {
    fn drop(&mut self) {
        if let Some(info_path) = &self.info_path {
            let _ = fs::remove_file(info_path);
        }
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

pub struct PrepareLocks {
    _flash_shared: FlashLock,
    _prepare_exclusive: FlashLock,
}

pub fn flash_lock_path(root: &Path) -> PathBuf {
    root.join(".flash.lock")
}

fn prepare_lock_path(root: &Path) -> PathBuf {
    root.join(".prepare.lock")
}

fn info_path_for(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("lock.info")
}

pub fn acquire_flash_lock(root: &Path, mode: LockMode) -> Result<FlashLock> {
    acquire_lock(&flash_lock_path(root), mode, "flash")
}

pub fn acquire_staging_lock(root: &Path) -> Result<FlashLock> {
    acquire_lock(&prepare_lock_path(root), LockMode::Exclusive, "staging")
}

pub fn acquire_prepare_locks(root: &Path) -> Result<PrepareLocks> {
    fs::create_dir_all(root)?;
    let flash_shared = acquire_flash_lock(root, LockMode::Shared)?;
    let prepare_exclusive = acquire_lock(&prepare_lock_path(root), LockMode::Exclusive, "prepare")?;
    Ok(PrepareLocks {
        _flash_shared: flash_shared,
        _prepare_exclusive: prepare_exclusive,
    })
}

fn acquire_lock(lock_path: &Path, mode: LockMode, label: &str) -> Result<FlashLock> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;

    let locked = match mode {
        LockMode::Exclusive => FileExt::try_lock_exclusive(&file),
        LockMode::Shared => FileExt::try_lock_shared(&file),
    };
    if let Err(error) = locked {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            let owner = read_owner(&info_path_for(lock_path))
                .map(|owner| {
                    format!(
                        " (held by pid {} in {} mode since unix {})",
                        owner.pid, owner.mode, owner.started_unix_secs
                    )
                })
                .unwrap_or_default();
            return Err(CoreError::Busy(format!(
                "lock {} ({label}) is already held{owner}; refusing concurrent flash or preparation",
                lock_path.display()
            )));
        }
        return Err(error.into());
    }

    let info_path = info_path_for(lock_path);
    if mode == LockMode::Exclusive {
        let owner = LockOwner {
            pid: std::process::id(),
            mode: label.to_string(),
            started_unix_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        if let Ok(json) = serde_json::to_vec(&owner) {
            write_owner_atomic(&info_path, &json);
        }
    }

    Ok(FlashLock {
        file,
        info_path: if mode == LockMode::Exclusive {
            Some(info_path)
        } else {
            None
        },
    })
}

fn write_owner_atomic(path: &Path, bytes: &[u8]) {
    let _ = fs::write(path, bytes);
}

fn read_owner(path: &Path) -> Option<LockOwner> {
    if !path.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_and_shared_flash_locks_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        let shared_a = acquire_flash_lock(root, LockMode::Shared).unwrap();
        let shared_b = acquire_flash_lock(root, LockMode::Shared).unwrap();
        assert!(acquire_flash_lock(root, LockMode::Exclusive).is_err());
        drop(shared_a);
        drop(shared_b);

        let exclusive = acquire_flash_lock(root, LockMode::Exclusive).unwrap();
        assert!(matches!(
            acquire_flash_lock(root, LockMode::Exclusive),
            Err(CoreError::Busy(_))
        ));
        assert!(matches!(
            acquire_flash_lock(root, LockMode::Shared),
            Err(CoreError::Busy(_))
        ));
        assert!(matches!(
            acquire_prepare_locks(root),
            Err(CoreError::Busy(_))
        ));
        drop(exclusive);

        let locks = acquire_prepare_locks(root).unwrap();
        assert!(acquire_prepare_locks(root).is_err());
        assert!(acquire_flash_lock(root, LockMode::Exclusive).is_err());
        drop(locks);
        assert!(acquire_flash_lock(root, LockMode::Exclusive).is_ok());
    }

    #[test]
    fn staging_lock_blocks_prepare_cleanup_and_other_staging() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        let staging = acquire_staging_lock(root).unwrap();
        assert!(acquire_staging_lock(root).is_err());
        assert!(matches!(
            acquire_prepare_locks(root),
            Err(CoreError::Busy(_))
        ));
        drop(staging);

        let locks = acquire_prepare_locks(root).unwrap();
        assert!(acquire_staging_lock(root).is_err());
        drop(locks);
        assert!(acquire_staging_lock(root).is_ok());
    }
}
