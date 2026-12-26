// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardened, symlink-safe I/O helpers for `migrate_v1_to_v2`.

use crate::migrate_v1_to_v2::MigrationError;
use crate::persistence::create_dir_all_no_reparse;
#[cfg(not(unix))]
use crate::persistence::{is_reparse_point_or_symlink, verify_ancestors_no_reparse};
#[cfg(not(unix))]
use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

/// RAII lockfile guard preventing concurrent migrations, rollbacks, or settings writes
/// across processes.
pub(crate) struct MigrationLock {
    #[cfg(unix)]
    _settings_lock: Option<crate::persistence::unix_io::SettingsDirLock>,
    #[cfg(unix)]
    _flocks: Vec<nix::fcntl::Flock<File>>,
    #[cfg(not(unix))]
    _files: Vec<File>,
}

#[cfg(not(unix))]
fn check_dir_and_target_no_reparse(parent: &Path, target: &Path) -> Result<(), MigrationError> {
    verify_ancestors_no_reparse(parent).map_err(|e| MigrationError::Config(e.to_string()))?;
    let pmeta = fs::symlink_metadata(parent).map_err(|source| MigrationError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    if is_reparse_point_or_symlink(&pmeta) || !pmeta.is_dir() {
        return Err(MigrationError::Config(format!(
            "refusing symlink/reparse-point or non-directory parent {}",
            parent.display()
        )));
    }
    match fs::symlink_metadata(target) {
        Ok(meta) if is_reparse_point_or_symlink(&meta) || !meta.file_type().is_file() => {
            Err(MigrationError::Config(format!(
                "refusing symlink/reparse-point or non-regular file {}",
                target.display()
            )))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(MigrationError::Io {
            path: target.to_path_buf(),
            source,
        }),
    }
}

#[cfg(not(unix))]
fn verify_open_file_regular(file: &File, path: &Path) -> Result<(), MigrationError> {
    let meta = file.metadata().map_err(|source| MigrationError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if is_reparse_point_or_symlink(&meta) || !meta.is_file() {
        return Err(MigrationError::Config(format!(
            "refusing symlink/reparse-point or non-regular file {}",
            path.display()
        )));
    }
    Ok(())
}

impl MigrationLock {
    #[allow(dead_code)]
    pub(crate) fn acquire(backup_dir: &Path) -> Result<Self, MigrationError> {
        Self::acquire_for_dirs(backup_dir, backup_dir)
    }

    /// Acquires locks on `settings_path.parent()` (shared `.ucc-settings.lock` + `.ucc-migration.lock`)
    /// and on `backup_dir` (`.ucc-migration.lock`) when distinct.
    pub(crate) fn acquire_for(
        settings_path: &Path,
        backup_dir: &Path,
    ) -> Result<Self, MigrationError> {
        let settings_dir = settings_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::acquire_for_dirs(settings_dir, backup_dir)
    }

    fn acquire_for_dirs(settings_dir: &Path, backup_dir: &Path) -> Result<Self, MigrationError> {
        create_dir_all_no_reparse(settings_dir, 0o700)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        if backup_dir != settings_dir {
            create_dir_all_no_reparse(backup_dir, 0o700)
                .map_err(|e| MigrationError::Config(e.to_string()))?;
        }
        #[cfg(unix)]
        {
            use nix::fcntl::{openat, Flock, FlockArg, OFlag};
            use nix::sys::stat::Mode;
            use std::os::fd::AsFd;
            let sdir = crate::persistence::unix_io::open_dir_nofollow(settings_dir)
                .map_err(|e| MigrationError::Config(e.to_string()))?;
            let settings_lock =
                crate::persistence::unix_io::lock_settings_dir(sdir.as_fd(), settings_dir)
                    .map_err(|e| MigrationError::Config(e.to_string()))?;
            let mut flocks = Vec::new();
            let lock_one =
                |dir_path: &Path, dir: &nix::dir::Dir| -> Result<Flock<File>, MigrationError> {
                    let lock_path = dir_path.join(".ucc-migration.lock");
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
                    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
                        MigrationError::Io {
                            path: lock_path,
                            source: std::io::Error::from_raw_os_error(e as i32),
                        }
                    })
                };
            flocks.push(lock_one(settings_dir, &sdir)?);
            if backup_dir != settings_dir {
                let bdir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
                    .map_err(|e| MigrationError::Config(e.to_string()))?;
                flocks.push(lock_one(backup_dir, &bdir)?);
            }
            Ok(Self {
                _settings_lock: Some(settings_lock),
                _flocks: flocks,
            })
        }
        #[cfg(not(unix))]
        {
            let lock_one = |dir_path: &Path, name: &str| -> Result<File, MigrationError> {
                let lock_path = dir_path.join(name);
                check_dir_and_target_no_reparse(dir_path, &lock_path)?;
                let mut opts = fs::OpenOptions::new();
                opts.read(true).write(true).create(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    opts.custom_flags(crate::persistence::FILE_FLAG_OPEN_REPARSE_POINT);
                }
                #[allow(clippy::disallowed_methods)]
                // reparse-checked + FILE_FLAG_OPEN_REPARSE_POINT lock file
                let file = opts.open(&lock_path).map_err(|source| MigrationError::Io {
                    path: lock_path.clone(),
                    source,
                })?;
                verify_open_file_regular(&file, &lock_path)?;
                file.try_lock().map_err(|e| MigrationError::Io {
                    path: lock_path,
                    source: match e {
                        fs::TryLockError::WouldBlock => std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "migration lock held",
                        ),
                        fs::TryLockError::Error(io) => io,
                    },
                })?;
                Ok(file)
            };
            let mut files = vec![
                lock_one(settings_dir, ".ucc-settings.lock")?,
                lock_one(settings_dir, ".ucc-migration.lock")?,
            ];
            if backup_dir != settings_dir {
                files.push(lock_one(backup_dir, ".ucc-migration.lock")?);
            }
            Ok(Self { _files: files })
        }
    }
}

