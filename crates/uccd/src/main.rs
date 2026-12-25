// SPDX-License-Identifier: GPL-3.0-or-later

//! UCC Daemon (uccd) entry point.
//!
//! Provides D-Bus object server for com.uniwill.uccd / de.uniwill.uccd with Polkit authentication,
//! hardware controllers, and power/thermal profile management.

#![cfg_attr(not(any(windows, target_os = "linux")), forbid(unsafe_code))]
#![cfg_attr(target_os = "linux", deny(unsafe_code))]

#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::fcntl::{Flock, FlockArg};
#[cfg(unix)]
use nix::libc;
#[cfg(unix)]
use nix::sys::signal::{kill, Signal};
#[cfg(unix)]
use nix::sys::stat::fstat;
#[cfg(unix)]
use nix::unistd::{access, geteuid, AccessFlags, Pid};
#[cfg(unix)]
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(any(unix, windows))]
use std::sync::Arc;
#[cfg(any(unix, windows))]
use std::time::Duration;
use tracing::info;
#[cfg(any(unix, windows))]
use tracing::{error, warn};
use tracing_subscriber::EnvFilter;
#[cfg(unix)]
use ucc_dbus::PolkitAuthorizer;
#[cfg(unix)]
use ucc_hardware::traits::Clock;
#[cfg(any(unix, windows))]
use uccd::LiveUccdBackend;
#[cfg(unix)]
use uccd::{DaemonRuntime, PidLock};

const DAEMON_NAME: &str = "uccd";
#[cfg(unix)]
const RUNTIME_PID_DIR: &str = "/run/ucc";
#[cfg(unix)]
const RUNTIME_PID_FILE: &str = "/run/ucc/uccd.pid";
#[cfg(unix)]
const FALLBACK_SYSTEM_PID_FILE: &str = "/run/uccd.pid";

#[cfg(unix)]
fn resolve_pid_file() -> PathBuf {
    if access(RUNTIME_PID_DIR, AccessFlags::W_OK).is_ok() {
        return PathBuf::from(RUNTIME_PID_FILE);
    }
    if access("/run", AccessFlags::W_OK).is_ok() {
        return PathBuf::from(FALLBACK_SYSTEM_PID_FILE);
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let runtime_path = PathBuf::from(runtime_dir);
        if runtime_path.is_absolute() {
            return runtime_path.join("uccd.pid");
        }
    }
    PathBuf::from(format!("/run/user/{}/uccd.pid", geteuid().as_raw()))
}

#[cfg(target_os = "linux")]
fn parse_proc_state_and_starttime(stat_contents: &str) -> Option<(&str, u64)> {
    // `/proc/<pid>/stat` format: `<pid> (<comm>) <state> <ppid> ...` where `<comm>` may contain
    // spaces or parentheses, so anchor after the final `')'`. Field 3 (`state`) is index 0 and
    // field 22 (`starttime`) is index 19 in the whitespace-separated tail after `')'`.
    let tail = stat_contents.rsplit_once(')')?.1;
    let mut fields = tail.split_whitespace();
    let state = fields.next()?;
    let starttime = fields.nth(18)?.parse::<u64>().ok()?;
    Some((state, starttime))
}

#[cfg(target_os = "linux")]
fn parse_proc_starttime(stat_contents: &str) -> Option<u64> {
    parse_proc_state_and_starttime(stat_contents).map(|(_, st)| st)
}

#[cfg(target_os = "linux")]
fn parse_proc_status_uids(status_contents: &str) -> Option<(u32, u32)> {
    for line in status_contents.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut parts = rest.split_whitespace();
            let real_uid = parts.next()?.parse::<u32>().ok()?;
            let eff_uid = parts.next()?.parse::<u32>().ok()?;
            return Some((real_uid, eff_uid));
        }
    }
    None
}

