// SPDX-License-Identifier: GPL-3.0-or-later

//! Non-waking session battery, PCI GPU runtime state, and GPU process telemetry.

use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
struct DirGuard(*mut nix::libc::DIR);

#[cfg(unix)]
impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: self.0 was returned by opendir and has not yet been closed.
            unsafe {
                nix::libc::closedir(self.0);
            }
        }
    }
}

#[cfg(unix)]
const MAX_SAMPLED_PROCESSES: usize = 512;
const MAX_TELEMETRY_READ_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone)]
pub struct SessionPaths {
    pub supplies: PathBuf,
    pub pci: PathBuf,
    pub proc: PathBuf,
    pub nvidia_prefix: String,
}

impl Default for SessionPaths {
    fn default() -> Self {
        #[cfg(unix)]
        {
            Self {
                supplies: PathBuf::from("/sys/class/power_supply"),
                pci: PathBuf::from("/sys/bus/pci/devices"),
                proc: PathBuf::from("/proc"),
                nvidia_prefix: "/dev/nvidia".to_string(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                supplies: PathBuf::new(),
                pci: PathBuf::new(),
                proc: PathBuf::new(),
                nvidia_prefix: String::new(),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatterySample {
    pub name: String,
    pub capacity: Option<f64>,
    pub status: String,
    pub power_watts: Option<f64>,
    pub voltage_mv: Option<u32>,
    #[serde(default)]
    pub voltage_design_mv: Option<u32>,
    pub wear_percent: Option<f64>,
    pub cycles: Option<u32>,
    pub remaining_minutes: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuCardSample {
    pub pci: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    pub pid: i64,
    pub start_time: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    pub batteries: Vec<BatterySample>,
    pub gpu_cards: Vec<GpuCardSample>,
    pub gpu_state: String,
    pub processes: Vec<ProcessIdentity>,
    pub processes_sampled: bool,
    pub truncated: bool,
    pub timestamp_ms: u64,
}

#[derive(Clone)]
pub struct SessionReader {
    paths: SessionPaths,
}

fn read_bounded_retry_wouldblock(
    file: &mut fs::File,
    max_bytes: u64,
    raw: &mut Vec<u8>,
) -> std::io::Result<()> {
    raw.clear();
    let max_len = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let mut chunk = [0u8; 4096];
    let mut eagain_retries = 0u8;
    while raw.len() < max_len {
        let to_read = (max_len - raw.len()).min(chunk.len());
        match file.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                #[cfg(unix)]
                if eagain_retries < 3 {
                    eagain_retries += 1;
                    let mut pfd = nix::libc::pollfd {
                        fd: file.as_raw_fd(),
                        events: nix::libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` is valid writable storage for a single open fd.
                    unsafe {
                        let _ = nix::libc::poll(&mut pfd, 1, 10);
                    }
                    continue;
                }
                let _ = &mut eagain_retries;
                if !raw.is_empty() {
                    break;
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

impl SessionReader {
    pub fn new(paths: SessionPaths) -> Self {
        Self { paths }
    }

    fn open_telemetry_file(path: &Path) -> std::io::Result<fs::File> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(
                nix::libc::O_NONBLOCK
                    | nix::libc::O_CLOEXEC
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_NOCTTY,
            );
        }
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW/O_NOCTTY telemetry sysfs open wrapper
        opts.open(path)
    }

    pub fn read_trimmed(path: &Path) -> String {
        let mut s = String::new();
        Self::read_trimmed_into(path, &mut s);
        let end = s.trim_end().len();
        s.truncate(end);
        let start = s.len() - s.trim_start().len();
        if start > 0 {
            s.drain(..start);
        }
        s
    }

    fn read_trimmed_into<'a>(path: &Path, buf: &'a mut String) -> &'a str {
        buf.clear();
        let Ok(mut file) = Self::open_telemetry_file(path) else {
            return "";
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return "";
        }
        let mut raw = Vec::new();
        if read_bounded_retry_wouldblock(&mut file, MAX_TELEMETRY_READ_BYTES, &mut raw).is_err() {
            buf.clear();
            return "";
        }
        buf.push_str(&String::from_utf8_lossy(&raw));
        buf.trim()
    }

    fn read_number_into(path: &Path, buf: &mut String) -> Option<f64> {
        let raw = Self::read_trimmed_into(path, buf);
        let value = raw.parse::<f64>().ok()?;
        value.is_finite().then_some(value)
    }

    #[cfg(unix)]
    fn open_pid_dir(pid_dir: &Path, euid: u32) -> Option<OwnedFd> {
        let c_path = CString::new(pid_dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: c_path is a valid NUL-terminated path.
        let fd = unsafe {
            nix::libc::open(
                c_path.as_ptr(),
                nix::libc::O_RDONLY
                    | nix::libc::O_DIRECTORY
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: fd is a valid freshly opened file descriptor owned by us.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: nix::libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: owned is a valid open fd and st is valid writable storage.
        if unsafe { nix::libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
            return None;
        }
        if st.st_uid != euid {
            return None;
        }
        Some(owned)
    }

    #[cfg(unix)]
    fn read_trimmed_at_into<'a>(
        dir_fd: &OwnedFd,
        name: &std::ffi::CStr,
        buf: &'a mut String,
    ) -> &'a str {
        buf.clear();
        // SAFETY: dir_fd is a valid open directory fd and name is a valid NUL-terminated C string.
        let fd = unsafe {
            nix::libc::openat(
                dir_fd.as_raw_fd(),
                name.as_ptr(),
                nix::libc::O_RDONLY
                    | nix::libc::O_NONBLOCK
                    | nix::libc::O_CLOEXEC
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_NOCTTY,
            )
        };
        if fd < 0 {
            return "";
        }
        // SAFETY: fd is a valid freshly opened file descriptor owned by us.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return "";
        }
        let mut raw = Vec::new();
        if read_bounded_retry_wouldblock(&mut file, MAX_TELEMETRY_READ_BYTES, &mut raw).is_err() {
            buf.clear();
            return "";
        }
        buf.push_str(&String::from_utf8_lossy(&raw));
        buf.trim()
    }

    #[cfg(unix)]
    fn parse_start_time_from_dir(dir_fd: &OwnedFd, buf: &mut String) -> Option<u64> {
        let stat = Self::read_trimmed_at_into(dir_fd, c"stat", buf);
        let close_paren = stat.rfind(')')?;
        let mut fields = stat[close_paren + 1..].split_whitespace();
        let state = fields.next()?;
        if state == "Z" || state == "X" {
            return None;
        }
        let start_time = fields.nth(18)?.parse::<u64>().ok()?;
        if start_time == 0 {
            return None;
        }
        Some(start_time)
    }

    #[cfg(unix)]
    fn process_identity_from_dir(
        dir_fd: &OwnedFd,
        buf: &mut String,
        pid: i64,
    ) -> Option<ProcessIdentity> {
        let start_time = Self::parse_start_time_from_dir(dir_fd, buf)?;
        let comm = Self::read_trimmed_at_into(dir_fd, c"comm", buf);

        let name = if comm.is_empty() {
            "unknown".to_string()
        } else if comm.len() <= 256 {
            comm.to_string()
        } else {
            comm.chars().take(256).collect()
        };

        Some(ProcessIdentity {
            pid,
            start_time,
            name,
        })
    }

    #[cfg(unix)]
    fn process_identity_at(
        pid_dir: &Path,
        buf: &mut String,
        pid: i64,
        euid: u32,
    ) -> Option<ProcessIdentity> {
        let dir_fd = Self::open_pid_dir(pid_dir, euid)?;
        Self::process_identity_from_dir(&dir_fd, buf, pid)
    }

    /// Inspects `/proc/<pid>` ownership, state, start_time (field 19 after `')'`), and comm.
    #[cfg(not(unix))]
    pub fn process_identity(&self, _pid: i64) -> Option<ProcessIdentity> {
        None
    }

    #[cfg(unix)]
    pub fn process_identity(&self, pid: i64) -> Option<ProcessIdentity> {
        // SAFETY: `getuid`/`geteuid` take no pointers and are always safe to call.
        let uid = unsafe { nix::libc::getuid() };
        let euid = unsafe { nix::libc::geteuid() };
        let self_pid = i64::from(std::process::id());
        if uid == 0 || euid == 0 || pid <= 1 || pid == self_pid {
            return None;
        }
        let dir = self.paths.proc.join(pid.to_string());
        let mut buf = String::new();
        Self::process_identity_at(&dir, &mut buf, pid, euid)
    }

    #[cfg(unix)]
    fn holds_nvidia_device_from_dir(&self, dir_fd: &OwnedFd) -> bool {
        // SAFETY: dir_fd is a valid open directory descriptor verified to be owned by `euid`.
        let fd = unsafe {
            nix::libc::openat(
                dir_fd.as_raw_fd(),
                c"fd".as_ptr(),
                nix::libc::O_RDONLY
                    | nix::libc::O_DIRECTORY
                    | nix::libc::O_NOFOLLOW
                    | nix::libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return false;
        }
        // SAFETY: fd is a valid open directory descriptor; fdopendir takes ownership on success.
        let dir_ptr = unsafe { nix::libc::fdopendir(fd) };
        if dir_ptr.is_null() {
            // SAFETY: fdopendir failed so fd is still owned by us.
            unsafe {
                nix::libc::close(fd);
            }
            return false;
        }
        let _guard = DirGuard(dir_ptr);

        // SAFETY: dir_ptr is a valid open DIR* owned by _guard.
        let dfd = unsafe { nix::libc::dirfd(dir_ptr) };
        if dfd < 0 {
            return false;
        }

        let prefix = self.paths.nvidia_prefix.as_bytes();
        let mut stack_buf = [0u8; 256];
        let mut heap_buf = if prefix.len() + 32 > stack_buf.len() {
            vec![0u8; prefix.len() + 32]
        } else {
            Vec::new()
        };
        let buf: &mut [u8] = if heap_buf.is_empty() {
            &mut stack_buf
        } else {
            &mut heap_buf
        };

        loop {
            // SAFETY: dir_ptr is a valid open DIR* owned by _guard.
            let entry = unsafe { nix::libc::readdir(dir_ptr) };
            if entry.is_null() {
                break;
            }
            // SAFETY: entry is non-null and d_name is NUL-terminated; use addr_of!
            // to avoid creating an intermediate &[c_char; 256] reference over a
            // variable-length dirent returned by readdir.
            let name_ptr =
                unsafe { std::ptr::addr_of!((*entry).d_name).cast::<nix::libc::c_char>() };
            let first = unsafe { *name_ptr } as u8;
            if first == b'.' {
                let second = unsafe { *name_ptr.add(1) } as u8;
                if second == 0 || (second == b'.' && unsafe { *name_ptr.add(2) } as u8 == 0) {
                    continue;
                }
            }

            // SAFETY: dfd is valid, name_ptr is NUL-terminated, buf is writable for buf.len() bytes.
            // Never opens /dev/nvidia* — readlinkat only inspects the procfs symlink target string.
            let n = unsafe {
                nix::libc::readlinkat(
                    dfd,
                    name_ptr,
                    buf.as_mut_ptr().cast::<nix::libc::c_char>(),
                    buf.len(),
                )
            };
            if n <= 0 || n as usize >= buf.len() {
                continue;
            }
            let target = &buf[..n as usize];
            let Some(suffix) = target.strip_prefix(prefix) else {
                continue;
            };
            if suffix == b"ctl"
                || suffix == b"-uvm"
                || suffix == b"-uvm-tools"
                || suffix == b"-modeset"
                || (!suffix.is_empty() && suffix.iter().all(u8::is_ascii_digit))
            {
                return true;
            }
        }
        false
    }

    #[cfg(not(unix))]
    pub fn holds_nvidia_device(&self, _pid: i64) -> bool {
        false
    }

    /// Checks `/proc/<pid>/fd/*` symlink targets for NVIDIA device nodes.
    #[cfg(unix)]
    pub fn holds_nvidia_device(&self, pid: i64) -> bool {
        // SAFETY: `getuid`/`geteuid` take no pointers and are always safe to call.
        let uid = unsafe { nix::libc::getuid() };
        let euid = unsafe { nix::libc::geteuid() };
        let self_pid = i64::from(std::process::id());
        if uid == 0 || euid == 0 || pid <= 1 || pid == self_pid {
            return false;
        }
        let dir = self.paths.proc.join(pid.to_string());
        let Some(dir_fd) = Self::open_pid_dir(&dir, euid) else {
            return false;
        };
        self.holds_nvidia_device_from_dir(&dir_fd)
    }

    /// Pins a single `/proc/<pid>` directory descriptor to verify ownership,
    /// NVIDIA fd presence, and `start_time` atomically without reopening by path.
    #[cfg(target_os = "linux")]
    pub(crate) fn verify_pid_nvidia_start_time(
        &self,
        pid: i64,
        euid: u32,
        self_pid: i64,
    ) -> Option<u64> {
        // SAFETY: `getuid` takes no pointers and is always safe to call.
        let uid = unsafe { nix::libc::getuid() };
        if uid == 0 || euid == 0 || pid <= 1 || pid == self_pid {
            return None;
        }
        let dir = self.paths.proc.join(pid.to_string());
        let dir_fd = Self::open_pid_dir(&dir, euid)?;
        if !self.holds_nvidia_device_from_dir(&dir_fd) {
            return None;
        }
        let mut buf = String::new();
        Self::parse_start_time_from_dir(&dir_fd, &mut buf)
    }

    pub fn snapshot(&self, include_processes: bool) -> TelemetrySnapshot {
        let mut path_buf = PathBuf::new();
        let mut text_buf = String::with_capacity(256);

        let mut batteries = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.paths.supplies) {
            let mut names: Vec<String> = entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink()))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect();
            names.sort();

            for name in names {
                path_buf.clear();
                path_buf.push(&self.paths.supplies);
                path_buf.push(&name);

                path_buf.push("type");
                let is_battery = Self::read_trimmed_into(&path_buf, &mut text_buf) == "Battery";
                path_buf.pop();
                if !is_battery {
                    continue;
                }

                path_buf.push("scope");
                let is_device = Self::read_trimmed_into(&path_buf, &mut text_buf) == "Device";
                path_buf.pop();
                if is_device {
                    continue;
                }

                path_buf.push("present");
                let is_absent = Self::read_trimmed_into(&path_buf, &mut text_buf) == "0";
                path_buf.pop();
                if is_absent {
                    continue;
                }

                path_buf.push("capacity");
                let capacity = Self::read_number_into(&path_buf, &mut text_buf)
                    .filter(|c| (0.0..=100.0).contains(c));
                path_buf.pop();

                path_buf.push("power_now");
                let mut watts =
                    Self::read_number_into(&path_buf, &mut text_buf).map(|w| w.abs() / 1e6);
                path_buf.pop();

                let mut read = |key: &str| {
                    path_buf.push(key);
                    let n =
                        Self::read_number_into(&path_buf, &mut text_buf).filter(|x| x.is_finite());
                    path_buf.pop();
                    n
                };
                let volts = read("voltage_now").filter(|v| *v > 0.);
                let voltage_mv = volts.map(|v| (v / 1000.).round() as u32);
                let voltage_design_mv = read("voltage_min_design")
                    .or_else(|| read("voltage_max_design"))
                    .filter(|v| *v > 0.)
                    .map(|v| (v / 1000.).round() as u32);
                if watts.is_none() {
                    watts = read("current_now")
                        .zip(volts)
                        .map(|(amps, v)| amps.abs() * v / 1e12);
                }
                let cycles = read("cycle_count")
                    .filter(|n| *n >= 0. && *n < u32::MAX as f64)
                    .map(|n| n as u32);
                let full = read("energy_full").filter(|f| *f > 0.);
                let wear_percent = full
                    .zip(read("energy_full_design"))
                    .or_else(|| read("charge_full").zip(read("charge_full_design")))
                    .filter(|(f, d)| *d > 0. && *f > 0.)
                    .map(|(f, d)| ((1. - f / d) * 100.).clamp(0., 100.));
                let energy = read("energy_now").filter(|e| *e >= 0.);
                watts = watts.filter(|w| w.is_finite());

                path_buf.push("status");
                let status_raw = Self::read_trimmed_into(&path_buf, &mut text_buf);
                let status = if status_raw.is_empty() {
                    "Unknown".to_string()
                } else {
                    status_raw.to_string()
                };
                path_buf.pop();

                let remaining_minutes = energy
                    .and_then(|e| match status.as_str() {
                        "Discharging" => Some(e),
                        "Charging" => full.map(|max| (max - e).max(0.)),
                        _ => None,
                    })
                    .zip(watts.filter(|w| *w > 0.1))
                    .map(|(e, w)| (e * 60. / 1e6 / w).round() as u32);
                batteries.push(BatterySample {
                    voltage_mv,
                    voltage_design_mv,
                    wear_percent,
                    cycles,
                    remaining_minutes,
                    name,
                    capacity,
                    status,
                    power_watts: watts,
                });
            }
        }

        let mut gpu_cards = Vec::new();
        let mut any_active = false;
        let mut any_unknown = false;
        if let Ok(entries) = fs::read_dir(&self.paths.pci) {
            for entry in entries.flatten() {
                path_buf.clear();
                path_buf.push(&self.paths.pci);
                path_buf.push(entry.file_name());

                path_buf.push("vendor");
                let is_nvidia = Self::read_trimmed_into(&path_buf, &mut text_buf) == "0x10de";
                path_buf.pop();
                if !is_nvidia {
                    continue;
                }

                path_buf.push("class");
                let is_display =
                    Self::read_trimmed_into(&path_buf, &mut text_buf).starts_with("0x03");
                path_buf.pop();
                if !is_display {
                    continue;
                }

                let Ok(pci) = entry.file_name().into_string() else {
                    continue;
                };

                path_buf.push("power");
                path_buf.push("runtime_status");
                let raw_status = Self::read_trimmed_into(&path_buf, &mut text_buf);
                any_active |= raw_status == "active";
                any_unknown |=
                    raw_status != "active" && raw_status != "suspended" && raw_status != "off";
                let status = if raw_status.is_empty() {
                    "unknown".to_string()
                } else {
                    raw_status.to_string()
                };
                gpu_cards.push(GpuCardSample { pci, status });
            }
            gpu_cards.sort_by(|a, b| a.pci.cmp(&b.pci));
        }

        let gpu_state = if gpu_cards.is_empty() {
            "unavailable"
        } else if any_active {
            "active"
        } else if any_unknown {
            "unknown"
        } else {
            "suspended"
        }
        .to_string();

        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut processes = Vec::new();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut truncated = false;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut processes_sampled = cfg!(unix) && include_processes;
        #[cfg(unix)]
        if include_processes && (any_active || any_unknown) {
            // SAFETY: `getuid`/`geteuid` take no pointers and are always safe to call.
            let uid = unsafe { nix::libc::getuid() };
            let euid = unsafe { nix::libc::geteuid() };
            if uid == 0 || euid == 0 {
                processes_sampled = false;
            } else if let Ok(entries) = fs::read_dir(&self.paths.proc) {
                let mut pids: Vec<i64> = entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<i64>().ok())
                    .collect();
                pids.sort_unstable();

                let self_pid = i64::from(std::process::id());
                let mut pid_str = String::with_capacity(16);
                for pid in pids {
                    if pid <= 1 || pid == self_pid {
                        continue;
                    }
                    pid_str.clear();
                    let _ = write!(pid_str, "{pid}");
                    path_buf.clear();
                    path_buf.push(&self.paths.proc);
                    path_buf.push(&pid_str);

                    let Some(dir_fd) = Self::open_pid_dir(&path_buf, euid) else {
                        continue;
                    };
                    if !self.holds_nvidia_device_from_dir(&dir_fd) {
                        continue;
                    }
                    let Some(before_start_time) =
                        Self::parse_start_time_from_dir(&dir_fd, &mut text_buf)
                    else {
                        continue;
                    };
                    if !self.holds_nvidia_device_from_dir(&dir_fd) {
                        continue;
                    }
                    let Some(after) = Self::process_identity_from_dir(&dir_fd, &mut text_buf, pid)
                    else {
                        continue;
                    };
                    if before_start_time != after.start_time {
                        continue;
                    }
                    if processes.len() >= MAX_SAMPLED_PROCESSES {
                        truncated = true;
                        break;
                    }
                    processes.push(after);
                }
            } else {
                processes_sampled = false;
            }
        }

        #[allow(clippy::disallowed_methods)] // wall-clock telemetry snapshot timestamp
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        TelemetrySnapshot {
            batteries,
            gpu_cards,
            gpu_state,
            processes,
            processes_sampled,
            truncated,
            timestamp_ms,
        }
    }
}

pub fn battery_summary(snapshot: &TelemetrySnapshot) -> String {
    if snapshot.batteries.is_empty() {
        return "Battery data unavailable".to_string();
    }
    snapshot
        .batteries
        .iter()
        .map(|b| {
            let cap = b
                .capacity
                .map(|c| format!("{:.0}%", c))
                .unwrap_or_else(|| "—".to_string());
            let mut line = format!("{}: {} · {}", b.name, cap, b.status);
            if let Some(w) = b.power_watts {
                let sign = match b.status.as_str() {
                    "Charging" => "+",
                    "Discharging" => "−",
                    _ => "",
                };
                let _ = write!(line, " · {sign}{w:.1} W");
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ucc_desk_telem_{tag}_{}_{}",
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn snapshot_reads_multi_battery_pci_d3cold_and_nvidia_fds() {
        let root = TempDirGuard::new("basic");
        let supplies = root.path().join("power_supply");
        let pci = root.path().join("pci");
        let proc_dir = root.path().join("proc");
        fs::create_dir_all(supplies.join("BAT0")).unwrap();
        fs::create_dir_all(supplies.join("BAT1")).unwrap();
        fs::create_dir_all(supplies.join("hidpp_battery_0")).unwrap();
        fs::create_dir_all(pci.join("0000:01:00.0/power")).unwrap();

        fs::write(supplies.join("BAT0/type"), "Battery\n").unwrap();
        fs::write(supplies.join("BAT0/capacity"), "85\n").unwrap();
        fs::write(supplies.join("BAT0/status"), "Discharging\n").unwrap();
        fs::write(supplies.join("BAT0/power_now"), "12500000\n").unwrap();
        for (attr, value) in [
            ("energy_full", "80000000"),
            ("energy_now", "50000000"),
            ("energy_full_design", "100000000"),
            ("cycle_count", "105"),
        ] {
            fs::write(supplies.join("BAT0").join(attr), value).unwrap();
        }

        fs::write(supplies.join("BAT0/voltage_now"), "16631000\n").unwrap();
        fs::write(supplies.join("BAT0/voltage_min_design"), "15480000\n").unwrap();
        fs::write(supplies.join("BAT1/type"), "Battery\n").unwrap();
        fs::write(supplies.join("BAT1/capacity"), "90\n").unwrap();
        fs::write(supplies.join("BAT1/status"), "Charging\n").unwrap();
        fs::write(supplies.join("BAT1/current_now"), "2000000\n").unwrap();
        fs::write(supplies.join("BAT1/voltage_now"), "11500000\n").unwrap();

        fs::write(supplies.join("hidpp_battery_0/type"), "Battery\n").unwrap();
        fs::write(supplies.join("hidpp_battery_0/scope"), "Device\n").unwrap();

        fs::write(pci.join("0000:01:00.0/vendor"), "0x10de\n").unwrap();
        fs::write(pci.join("0000:01:00.0/class"), "0x030000\n").unwrap();
        fs::write(pci.join("0000:01:00.0/power/runtime_status"), "suspended\n").unwrap();

        let paths = SessionPaths {
            supplies: supplies.clone(),
            pci: pci.clone(),
            proc: proc_dir.clone(),
            nvidia_prefix: "/dev/nvidia".to_string(),
        };
        let reader = SessionReader::new(paths);
        let snap = reader.snapshot(true);

        assert_eq!(snap.batteries.len(), 2);
        assert_eq!(snap.batteries[0].name, "BAT0");
        assert_eq!(snap.batteries[0].power_watts, Some(12.5));
        assert_eq!(snap.batteries[0].cycles, Some(105));
        assert_eq!(snap.batteries[0].voltage_mv, Some(16631));
        assert_eq!(snap.batteries[0].voltage_design_mv, Some(15480));
        assert_eq!(snap.batteries[0].remaining_minutes, Some(240));
        assert_eq!(snap.batteries[0].wear_percent.map(f64::round), Some(20.));
        assert_eq!(snap.batteries[1].voltage_mv, Some(11500));
        assert_eq!(snap.batteries[1].wear_percent, None);
        assert_eq!(snap.batteries[1].name, "BAT1");
        assert!((snap.batteries[1].power_watts.unwrap() - 23.0).abs() < 0.01);
        assert_eq!(snap.gpu_state, "suspended");
        assert!(snap.processes.is_empty());

        // Now mark PCI active and mock an owned PID holding /dev/nvidiactl
        fs::write(pci.join("0000:01:00.0/power/runtime_status"), "active\n").unwrap();
        let pid_dir = proc_dir.join("424242");
        fs::create_dir_all(pid_dir.join("fd")).unwrap();
        // 19 fields after ')' -> fields[0] = 'S', fields[19] (18th numeric) = starttime
        let stat_line = format!(
            "424242 (vulkan-app) S {}",
            (0..22)
                .map(|i| if i == 18 { "123456" } else { "0" })
                .collect::<Vec<_>>()
                .join(" ")
        );
        fs::write(pid_dir.join("stat"), stat_line).unwrap();
        fs::write(pid_dir.join("comm"), "vulkan-app\n").unwrap();
        symlink("/dev/nvidiactl", pid_dir.join("fd/3")).unwrap();

        let active_snap = reader.snapshot(true);
        assert_eq!(active_snap.gpu_state, "active");
        assert_eq!(active_snap.processes.len(), 1);
        assert_eq!(active_snap.processes[0].pid, 424242);
        assert_eq!(active_snap.processes[0].start_time, 123456);
        assert_eq!(active_snap.processes[0].name, "vulkan-app");

        let summary = battery_summary(&active_snap);
        assert!(summary.contains("BAT0: 85%"));
        assert!(summary.contains("BAT1: 90%"));
    }

    #[test]
    fn desk02_read_trimmed_caps_at_64kib_and_does_not_block_on_fifo() {
        let root = TempDirGuard::new("bounded_nonblock");

        // 1. File larger than 64 KiB must be capped at 64 KiB.
        let big_path = root.path().join("big_telemetry.txt");
        let big_data = "x".repeat(96 * 1024);
        fs::write(&big_path, &big_data).unwrap();
        let trimmed = SessionReader::read_trimmed(&big_path);
        assert_eq!(trimmed.len(), 64 * 1024);

        // 2. FIFO with no writer must return immediately without blocking.
        let fifo_path = root.path().join("telemetry.fifo");
        nix::unistd::mkfifo(&fifo_path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let started = std::time::Instant::now();
        let fifo_out = SessionReader::read_trimmed(&fifo_path);
        assert!(fifo_out.is_empty());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "reading FIFO blocked unexpectedly: {:?}",
            started.elapsed()
        );
    }
}