/// Appends a single audit line to `log_path` using `0o700` parent dirs, `O_NOFOLLOW`,
/// and `0o600` file permissions. On Unix it `fsync`s both the file and parent directory;
/// on non-Unix platforms it relies on `f.sync_all()` (Windows lacks portable dir `fsync`).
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
        check_dir_and_target_no_reparse(parent, log_path)?;
        let mut opts = fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            opts.custom_flags(crate::persistence::FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[allow(clippy::disallowed_methods)]
        // reparse-checked + FILE_FLAG_OPEN_REPARSE_POINT log append
        let mut f = opts.open(log_path).map_err(|source| MigrationError::Io {
            path: log_path.to_path_buf(),
            source,
        })?;
        verify_open_file_regular(&f, log_path)?;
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

/// Atomically writes a backup file without overwriting any existing backup:
/// stages into a hidden temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`), calls `sync_all`,
/// publishes via atomic `linkat` (EEXIST-safe, never clobbers existing backups), always
/// unlinks the temp file on error or after publish, and `fsync`s the parent directory.
pub(crate) fn write_unique_backup_nofollow(
    backup_dir: &Path,
    prefix: &str,
    stamp: &str,
    suffix: &str,
    bytes: &[u8],
) -> Result<PathBuf, MigrationError> {
    create_dir_all_no_reparse(backup_dir, 0o700)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    #[cfg(unix)]
    let dir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
        .map_err(|e| MigrationError::Config(e.to_string()))?;
    let (pid, seq, nanos) = crate::persistence::next_temp_id();
    let tmp_name = format!(".{prefix}tmp.{pid}.{seq}.{nanos}");
    let tmp_path = backup_dir.join(&tmp_name);
    #[cfg(unix)]
    {
        use nix::errno::Errno;
        use nix::fcntl::{openat, OFlag};
        use nix::sys::stat::Mode;
        use nix::unistd::{fsync, linkat, unlinkat, LinkatFlags, UnlinkatFlags};
        use std::os::fd::AsFd;

        struct TmpUnlinkGuard<'a> {
            dir_fd: std::os::fd::BorrowedFd<'a>,
            name: &'a str,
        }
        impl Drop for TmpUnlinkGuard<'_> {
            fn drop(&mut self) {
                let _ = unlinkat(self.dir_fd, self.name, UnlinkatFlags::NoRemoveDir);
            }
        }

        let fd = openat(
            dir.as_fd(),
            tmp_name.as_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| MigrationError::Io {
            path: tmp_path.clone(),
            source: std::io::Error::from_raw_os_error(e as i32),
        })?;
        let _tmp_guard = TmpUnlinkGuard {
            dir_fd: dir.as_fd(),
            name: &tmp_name,
        };
        let mut f = File::from(fd);
        f.write_all(bytes).map_err(|source| MigrationError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.sync_all().map_err(|source| MigrationError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        drop(f);

        for attempt in 0u32..1024 {
            let name = if attempt == 0 {
                format!("{prefix}{stamp}{suffix}")
            } else {
                format!("{prefix}{stamp}-{attempt}{suffix}")
            };
            let candidate = backup_dir.join(&name);
            match linkat(
                dir.as_fd(),
                tmp_name.as_str(),
                dir.as_fd(),
                name.as_str(),
                LinkatFlags::empty(),
            ) {
                Ok(()) => {
                    drop(_tmp_guard);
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
    }
    #[cfg(not(unix))]
    {
        struct TmpRemoveGuard<'a>(&'a Path);
        impl Drop for TmpRemoveGuard<'_> {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0);
            }
        }
        check_dir_and_target_no_reparse(backup_dir, &tmp_path)?;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            opts.custom_flags(crate::persistence::FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[allow(clippy::disallowed_methods)]
        // create_new + reparse-checked + FILE_FLAG_OPEN_REPARSE_POINT backup tmp
        let mut f = opts.open(&tmp_path).map_err(|source| MigrationError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        let _tmp_guard = TmpRemoveGuard(&tmp_path);
        f.write_all(bytes).map_err(|source| MigrationError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.sync_all().map_err(|source| MigrationError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        drop(f);

        for attempt in 0u32..1024 {
            let name = if attempt == 0 {
                format!("{prefix}{stamp}{suffix}")
            } else {
                format!("{prefix}{stamp}-{attempt}{suffix}")
            };
            let candidate = backup_dir.join(&name);
            check_dir_and_target_no_reparse(backup_dir, &candidate)?;
            match fs::hard_link(&tmp_path, &candidate) {
                Ok(()) => return Ok(candidate),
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
        use nix::fcntl::AtFlags;
        use nix::sys::stat::{fstatat, SFlag};
        use std::os::fd::AsFd;
        let mut dir = crate::persistence::unix_io::open_dir_nofollow(backup_dir)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        let mut names = Vec::new();
        for entry in dir.iter() {
            let entry = entry.map_err(|e| MigrationError::Io {
                path: backup_dir.to_path_buf(),
                source: std::io::Error::from_raw_os_error(e as i32),
            })?;
            if let Ok(name) = entry.file_name().to_str() {
                if name.starts_with(prefix) && name.ends_with(suffix) {
                    names.push(name.to_owned());
                }
            }
        }
        for name in names {
            let st = match fstatat(dir.as_fd(), name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(st) => st,
                Err(nix::errno::Errno::ENOENT) => continue,
                Err(e) => {
                    return Err(MigrationError::Io {
                        path: backup_dir.join(&name),
                        source: std::io::Error::from_raw_os_error(e as i32),
                    });
                }
            };
            if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG {
                backups.push(backup_dir.join(name));
            }
        }
    }
    #[cfg(not(unix))]
    {
        verify_ancestors_no_reparse(backup_dir)
            .map_err(|e| MigrationError::Config(e.to_string()))?;
        let dmeta = fs::symlink_metadata(backup_dir).map_err(|source| MigrationError::Io {
            path: backup_dir.to_path_buf(),
            source,
        })?;
        if is_reparse_point_or_symlink(&dmeta) || !dmeta.is_dir() {
            return Err(MigrationError::Config(format!(
                "refusing symlink/reparse-point or non-directory {}",
                backup_dir.display()
            )));
        }
        for entry in fs::read_dir(backup_dir).map_err(|source| MigrationError::Io {
            path: backup_dir.to_path_buf(),
            source,
        })? {
            let d = entry.map_err(|source| MigrationError::Io {
                path: backup_dir.to_path_buf(),
                source,
            })?;
            let p = d.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
            {
                let meta = fs::symlink_metadata(&p).map_err(|source| MigrationError::Io {
                    path: p.clone(),
                    source,
                })?;
                if !is_reparse_point_or_symlink(&meta) && meta.is_file() {
                    backups.push(p);
                }
            }
        }
    }
    backups.sort_by(|a, b| {
        backup_sort_key(a, prefix, suffix)
            .cmp(&backup_sort_key(b, prefix, suffix))
            .then_with(|| a.cmp(b))
    });
    Ok(backups)
}

fn backup_sort_key<'a>(path: &'a Path, prefix: &str, suffix: &str) -> (&'a str, u32) {
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(prefix))
        .and_then(|n| n.strip_suffix(suffix))
        .unwrap_or("");
    if let Some((ts, num)) = stem.rsplit_once('-') {
        if let Ok(attempt) = num.parse::<u32>() {
            return (ts, attempt);
        }
    }
    (stem, 0)
}

pub(crate) fn load_v1_json(
    path: &Path,
) -> Result<Option<(Vec<u8>, String, serde_json::Value)>, MigrationError> {
    let (bytes, _) = match crate::persistence::read_bounded_nofollow_with_limit(
        path,
        crate::persistence::MAX_CONFIG_FILE_BYTES,
    ) {
        Ok(res) => res,
        Err(crate::error::ConfigError::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(e) => return Err(MigrationError::Config(e.to_string())),
    };
    let raw =
        String::from_utf8(bytes.clone()).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    crate::migrate_v1_to_v2_helpers::check_depth(&raw)?;
    let val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| MigrationError::InvalidJson(e.to_string()))?;
    Ok(Some((bytes, raw, val)))
}

pub(crate) fn format_utc_stamp(now: std::time::SystemTime) -> String {
    let dur = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let y = yoe as i64 + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}_{:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        dur.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_backups_orders_same_millisecond_attempts_numerically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prefix = "settings.v1.backup-";
        let stamp = "20261221T120000_000Z";
        let suffix = ".json";
        let mut expected = Vec::new();
        for i in 0u32..=10 {
            let path = write_unique_backup_nofollow(
                dir.path(),
                prefix,
                stamp,
                suffix,
                format!("attempt-{i}").as_bytes(),
            )
            .expect("write unique backup");
            expected.push(path);
        }
        let listed = list_backups_nofollow(dir.path(), prefix, suffix).expect("list backups");
        assert_eq!(listed, expected);
        assert!(listed
            .last()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("20261221T120000_000Z-10.json")));
    }
}
