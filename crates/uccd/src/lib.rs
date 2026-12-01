// SPDX-License-Identifier: GPL-3.0-or-later

//! Library components of `uccd`: real hardware backend, orchestrator runtime, lid/wakeup policy,
//! volatile sleep-state persistence, PID lock management, and Windows Service Control Manager
//! lifecycle wrapper.

#![cfg_attr(not(windows), forbid(unsafe_code))]

pub mod backend;
pub mod lid;
pub mod orchestrator;
pub mod sleep_state;
pub mod windows_service;

pub use backend::{
    build_default_custom_fan_catalog, has_ite_sysfs_leds, lighting_transport_kind_for,
    parse_platform_backend_choice, resolve_platform_backend_choice, select_lighting_transport,
    select_lighting_transport_with_platform, select_platform_backend,
    select_platform_backend_with_openers, DbusSignalEvent, LightingTransportKind, LiveUccdBackend,
    UccdDependencies, ENV_PLATFORM_BACKEND,
};
pub use lid::{
    apply_wakeup_policy, is_allowed_wakeup_device, parse_lid_policy_from_json, LidAction,
    LidController, LidPolicyConfig, LidSourceAction, LidSourcePolicy, WakeupApplyResult,
    WakeupPolicy, DEFAULT_AC_UNPLUG_DEBOUNCE,
};
pub use orchestrator::DaemonRuntime;
pub use sleep_state::{
    prepare_sleep, prepare_sleep_with_ec_handoff, resolve_systemctl_bin, resume_sleep,
    SleepOperations, SleepState, SleepStateStore, DEFAULT_SLEEP_STATE_PATH,
};
#[cfg(windows)]
pub use windows_service::{run_windows_service, Win32ServiceStatusReporter};
pub use windows_service::{
    MockServiceStatusReporter, PowerEventKind, ServiceControl, ServiceError, ServiceLifecycle,
    ServiceState, ServiceStatusReport, ServiceStatusReporter, WindowsServiceConfig,
    DEFAULT_SHUTDOWN_HINT_MS, DEFAULT_STARTUP_HINT_MS, SERVICE_ACCEPT_POWEREVENT,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, WINDOWS_SERVICE_DISPLAY_NAME,
    WINDOWS_SERVICE_NAME,
};

#[cfg(unix)]
mod pid_lock_unix {
    use nix::fcntl::{openat, AtFlags, Flock, FlockArg, OFlag};
    use nix::libc;
    use nix::sys::stat::{fchmod, fstat, fstatat, Mode};
    use nix::unistd::{close, geteuid, unlinkat, UnlinkatFlags};
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    /// Exclusive advisory-locked PID file that verifies `(dev, ino)` via directory FD before
    /// unlinking on drop so a replaced lockfile belonging to another daemon instance is never removed.
    pub struct PidLock {
        lock: Option<Flock<File>>,
        dir_file: File,
        file_name: OsString,
        dev: u64,
        ino: u64,
    }

