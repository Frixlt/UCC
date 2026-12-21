// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardened, symlink-safe I/O helpers for `migrate_v1_to_v2`.

use crate::migrate_v1_to_v2::MigrationError;
use crate::persistence::create_dir_all_no_reparse;
#[cfg(not(unix))]
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// RAII lockfile guard preventing concurrent migrations or rollbacks in the same directory.
pub(crate) struct MigrationLock {
    #[cfg(unix)]
    _flock: nix::fcntl::Flock<File>,
    #[cfg(not(unix))]
    lock_path: PathBuf,
}

impl MigrationLock {
    pub(crate) fn acquire(backup_dir: &Path) -> Result<Self, MigrationError> {
        create_dir_all_no_reparse(backup_dir, 0o700)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        let lock_path = backup_dir.join(".ucc-migration.lock");
        #[cfg(unix)]
        {
            use nix::fcntl::{openat, Flock, FlockArg, OFlag};
            use nix::sys::stat::Mode;
            use std::os::fd::AsFd;
            let dir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
                .map_err(|e| MigrationError::Config(e.to_string()))?;
            let fd = openat(
                dir.as_fd(),
                ".ucc-migration.lock",
                OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map_err(|e| MigrationError::Io {
                path: lock_path.clone(),
                source: std::io::Error::from_raw_os_error(e as i32),
            })?;
            let file = File::from(fd);
            let flock = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
                MigrationError::Io {
                    path: lock_path.clone(),
                    source: std::io::Error::from_raw_os_error(e as i32),
                }
            })?;
            Ok(Self { _flock: flock })
        }
        #[cfg(not(unix))]
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
                .map_err(|source| MigrationError::Io {
                    path: lock_path.clone(),
                    source,
                })?;
            writeln!(file, "{}", std::process::id()).map_err(|source| MigrationError::Io {
                path: lock_path.clone(),
                source,
            })?;
            file.sync_all().map_err(|source| MigrationError::Io {
                path: lock_path.clone(),
                source,
            })?;
            Ok(Self { lock_path })
        }
    }
}

#[cfg(not(unix))]
impl Drop for MigrationLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Appends a single audit line to `log_path` using `0o700` parent dirs, `O_NOFOLLOW`,
/// `0o600` file permissions, and `fsync` on both file and parent directory.
pub(crate) fn append_log(log_path: &Path, line: &str) -> Result<(), MigrationError> {
    let parent = log_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        create_dir_all_no_reparse(parent, 0o700)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
    }
    #[cfg(unix)]
    {
        use nix::fcntl::{openat, OFlag};
        use nix::sys::stat::Mode;
        use nix::unistd::fsync;
        use std::os::fd::AsFd;
        let file_name = log_path.file_name().ok_or_else(|| MigrationError::Io {
            path: log_path.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty log filename"),
        })?;
        let dir = crate::persistence::unix_io::open_dir_nofollow(parent)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        let fd = openat(
            dir.as_fd(),
            file_name,
            OFlag::O_WRONLY
                | OFlag::O_CREAT
                | OFlag::O_APPEND
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| MigrationError::Io {
            path: log_path.to_path_buf(),
            source: std::io::Error::from_raw_os_error(e as i32),
        })?;
        let mut f = File::from(fd);
        writeln!(f, "{line}").map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
        f.sync_all().map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
        fsync(dir.as_fd()).map_err(|e| MigrationError::Io {
            path: parent.to_path_buf(),
            source: std::io::Error::from_raw_os_error(e as i32),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|source| MigrationError::Io {
                path: log_path.to_path_buf(),
                source,
            })?;
        writeln!(f, "{line}").map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
        f.sync_all().map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })
    }
}

/// Writes a backup file without overwriting any existing backup (`O_CREAT | O_EXCL | O_NOFOLLOW`).
pub(crate) fn write_unique_backup_nofollow(
    backup_dir: &Path,
    prefix: &str,
    stamp: &str,
    suffix: &str,
    bytes: &[u8],
) -> Result<PathBuf, MigrationError> {
    create_dir_all_no_reparse(backup_dir, 0o700)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    for attempt in 0u32..64 {
        let name = if attempt == 0 {
            format!("{prefix}{stamp}{suffix}")
        } else {
            format!("{prefix}{stamp}-{attempt}{suffix}")
        };
        let candidate = backup_dir.join(&name);
        #[cfg(unix)]
        {
            use nix::errno::Errno;
            use nix::fcntl::{openat, OFlag};
            use nix::sys::stat::Mode;
            use nix::unistd::fsync;
            use std::os::fd::AsFd;
            let dir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
                .map_err(|e| MigrationError::Config(e.to_string()))?;
            match openat(
                dir.as_fd(),
                name.as_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => {
                    let mut f = File::from(fd);
                    f.write_all(bytes).map_err(|source| MigrationError::Io {
                        path: candidate.clone(),
                        source,
                    })?;
                    f.sync_all().map_err(|source| MigrationError::Io {
                        path: candidate.clone(),
                        source,
                    })?;
                    fsync(dir.as_fd()).map_err(|e| MigrationError::Io {
                        path: backup_dir.to_path_buf(),
                        source: std::io::Error::from_raw_os_error(e as i32),
                    })?;
                    return Ok(candidate);
                }
                Err(Errno::EEXIST) => continue,
                Err(e) => {
                    return Err(MigrationError::Io {
                        path: candidate,
                        source: std::io::Error::from_raw_os_error(e as i32),
                    });
                }
            }
        }
        #[cfg(not(unix))]
        {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut f) => {
                    f.write_all(bytes).map_err(|source| MigrationError::Io {
                        path: candidate.clone(),
                        source,
                    })?;
                    f.sync_all().map_err(|source| MigrationError::Io {
                        path: candidate.clone(),
                        source,
                    })?;
                    return Ok(candidate);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(MigrationError::Io {
                        path: candidate,
                        source,
                    });
                }
            }
        }
    }
    Err(MigrationError::Io {
        path: backup_dir.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exhausted unique backup filename attempts",
        ),
    })
}

/// Lists matching backup files in `backup_dir` using pinned `open_dir_nofollow()` on Unix.
pub(crate) fn list_backups_nofollow(
    backup_dir: &Path,
    prefix: &str,
    suffix: &str,
) -> Result<Vec<PathBuf>, MigrationError> {
    let mut backups = Vec::new();
    #[cfg(unix)]
    {
        let mut dir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        for entry in dir.iter() {
            let entry = entry.map_err(|e| MigrationError::Io {
                path: backup_dir.to_path_buf(),
                source: std::io::Error::from_raw_os_error(e as i32),
            })?;
            if let Ok(name) = entry.file_name().to_str() {
                if name.starts_with(prefix) && name.ends_with(suffix) {
                    backups.push(backup_dir.join(name));
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        for entry in fs::read_dir(backup_dir).map_err(|source| MigrationError::Io {
            path: backup_dir.to_path_buf(),
            source,
        })? {
            if let Ok(d) = entry {
                let p = d.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
                {
                    backups.push(p);
                }
            }
        }
    }
    backups.sort();
    Ok(backups)
}