/// Verifies process identity (UID via Linux `/proc/<pid>` metadata + `/proc/<pid>/status`,
/// exact `comm`, and monotonic `starttime` from `/proc/<pid>/stat`) to prevent signaling another
/// user's process or a recycled PID.
#[cfg(target_os = "linux")]
fn verify_daemon_process(
    pid: i32,
    expected_uid: u32,
    expected_starttime: Option<u64>,
) -> Result<u64, String> {
    let proc_dir = format!("/proc/{pid}");
    let dir_meta = fs::metadata(&proc_dir)
        .map_err(|e| format!("Failed to inspect {proc_dir}: {e}; refusing to signal."))?;
    if dir_meta.uid() != expected_uid {
        return Err(format!(
            "PID {pid} is owned by UID {}, expected UID {expected_uid}; refusing to signal.",
            dir_meta.uid()
        ));
    }

    #[allow(clippy::disallowed_methods)] // procfs UID verification
    let status = fs::read_to_string(format!("/proc/{pid}/status")).map_err(|e| {
        format!("Failed to verify /proc/{pid}/status UID: {e}; refusing to signal.")
    })?;
    let (real_uid, eff_uid) = parse_proc_status_uids(&status)
        .ok_or_else(|| format!("Failed to parse Uid in /proc/{pid}/status; refusing to signal."))?;
    if real_uid != expected_uid || eff_uid != expected_uid {
        return Err(format!(
            "PID {pid} Uid ({real_uid}/{eff_uid}) does not match current UID {expected_uid}; refusing to signal."
        ));
    }

    #[allow(clippy::disallowed_methods)] // procfs comm verification
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).map_err(|e| {
        format!("Failed to verify /proc/{pid}/comm identity: {e}; refusing to signal.")
    })?;
    let comm_trimmed = comm.trim();
    if comm_trimmed != DAEMON_NAME {
        return Err(format!(
            "PID {pid} comm ('{comm_trimmed}') does not match daemon name '{DAEMON_NAME}'"
        ));
    }

    #[allow(clippy::disallowed_methods)] // procfs starttime verification
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|e| {
        format!("Failed to verify /proc/{pid}/stat starttime: {e}; refusing to signal.")
    })?;
    let starttime = parse_proc_starttime(&stat).ok_or_else(|| {
        format!("Failed to parse starttime from /proc/{pid}/stat; refusing to signal.")
    })?;
    if let Some(expected) = expected_starttime {
        if starttime != expected {
            return Err(format!(
                "PID {pid} was recycled (starttime changed from {expected} to {starttime}); refusing to signal."
            ));
        }
    }
    Ok(starttime)
}

/// Fail-closed fallback on non-Linux Unix targets where Linux `/proc/<pid>` identity verification
/// is unavailable.
#[cfg(all(unix, not(target_os = "linux")))]
fn verify_daemon_process(
    pid: i32,
    _expected_uid: u32,
    _expected_starttime: Option<u64>,
) -> Result<u64, String> {
    Err(format!(
        "PID {pid} identity cannot be verified without Linux /proc; refusing to signal."
    ))
}