    impl PidLock {
        pub fn acquire(path: &Path) -> Result<Self, String> {
            const MAX_ATTEMPTS: usize = 5;
            let current_uid = geteuid().as_raw();
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let file_name = path
                .file_name()
                .ok_or_else(|| format!("Invalid PID file path {}", path.display()))?
                .to_os_string();
            let dir_file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(parent)
                .map_err(|e| {
                    format!(
                        "Failed to open PID parent directory {}: {e}",
                        parent.display()
                    )
                })?;

            for _ in 0..MAX_ATTEMPTS {
                let raw_fd = openat(
                    Some(dir_file.as_raw_fd()),
                    file_name.as_os_str(),
                    OFlag::O_RDWR
                        | OFlag::O_CREAT
                        | OFlag::O_NOFOLLOW
                        | OFlag::O_CLOEXEC
                        | OFlag::O_NONBLOCK,
                    Mode::from_bits_truncate(0o600),
                )
                .map_err(|e| {
                    if e == nix::errno::Errno::ELOOP {
                        format!("PID file {} is a symlink", path.display())
                    } else {
                        format!("Failed to open/create PID file {}: {e}", path.display())
                    }
                })?;
                let mut st = match fstat(raw_fd) {
                    Ok(st) => st,
                    Err(e) => {
                        let _ = close(raw_fd);
                        return Err(format!("Failed to stat PID file {}: {e}", path.display()));
                    }
                };
                if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != current_uid {
                    let _ = close(raw_fd);
                    return Err(format!(
                        "PID file {} is not a regular file owned by current UID",
                        path.display()
                    ));
                }
                if (st.st_mode & 0o077) != 0 {
                    if let Err(e) = fchmod(raw_fd, Mode::from_bits_truncate(0o600)) {
                        let _ = close(raw_fd);
                        return Err(format!(
                            "Failed to restrict permissions on PID file {}: {e}",
                            path.display()
                        ));
                    }
                    st = match fstat(raw_fd) {
                        Ok(st) => st,
                        Err(e) => {
                            let _ = close(raw_fd);
                            return Err(format!("Failed to stat PID file {}: {e}", path.display()));
                        }
                    };
                    if (st.st_mode & 0o077) != 0 {
                        let _ = close(raw_fd);
                        return Err(format!(
                            "PID file {} has unsafe permissions",
                            path.display()
                        ));
                    }
                }
                let open_res = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(format!("/proc/self/fd/{raw_fd}"));
                let _ = close(raw_fd);
                let file = open_res.map_err(|e| {
                    format!("Failed to open/create PID file {}: {e}", path.display())
                })?;

                let mut file_for_lock = file;
                let locked = loop {
                    match Flock::lock(file_for_lock, FlockArg::LockExclusiveNonblock) {
                        Ok(guard) => break guard,
                        Err((unlocked_file, nix::errno::Errno::EINTR)) => {
                            file_for_lock = unlocked_file;
                            continue;
                        }
                        Err((unlocked_file, nix::errno::Errno::EWOULDBLOCK)) => {
                            let mut existing_pid = String::new();
                            let _ = unlocked_file.take(64).read_to_string(&mut existing_pid);
                            return Err(format!(
                                "Daemon is already running with PID {}",
                                existing_pid.trim()
                            ));
                        }
                        Err((_, errno)) => {
                            return Err(format!(
                                "Failed to lock PID file {}: {errno}",
                                path.display()
                            ));
                        }
                    }
                };

                match fstatat(
                    Some(dir_file.as_raw_fd()),
                    file_name.as_os_str(),
                    AtFlags::AT_SYMLINK_NOFOLLOW,
                ) {
                    Ok(dir_st)
                        if (dir_st.st_mode & libc::S_IFMT) == libc::S_IFREG
                            && dir_st.st_dev == st.st_dev
                            && dir_st.st_ino == st.st_ino =>
                    {
                        let mut pid_lock = Self {
                            lock: Some(locked),
                            dir_file,
                            file_name,
                            dev: st.st_dev,
                            ino: st.st_ino,
                        };
                        pid_lock.write_pid()?;
                        return Ok(pid_lock);
                    }
                    Ok(dir_st) if (dir_st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                        let _ = locked.unlock();
                        return Err(format!("PID file {} is a symlink", path.display()));
                    }
                    _ => {
                        let _ = locked.unlock();
                        continue;
                    }
                }
            }
            Err(format!(
                "Failed to acquire stable PID lock on {} after {} attempts",
                path.display(),
                MAX_ATTEMPTS
            ))
        }

        fn write_pid(&mut self) -> Result<(), String> {
            let file = self
                .lock
                .as_deref_mut()
                .ok_or_else(|| "PID lock file handle missing".to_string())?;
            file.set_len(0)
                .map_err(|e| format!("Failed to truncate PID file: {e}"))?;
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("Failed to seek PID file: {e}"))?;
            let pid_str = format!("{}\n", std::process::id());
            file.write_all(pid_str.as_bytes())
                .map_err(|e| format!("Failed to write PID to file: {e}"))?;
            let _ = file.flush();
            Ok(())
        }
    }

    impl Drop for PidLock {
        fn drop(&mut self) {
            let dir_fd = self.dir_file.as_raw_fd();
            if let Ok(st) = fstatat(
                Some(dir_fd),
                self.file_name.as_os_str(),
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                if (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                    && st.st_dev == self.dev
                    && st.st_ino == self.ino
                {
                    let _ = unlinkat(
                        Some(dir_fd),
                        self.file_name.as_os_str(),
                        UnlinkatFlags::NoRemoveDir,
                    );
                }
            }
            if let Some(lock) = self.lock.take() {
                let _ = lock.unlock();
            }
        }
    }
}

#[cfg(unix)]
pub use pid_lock_unix::PidLock;
