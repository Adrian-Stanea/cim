// Copyright (c) 2026 Analog Devices, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
//
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! OS-advisory locking for shared mirror environment creation.
//!
//! The lock file is kept in the operating system's temporary directory and named from a
//! digest of the environment path. The file remains after use, but the kernel releases
//! its advisory lock when the RAII guard is dropped.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

/// How long to wait for a live lock to be released before giving up.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// RAII guard for the advisory lock protecting a shared mirror environment.
pub(crate) struct MirrorLock {
    file: File,
}

impl MirrorLock {
    /// Acquire the lock for `mirror_venv_path`, waiting for a bounded amount of time.
    pub(crate) fn acquire(mirror_venv_path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        Self::acquire_in(mirror_venv_path, &std::env::temp_dir(), ACQUIRE_TIMEOUT)
    }

    /// Acquire a lock for the directory entry itself rather than its resolved
    /// symlink target. Use this for workspace-side `.venv` publication.
    pub(crate) fn acquire_entry(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        Self::acquire_entry_in(path, &std::env::temp_dir(), ACQUIRE_TIMEOUT)
    }

    fn acquire_in(
        mirror_venv_path: &Path,
        lock_dir: &Path,
        timeout: Duration,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let lock_path = lock_path_for_in(mirror_venv_path, lock_dir);
        Self::acquire_lock_path(lock_path, timeout)
    }

    fn acquire_entry_in(
        path: &Path,
        lock_dir: &Path,
        timeout: Duration,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let lock_path = lock_entry_path_for_in(path, lock_dir);
        Self::acquire_lock_path(lock_path, timeout)
    }

    fn acquire_lock_path(
        lock_path: PathBuf,
        timeout: Duration,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let lock_dir = lock_path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(lock_dir).map_err(|error| {
            format!(
                "Failed to create lock directory {}: {}",
                lock_dir.display(),
                error
            )
        })?;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| {
                format!(
                    "Failed to open lock file {}: {}",
                    lock_path.display(),
                    error
                )
            })?;
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);

        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self { file });
                }
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(format!(
                            "Timed out waiting for another cim process to finish updating the \
                             shared virtual environment (lock file: {})",
                            lock_path.display()
                        )
                        .into());
                    }
                    std::thread::sleep(std::cmp::min(POLL_INTERVAL, deadline - now));
                }
                Err(TryLockError::Error(error)) => {
                    return Err(format!(
                        "Failed to acquire lock file {}: {}",
                        lock_path.display(),
                        error
                    )
                    .into());
                }
            }
        }
    }
}

impl Drop for MirrorLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
fn lock_path_for(mirror_venv_path: &Path) -> PathBuf {
    lock_path_for_in(mirror_venv_path, &std::env::temp_dir())
}

fn lock_path_for_in(mirror_venv_path: &Path, lock_dir: &Path) -> PathBuf {
    let canonical = canonical_lock_path(mirror_venv_path);
    let identity = crate::python_env::environment_path_identity(&canonical);
    lock_dir.join(format!("cim-python-environment-{identity}.lock"))
}

fn lock_entry_path_for_in(path: &Path, lock_dir: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let name = absolute
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("."));
    let parent = absolute.parent().unwrap_or_else(|| Path::new("."));
    let entry_path = normalize_case(canonical_lock_path(parent).join(name));
    let identity = crate::python_env::environment_path_identity(&entry_path);
    lock_dir.join(format!("cim-python-environment-entry-{identity}.lock"))
}

fn canonical_lock_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return normalize_case(canonical);
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let mut resolved = canonical;
            for component in suffix.iter().rev() {
                resolved.push(component);
            }
            return normalize_case(resolved);
        }
        let Some(name) = ancestor.file_name() else {
            return normalize_case(normalize_path(&absolute));
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return normalize_case(normalize_path(&absolute));
        };
        ancestor = parent;
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn normalize_case(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_lowercase().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn local_temp_dir() -> TempDir {
        TempDir::new_in(env!("CARGO_MANIFEST_DIR")).expect("test directory should be created")
    }

    #[test]
    fn acquire_holds_and_releases_os_lock() {
        let temp_dir = local_temp_dir();
        let venv_path = temp_dir.path().join(".venv");
        let lock_path = lock_path_for_in(&venv_path, temp_dir.path());

        {
            let _first =
                MirrorLock::acquire_in(&venv_path, temp_dir.path(), Duration::from_millis(50))
                    .expect("first lock should be acquired");
            assert!(lock_path.exists());

            let second =
                MirrorLock::acquire_in(&venv_path, temp_dir.path(), Duration::from_millis(25));
            assert!(second.is_err(), "lock contention should time out");
        }

        MirrorLock::acquire_in(&venv_path, temp_dir.path(), Duration::from_millis(50))
            .expect("lock should be available after the guard is dropped");
    }

    #[test]
    fn lock_file_path_is_temporary_and_does_not_expose_environment_path() {
        let temp_dir = local_temp_dir();
        let first_path = temp_dir.path().join("private/workspace-one/.venv");
        let second_path = temp_dir.path().join("private/workspace-two/.venv");
        let first_lock = lock_path_for_in(&first_path, temp_dir.path());
        let second_lock = lock_path_for_in(&second_path, temp_dir.path());

        assert_eq!(first_lock.parent(), Some(temp_dir.path()));
        assert_ne!(first_lock, second_lock);
        assert!(!first_lock.to_string_lossy().contains("workspace-one"));
        assert!(!first_lock.to_string_lossy().contains("/.venv"));
    }

    #[test]
    fn lock_file_is_named_from_path_identity() {
        let path = Path::new("workspace/.venv");
        let expected = format!(
            "cim-python-environment-{}.lock",
            crate::python_env::environment_path_identity(&canonical_lock_path(path))
        );

        assert_eq!(
            lock_path_for(path)
                .file_name()
                .expect("lock name should exist"),
            std::ffi::OsStr::new(&expected)
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_direct_paths_share_lock_identity() {
        let temp_dir = local_temp_dir();
        let actual = temp_dir.path().join("actual");
        let alias = temp_dir.path().join("alias");
        std::fs::create_dir(&actual).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();

        assert_eq!(
            lock_path_for_in(&actual.join(".venv"), temp_dir.path()),
            lock_path_for_in(&alias.join(".venv"), temp_dir.path())
        );
    }

    #[test]
    fn lexical_aliases_share_lock_identity() {
        let temp_dir = local_temp_dir();

        assert_eq!(
            lock_path_for_in(&temp_dir.path().join("one/../.venv"), temp_dir.path()),
            lock_path_for_in(&temp_dir.path().join(".venv"), temp_dir.path())
        );
    }
}