#[cfg(unix)]
fn candidate_pid_files(primary: &Path) -> Vec<PathBuf> {
    let mut paths = vec![primary.to_path_buf()];
    for fallback in [
        PathBuf::from(RUNTIME_PID_FILE),
        PathBuf::from(FALLBACK_SYSTEM_PID_FILE),
    ] {
        if !paths.contains(&fallback) {
            paths.push(fallback);
        }
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let runtime_path = PathBuf::from(runtime_dir);
        if runtime_path.is_absolute() {
            let p = runtime_path.join("uccd.pid");
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    let user_run = PathBuf::from(format!("/run/user/{}/uccd.pid", geteuid().as_raw()));
    if !paths.contains(&user_run) {
        paths.push(user_run);
    }
    paths
}

#[cfg(unix)]
fn resolve_existing_pid_file(primary: &Path) -> PathBuf {
    if fs::symlink_metadata(primary).is_ok() {
        return primary.to_path_buf();
    }
    for candidate in candidate_pid_files(primary).into_iter().skip(1) {
        if fs::symlink_metadata(&candidate).is_ok() {
            return candidate;
        }
    }
    primary.to_path_buf()
}

#[cfg(unix)]
fn remove_pid_file_if_same_inode(pid_path: &Path, expected_dev: u64, expected_ino: u64) {
    let parent = pid_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(file_name) = pid_path.file_name() else {
        return;
    };
    #[allow(clippy::disallowed_methods)] // O_DIRECTORY|O_NOFOLLOW|O_CLOEXEC parent dir open
    let Ok(dir_file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(parent)
    else {
        return;
    };
    let Ok(fd) = nix::fcntl::openat(
        &dir_file,
        file_name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_CLOEXEC
            | nix::fcntl::OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    ) else {
        return;
    };
    let file = fs::File::from(fd);
    let Ok(st) = fstat(&file) else {
        return;
    };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_dev != expected_dev
        || st.st_ino != expected_ino
    {
        return;
    }
    let mut file_for_lock = file;
    let locked = loop {
        match Flock::lock(file_for_lock, FlockArg::LockExclusiveNonblock) {
            Ok(guard) => break guard,
            Err((unlocked, Errno::EINTR)) => {
                file_for_lock = unlocked;
                continue;
            }
            Err(_) => return,
        }
    };
    if let Ok(dir_st) = nix::sys::stat::fstatat(
        &dir_file,
        file_name,
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
    ) {
        if (dir_st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && dir_st.st_dev == expected_dev
            && dir_st.st_ino == expected_ino
        {
            let _ = nix::unistd::unlinkat(
                &dir_file,
                file_name,
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            );
        }
    }
    let _ = locked.unlock();
}

#[cfg(target_os = "linux")]
enum PidfdOpenOutcome {
    Opened(std::os::fd::OwnedFd),
    Unsupported,
    NotFound,
    Error(Errno),
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn open_pidfd(pid_raw: i32) -> PidfdOpenOutcome {
    // SAFETY: `SYS_pidfd_open` accepts `(pid_t, unsigned int flags)` and returns a new
    // file descriptor owned by this process or `-1` with `errno` set.
    let raw = unsafe {
        libc::syscall(
            libc::SYS_pidfd_open,
            pid_raw as libc::pid_t,
            0 as libc::c_uint,
        )
    };
    if raw >= 0 {
        use std::os::fd::FromRawFd as _;
        // SAFETY: `raw` is a fresh valid file descriptor returned by `pidfd_open`.
        return PidfdOpenOutcome::Opened(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) });
    }
    match Errno::last() {
        Errno::ENOSYS => PidfdOpenOutcome::Unsupported,
        Errno::ESRCH => PidfdOpenOutcome::NotFound,
        other => PidfdOpenOutcome::Error(other),
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn send_signal_via_pidfd(fd: &std::os::fd::OwnedFd, sig: Signal) -> Result<(), Errno> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: `fd` is a valid pidfd owned by this process; `info` is null and `flags` is 0.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            sig as libc::c_int,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::last())
    }
}

#[cfg(unix)]
fn stop_daemon(pid_path: &Path) -> i32 {
    let resolved_path = resolve_existing_pid_file(pid_path);
    let pid_path = resolved_path.as_path();
    if let Ok(meta) = fs::symlink_metadata(pid_path) {
        if meta.file_type().is_symlink() {
            write_stderr_line(&format!(
                "PID file {} is a symlink; refusing to stop.",
                pid_path.display()
            ));
            return 1;
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);

    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK PID file open
    let Ok(file) = opts.open(pid_path) else {
        write_stderr_line(&format!(
            "PID file not found ({}). Daemon may not be running.",
            pid_path.display()
        ));
        return 1;
    };

    let current_uid = geteuid().as_raw();
    let (pid_dev, pid_ino) = match fstat(&file) {
        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFREG && st.st_uid == current_uid => {
            (st.st_dev, st.st_ino)
        }
        _ => {
            write_stderr_line(&format!(
                "PID file {} failed ownership or regular-file verification; refusing to stop.",
                pid_path.display()
            ));
            return 1;
        }
    };

    let mut pid_str = String::new();
    if (&file).take(64).read_to_string(&mut pid_str).is_err() {
        write_stderr_line("Failed to read PID file");
        return 1;
    }

    let Ok(pid_raw) = pid_str.trim().parse::<i32>() else {
        write_stderr_line(&format!("Invalid PID in file: '{}'", pid_str.trim()));
        return 1;
    };

    if pid_raw <= 1 {
        write_stderr_line(&format!(
            "Invalid PID ({pid_raw}); refusing to send signal to system processes."
        ));
        return 1;
    }
    let is_pid_file_unlocked = |mut f: std::fs::File| -> bool {
        loop {
            match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
                Ok(_guard) => return true,
                Err((returned, Errno::EINTR)) => f = returned,
                Err(_) => return false,
            }
        }
    };
    if pid_raw == std::process::id() as i32 {
        if is_pid_file_unlocked(file) {
            write_stderr_line(&format!(
                "Stale unlocked PID file references current process (PID {pid_raw}); removing."
            ));
            remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
            return 0;
        }
        write_stderr_line(&format!(
            "PID file references current process (PID {pid_raw}); refusing to signal self."
        ));
        return 1;
    }
    let pid = Pid::from_raw(pid_raw);

    // Confirm a live daemon actually holds the exclusive `flock` on the PID file before opening
    // a pidfd, verifying, or signalling the PID, so a stale unlocked PID file whose PID was
    // recycled to any unrelated process (including one where `pidfd_open` fails with
    // `EPERM`/`EINVAL`/`EMFILE`) is cleaned up cleanly instead of failing or signalling the wrong
    // process.
    if is_pid_file_unlocked(file) {
        write_stderr_line(&format!(
            "PID file {} is not locked by a running daemon (stale PID {pid_raw}); removing.",
            pid_path.display()
        ));
        remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
        return 0;
    }

    // Pin the target process instance via `pidfd_open` BEFORE verifying `/proc/<pid>/*`
    // so PID reuse between verification and signal delivery cannot hit an unrelated process.
    #[cfg(target_os = "linux")]
    let pidfd = match open_pidfd(pid_raw) {
        PidfdOpenOutcome::Opened(fd) => Some(fd),
        PidfdOpenOutcome::Unsupported => None,
        PidfdOpenOutcome::NotFound => {
            write_stderr_line(&format!("Daemon process (PID {pid_raw}) is not running."));
            remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
            return 0;
        }
        PidfdOpenOutcome::Error(err) => {
            write_stderr_line(&format!(
                "Failed to open pidfd for PID {pid_raw}: {err}; refusing to signal."
            ));
            return 1;
        }
    };

    #[cfg(target_os = "linux")]
    let check_alive_via_kill = pidfd.is_none();
    #[cfg(not(target_os = "linux"))]
    let check_alive_via_kill = true;

    // Check if running when pidfd is unavailable.
    if check_alive_via_kill && matches!(kill(pid, None), Err(Errno::ESRCH)) {
        write_stderr_line(&format!("Daemon process (PID {pid_raw}) is not running."));
        remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
        return 0;
    }

    let initial_starttime = match verify_daemon_process(pid_raw, current_uid, None) {
        Ok(st) => st,
        Err(msg) => {
            write_stderr_line(&msg);
            return 1;
        }
    };

    let send_signal = |sig: Signal| -> Result<(), Errno> {
        #[cfg(target_os = "linux")]
        if let Some(ref fd) = pidfd {
            match send_signal_via_pidfd(fd, sig) {
                Ok(()) => return Ok(()),
                Err(Errno::ENOSYS) => {
                    // Kernel does not support pidfd_send_signal; fall back to kill(2).
                }
                Err(err) => return Err(err),
            }
        }
        kill(pid, sig)
    };

    // Send SIGTERM.
    write_stdout_line(&format!("Sending SIGTERM to PID {pid_raw}..."));
    if let Err(err) = send_signal(Signal::SIGTERM) {
        if err == Errno::ESRCH {
            write_stdout_line("uccd daemon stopped.");
            remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
            return 0;
        }
        write_stderr_line(&format!("Failed to send SIGTERM to PID {pid_raw}: {err}"));
        return 1;
    }

    // Wait up to 8 seconds (giving the daemon's 5s graceful shutdown budget headroom).
    #[cfg(target_os = "linux")]
    let proc_stat_path = format!("/proc/{pid_raw}/stat");
    let deadline = ucc_hardware::traits::RealClock.now() + Duration::from_secs(8);
    const BACKOFF_MS: [u64; 4] = [10, 25, 50, 100];
    let mut attempt: usize = 0;
    loop {
        if matches!(kill(pid, None), Err(Errno::ESRCH)) {
            write_stdout_line("uccd daemon stopped.");
            remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
            return 0;
        }
        #[cfg(target_os = "linux")]
        #[allow(clippy::disallowed_methods)] // procfs starttime verification
        let same_instance = fs::read_to_string(&proc_stat_path)
            .ok()
            .and_then(|stat| {
                let (state, st) = parse_proc_state_and_starttime(&stat)?;
                (!matches!(state, "Z" | "X")).then_some(st)
            })
            .is_some_and(|st| st == initial_starttime);
        #[cfg(not(target_os = "linux"))]
        let same_instance = {
            let _ = initial_starttime;
            false
        };
        if !same_instance {
            write_stdout_line(&format!("uccd daemon stopped (PID {pid_raw} exited)."));
            remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
            return 0;
        }
        let remaining = deadline.saturating_duration_since(ucc_hardware::traits::RealClock.now());
        if remaining.is_zero() {
            break;
        }
        let step = Duration::from_millis(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
        attempt = attempt.saturating_add(1);
        std::thread::sleep(step.min(remaining));
    }

    // Re-verify process identity and starttime before escalating to SIGKILL.
    if let Err(msg) = verify_daemon_process(pid_raw, current_uid, Some(initial_starttime)) {
        write_stderr_line(&format!("Skipping SIGKILL: {msg}"));
        remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
        return 0;
    }

    write_stderr_line("Daemon did not exit gracefully within 8s. Sending SIGKILL...");
    if let Err(err) = send_signal(Signal::SIGKILL) {
        if err != Errno::ESRCH {
            write_stderr_line(&format!("Failed to send SIGKILL to PID {pid_raw}: {err}"));
            return 1;
        }
    }
    std::thread::sleep(Duration::from_millis(200));
    remove_pid_file_if_same_inode(pid_path, pid_dev, pid_ino);
    write_stdout_line("uccd daemon force-killed.");
    0
}

fn write_stdout_lines(lines: &[&str]) -> i32 {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    for line in lines {
        if let Err(err) = writeln!(stdout, "{line}") {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                return 0;
            }
            write_stderr_line(&format!("uccd: failed writing to stdout: {err}"));
            return 1;
        }
    }
    0
}

#[cfg(unix)]
fn write_stdout_line(line: &str) {
    let _ = write_stdout_lines(&[line]);
}

use uccd::write_stderr_line;

fn print_usage(prog: &str) -> i32 {
    let header = format!("Usage: {prog} [OPTIONS]");
    let lines: &[&str] = &[
        header.as_str(),
        "Options:",
        "  -v, --version  Show version information",
        "  -h, --help     Show this help message",
        "      --debug    Run in debug mode (foreground with verbose logging)",
        "      --start    Start the daemon (default)",
        "      --stop     Stop the running daemon",
        #[cfg(windows)]
        "      --console  Run interactively in the console instead of as a Windows service",
    ];
    write_stdout_lines(lines)
}

fn print_version() -> i32 {
    let ver = format!("{} version {}", DAEMON_NAME, env!("CARGO_PKG_VERSION"));
    write_stdout_lines(&[
        ver.as_str(),
        "Daemon for ucc-rusted (Uniwill/Clevo/TUXEDO Control Center)",
    ])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let prog = args.first().map(String::as_str).unwrap_or("uccd");
    let mut debug_mode = false;
    let mut stop_daemon_flag = false;
    #[cfg(windows)]
    let mut console_mode = false;

    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "-v" | "--version" => {
                let code = print_version();
                if code != 0 {
                    std::process::exit(code);
                }
                return Ok(());
            }
            "-h" | "--help" => {
                let code = print_usage(prog);
                if code != 0 {
                    std::process::exit(code);
                }
                return Ok(());
            }
            "--debug" => {
                debug_mode = true;
                #[cfg(windows)]
                {
                    console_mode = true;
                }
            }
            "--start" => {}
            "--stop" => {
                stop_daemon_flag = true;
            }
            #[cfg(windows)]
            "--console" => {
                console_mode = true;
            }
            other => {
                write_stderr_line(&format!("Unknown argument: {other}"));
                let _ = print_usage(prog);
                std::process::exit(1);
            }
        }
    }

    #[cfg(unix)]
    let pid_path = resolve_pid_file();

    if stop_daemon_flag {
        #[cfg(unix)]
        let code = stop_daemon(&pid_path);
        #[cfg(windows)]
        let code = {
            write_stderr_line(
                "--stop is not supported on Windows; use `sc stop uccd` or Services.",
            );
            1
        };
        #[cfg(not(any(unix, windows)))]
        let code = {
            write_stderr_line("--stop is not supported on this platform");
            1
        };
        std::process::exit(code);
    }

    // Initialize tracing
    let filter = if debug_mode {
        EnvFilter::new("debug,zbus=info")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
    };

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    info!(
        "{} starting - version {}",
        DAEMON_NAME,
        env!("CARGO_PKG_VERSION")
    );

    #[cfg(unix)]
    {
        // Acquire exclusive PID lock before constructing the Tokio runtime
        let _lock = match PidLock::acquire(&pid_path) {
            Ok(l) => {
                info!("Acquired PID lock on {}", pid_path.display());
                l
            }
            Err(e) => {
                error!("{e}");
                std::process::exit(1);
            }
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()?;
        let res = rt.block_on(run_daemon_unix());
        rt.shutdown_timeout(Duration::from_millis(500));
        res
    }

    #[cfg(windows)]
    {
        run_windows_entrypoint(console_mode)
    }

    #[cfg(not(any(unix, windows)))]
    {
        Err("Unsupported platform for uccd daemon".into())
    }
}

#[cfg(unix)]
async fn run_daemon_unix() -> Result<(), Box<dyn std::error::Error>> {
    // Connect to D-Bus without acquiring com.uniwill.uccd yet: register objects BEFORE
    // requesting the well-known name so Type=dbus activation sees ready endpoints immediately (M8.2).
    // Fail closed when the system D-Bus is unavailable unless an explicit non-root test flag opts in.
    let allow_session_fallback =
        std::env::var("UCC_ALLOW_SESSION_BUS").as_deref() == Ok("1") && geteuid().as_raw() != 0;
    let (connection, bus_label) = match zbus::connection::Builder::system() {
        Ok(builder) => match builder.build().await {
            Ok(conn) => (conn, "system"),
            Err(e) if allow_session_fallback => {
                warn!("System D-Bus unavailable ({e}); using session bus because UCC_ALLOW_SESSION_BUS=1");
                (
                    zbus::connection::Builder::session()?.build().await?,
                    "session",
                )
            }
            Err(e) => {
                return Err(format!("System D-Bus unavailable: {e}").into());
            }
        },
        Err(e) if allow_session_fallback => {
            warn!("System D-Bus builder failed ({e}); using session bus because UCC_ALLOW_SESSION_BUS=1");
            (
                zbus::connection::Builder::session()?.build().await?,
                "session",
            )
        }
        Err(e) => {
            return Err(format!("System D-Bus builder failed: {e}").into());
        }
    };

    // Register SIGINT/SIGTERM/SIGHUP BEFORE startup initialization. `LiveUccdBackend::new_production()`
    // runs strictly read-only on a detached thread so early signals exit immediately without hanging;
    // bounded hardware cleanup and fan-auto restoration (`TA-03`) begins once
    // `start_on_connection_cancellable` starts.
    let (early_stop_tx, early_stop_rx) = tokio::sync::watch::channel(false);
    let signal_watcher = {
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        tokio::spawn(async move {
            tokio::select! {
                _ = sigint.recv() => {
                    info!("Received SIGINT, initiating bounded shutdown");
                }
                _ = sigterm.recv() => {
                    info!("Received SIGTERM, initiating bounded shutdown");
                }
                _ = sighup.recv() => {
                    info!("Received SIGHUP, initiating bounded shutdown");
                }
            }
            let _ = early_stop_tx.send(true);
        })
    };

    let mut init_stop_rx = early_stop_rx.clone();
    let backend_fut = uccd::orchestrator::run_detached_blocking_value(
        "uccd-init",
        LiveUccdBackend::new_production,
    );
    tokio::pin!(backend_fut);
    let backend = tokio::select! {
        biased;
        _ = init_stop_rx.wait_for(|&stopped| stopped) => {
            signal_watcher.abort();
            info!("uccd daemon stopped during backend initialization");
            return Ok(());
        }
        res = &mut backend_fut => {
            Arc::new(res.map_err(|e| format!("Backend initialization task failed: {e}"))?)
        }
    };
    let authorizer: Arc<dyn ucc_dbus::Authorizer> = Arc::new(PolkitAuthorizer::new());

    let mut shutdown_wait = early_stop_rx.clone();
    let conn_watch = connection.clone();
    let runtime = match DaemonRuntime::start_on_connection_cancellable(
        connection,
        ucc_dbus::DBUS_SERVICE,
        backend,
        authorizer,
        true,
        async move {
            let _ = shutdown_wait.wait_for(|&stopped| stopped).await;
        },
    )
    .await?
    {
        Some(rt) => rt,
        None => {
            signal_watcher.abort();
            info!("uccd daemon stopped during startup initialization");
            return Ok(());
        }
    };
    info!(
        "Registered D-Bus interfaces on /com/uniwill/uccd and /de/uniwill/uccd ({bus_label} bus)"
    );

    let mut run_stop_rx = early_stop_rx;
    let dbus_lost = async {
        use zbus::export::futures_core::Stream;
        const DBUS_WATCH_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        let dbus_proxy = match tokio::time::timeout(
            DBUS_WATCH_SETUP_TIMEOUT,
            zbus::fdo::DBusProxy::new(&conn_watch),
        )
        .await
        {
            Ok(Ok(proxy)) => proxy,
            Ok(Err(err)) => {
                warn!(error = %err, "Failed to create D-Bus proxy for NameLost watch; initiating shutdown");
                return;
            }
            Err(_) => {
                warn!("Timed out creating D-Bus proxy for NameLost watch after 5s; initiating shutdown");
                return;
            }
        };
        let lost_stream = match tokio::time::timeout(
            DBUS_WATCH_SETUP_TIMEOUT,
            dbus_proxy.receive_name_lost(),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                warn!(error = %err, "Failed to subscribe to D-Bus NameLost signal; initiating shutdown");
                return;
            }
            Err(_) => {
                warn!(
                    "Timed out subscribing to D-Bus NameLost signal after 5s; initiating shutdown"
                );
                return;
            }
        };
        let mut lost_stream = std::pin::pin!(lost_stream);
        if let Ok(bus_name) = zbus::names::BusName::try_from(ucc_dbus::DBUS_SERVICE) {
            let still_owned = match tokio::time::timeout(
                DBUS_WATCH_SETUP_TIMEOUT,
                dbus_proxy.get_name_owner(bus_name),
            )
            .await
            {
                Ok(Ok(owner)) => conn_watch
                    .unique_name()
                    .is_some_and(|u| u.as_str() == owner.as_str()),
                Ok(Err(_)) | Err(_) => false,
            };
            if !still_owned {
                warn!(
                    service = ucc_dbus::DBUS_SERVICE,
                    "No longer own D-Bus name after NameLost subscribe (or check timed out); initiating shutdown"
                );
                return;
            }
        }
        while let Some(sig) = std::future::poll_fn(|cx| lost_stream.as_mut().poll_next(cx)).await {
            if let Ok(args) = sig.args() {
                if args.name.as_str() == ucc_dbus::DBUS_SERVICE {
                    warn!(
                        service = ucc_dbus::DBUS_SERVICE,
                        "Lost D-Bus name; initiating shutdown"
                    );
                    return;
                }
            }
        }
        warn!("D-Bus NameLost signal stream closed unexpectedly; initiating shutdown");
    };
    let mut lost_bus = false;
    tokio::select! {
        _ = run_stop_rx.wait_for(|&stopped| stopped) => {
            if let Err(err) = signal_watcher.await {
                if err.is_panic() {
                    tracing::error!(error = %err, "Signal watcher task panicked");
                }
            }
        }
        _ = dbus_lost => {
            lost_bus = true;
            signal_watcher.abort();
            if let Err(err) = signal_watcher.await {
                if err.is_panic() {
                    tracing::error!(error = %err, "Signal watcher task panicked");
                }
            }
        }
    }

    runtime.shutdown(Duration::from_secs(5)).await;
    if lost_bus {
        return Err(format!(
            "Lost D-Bus connection or {} bus name",
            ucc_dbus::DBUS_SERVICE
        )
        .into());
    }
    info!("uccd daemon stopped");
    Ok(())
}

#[cfg(windows)]
fn run_windows_entrypoint(console_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    if console_mode {
        return run_windows_console();
    }

    let service_config = uccd::windows_service::WindowsServiceConfig::default();
    match uccd::windows_service::run_windows_service_with_readiness(
        service_config,
        |stop_flag, mark_ready| {
            let ready_error = std::sync::Mutex::new(None);
            let backend = Arc::new(LiveUccdBackend::new_production());
            let stop_for_ready = Arc::clone(&stop_flag);
            let result =
                run_windows_named_pipe_server_with_readiness(stop_flag, backend, true, || {
                    if let Err(err) = mark_ready() {
                        *ready_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                        stop_for_ready.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            if let Some(err) = ready_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
                error!("uccd Windows service failed reporting SERVICE_RUNNING: {err}");
                return 1;
            }
            match result {
                Ok(stats) => {
                    info!(
                        connections = stats.connections_served,
                        requests = stats.requests_served,
                        rejected = stats.rejected_frames,
                        "uccd Windows service stopped cleanly"
                    );
                    0
                }
                Err(err) => {
                    error!("uccd Windows service failed: {err}");
                    1
                }
            }
        },
    ) {
        Ok(()) => Ok(()),
        Err(ref err) if uccd::windows_service::is_not_started_by_scm_error(err) => {
            warn!("Not started by Windows SCM ({err}); falling back to interactive console mode");
            run_windows_console()
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
fn run_windows_console() -> Result<(), Box<dyn std::error::Error>> {
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_signal = Arc::clone(&stop_flag);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let signal_handle = rt.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("Received Ctrl-C, initiating bounded shutdown");
            stop_for_signal.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let server_res: Result<ucc_dbus::ServerStats, Box<dyn std::error::Error>> =
        rt.block_on(async {
            let stop_for_server = Arc::clone(&stop_flag);
            let stats =
                tokio::task::spawn_blocking(move || run_windows_named_pipe_server(stop_for_server))
                    .await
                    .map_err(|e| -> Box<dyn std::error::Error> {
                        format!("Windows Named Pipe server task failed: {e}").into()
                    })??;
            Ok(stats)
        });

    signal_handle.abort();
    rt.shutdown_timeout(Duration::from_millis(500));

    let stats = server_res?;
    info!(
        connections = stats.connections_served,
        requests = stats.requests_served,
        rejected = stats.rejected_frames,
        "uccd daemon stopped"
    );
    Ok(())
}

#[cfg(windows)]
fn run_windows_named_pipe_server(
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
) -> Result<ucc_dbus::ServerStats, ucc_dbus::NamedPipeError> {
    let backend = Arc::new(LiveUccdBackend::new_production());
    run_windows_named_pipe_server_with_readiness(stop_flag, backend, false, || {})
}

#[cfg(windows)]
fn run_windows_named_pipe_server_with_readiness<F>(
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    backend: Arc<LiveUccdBackend>,
    bind_scm_power_events: bool,
    on_ready: F,
) -> Result<ucc_dbus::ServerStats, ucc_dbus::NamedPipeError>
where
    F: FnOnce(),
{
    let transport = ucc_dbus::Win32NamedPipeTransport::new(
        ucc_dbus::WINDOWS_NAMED_PIPE_PATH,
        ucc_dbus::WINDOWS_PIPE_SDDL,
    )?;
    transport.prepare_first_instance()?;
    info!(
        pipe = ucc_dbus::WINDOWS_NAMED_PIPE_PATH,
        "Serving Windows Named Pipe IPC with hardened SDDL"
    );
    let server = ucc_dbus::NamedPipeServer::with_shutdown_flag(
        transport,
        Arc::clone(&backend) as Arc<dyn ucc_dbus::UccdBackend>,
        stop_flag,
    );
    let stats = if bind_scm_power_events {
        uccd::windows_service::run_named_pipe_server_lifecycle_with_power_binding(
            &server, backend, on_ready,
        )?
    } else {
        uccd::windows_service::run_named_pipe_server_lifecycle_arc_with_readiness(
            &server, backend, on_ready,
        )?
    };
    Ok(stats)
}
