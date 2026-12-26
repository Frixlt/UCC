// SPDX-License-Identifier: GPL-3.0-or-later
//! CPU frequency, package temperature, and RAPL energy/power telemetry (`M7.1`).

use crate::cpu::parse_cpu_range_list;
use crate::traits::Sysfs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SUSPEND_GAP_THRESHOLD: Duration = Duration::from_secs(1);

/// Reads `CLOCK_BOOTTIME` on Linux (advances across suspend/S0ix unlike `CLOCK_MONOTONIC`).
#[cfg(target_os = "linux")]
pub(crate) fn read_boottime() -> Option<Duration> {
    // SAFETY: `libc::timespec` is a plain C POD struct where all-zero bits are valid
    // (avoids struct-literal build failures on 32-bit musl time64 padding fields).
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: `ts` is a valid mutable `libc::timespec` pointer for `clock_gettime`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        Some(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    } else {
        None
    }
}

/// Reads monotonic time since boot on Windows via `GetTickCount64` (advances across sleep/S0ix).
#[cfg(windows)]
pub(crate) fn read_boottime() -> Option<Duration> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount64() -> u64;
    }
    // SAFETY: `GetTickCount64` takes no arguments and always succeeds on Windows Vista+.
    let ms = unsafe { GetTickCount64() };
    Some(Duration::from_millis(ms))
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn read_boottime() -> Option<Duration> {
    None
}

/// Returns `true` when `CLOCK_BOOTTIME` advanced more than 1s beyond `CLOCK_MONOTONIC`,
/// indicating a system suspend / S0ix sleep gap between consecutive energy samples.
pub(crate) fn suspend_gap_detected(
    prev_boottime: Option<Duration>,
    curr_boottime: Option<Duration>,
    monotonic_dt: Duration,
) -> bool {
    let (Some(prev_bt), Some(curr_bt)) = (prev_boottime, curr_boottime) else {
        return false;
    };
    let boottime_dt = curr_bt.saturating_sub(prev_bt);
    boottime_dt.saturating_sub(monotonic_dt) > SUSPEND_GAP_THRESHOLD
}

/// Intel RAPL microjoule counter with wrap-around handling across `max_energy_range_uj`.
#[derive(Debug, Clone)]
pub struct RaplEnergyCounter {
    domain_path: PathBuf,
    energy_uj_path: PathBuf,
    prev_energy_uj: Option<u64>,
    prev_time: Option<Instant>,
    prev_boottime: Option<Duration>,
    max_energy_range_uj: Option<u64>,
    max_energy_range_probed: bool,
}

impl RaplEnergyCounter {
    pub fn new(domain_path: impl AsRef<Path>) -> Self {
        let domain_path = domain_path.as_ref().to_path_buf();
        let energy_uj_path = domain_path.join("energy_uj");
        Self {
            domain_path,
            energy_uj_path,
            prev_energy_uj: None,
            prev_time: None,
            prev_boottime: None,
            max_energy_range_uj: None,
            max_energy_range_probed: false,
        }
    }

    pub fn domain_path(&self) -> &Path {
        &self.domain_path
    }

    pub(crate) fn energy_uj_path(&self) -> &Path {
        &self.energy_uj_path
    }

    /// Clears cached RAPL baseline state (used on reset/unbind, resume, or sensor read failure).
    pub fn reset(&mut self) {
        self.prev_energy_uj = None;
        self.prev_time = None;
        self.prev_boottime = None;
        self.max_energy_range_uj = None;
        self.max_energy_range_probed = false;
    }

    /// Reads `energy_uj` and returns average power in Watts since the previous sample (`None` on first sample).
    pub fn sample_power_watts(&mut self, sysfs: &dyn Sysfs, now: Instant) -> Option<f64> {
        self.sample_power_watts_with_boottime(sysfs, now, read_boottime())
    }

    pub(crate) fn sample_power_watts_with_boottime(
        &mut self,
        sysfs: &dyn Sysfs,
        now: Instant,
        boottime: Option<Duration>,
    ) -> Option<f64> {
        let mut curr: Option<u64> = None;
        if sysfs
            .read_with_str(&self.energy_uj_path, &mut |s| {
                curr = s.trim().parse::<u64>().ok();
            })
            .is_err()
        {
            self.reset();
            return None;
        }
        let Some(curr) = curr else {
            self.reset();
            return None;
        };

        if !self.max_energy_range_probed {
            let mut max_range: Option<u64> = None;
            match sysfs.read_with_str(&self.domain_path.join("max_energy_range_uj"), &mut |s| {
                max_range = s.trim().parse::<u64>().ok();
            }) {
                Ok(_) => {
                    self.max_energy_range_uj = max_range;
                    self.max_energy_range_probed = max_range.is_some();
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Do not permanently latch wrap-around off on transient NotFound.
                    self.max_energy_range_probed = false;
                    self.max_energy_range_uj = None;
                }
                Err(_) => {}
            }
        }

        if let Some(t0) = self.prev_time {
            if now <= t0 {
                return None;
            }
        }

        let prev_e = self.prev_energy_uj.replace(curr);
        let prev_t = self.prev_time.replace(now);
        let prev_bt = std::mem::replace(&mut self.prev_boottime, boottime);

        let (Some(prev), Some(t0)) = (prev_e, prev_t) else {
            return None;
        };
        let monotonic_dt = now.saturating_duration_since(t0);
        if suspend_gap_detected(prev_bt, boottime, monotonic_dt) {
            return None;
        }
        let dt_s = monotonic_dt.as_secs_f64();
        if dt_s <= 0.0 || !dt_s.is_finite() {
            return None;
        }

        let delta_uj = if curr >= prev {
            curr - prev
        } else {
            let max_range = self.max_energy_range_uj?;
            if max_range >= prev && curr <= max_range {
                (max_range - prev).saturating_add(curr)
            } else {
                return None;
            }
        };

        let watts = (delta_uj as f64) / 1_000_000.0 / dt_s;
        if watts.is_finite() && (0.0..=1000.0).contains(&watts) {
            Some(watts)
        } else {
            None
        }
    }

    /// Reads a RAPL power limit constraint (`constraint_<idx>_power_limit_uw`) in Watts.
    pub fn read_constraint_watts(
        sysfs: &dyn Sysfs,
        domain_path: &Path,
        constraint_idx: usize,
    ) -> Option<f64> {
        let node = domain_path.join(format!("constraint_{constraint_idx}_power_limit_uw"));
        let uw = sysfs.read(&node).ok()?.trim().parse::<u64>().ok()?;
        Some(uw as f64 / 1_000_000.0)
    }

    /// Reads the highest configured RAPL power limit across constraints `0..=2` (`max_power_uw`,
    /// falling back to `power_limit_uw`), returning Watts.
    pub fn read_max_power_limit_watts(sysfs: &dyn Sysfs, domain_path: &Path) -> Option<f64> {
        const MAX_POWER_FILES: &[&str; 3] = &[
            "constraint_0_max_power_uw",
            "constraint_1_max_power_uw",
            "constraint_2_max_power_uw",
        ];
        const POWER_LIMIT_FILES: &[&str; 3] = &[
            "constraint_0_power_limit_uw",
            "constraint_1_power_limit_uw",
            "constraint_2_power_limit_uw",
        ];
        let mut best_uw: Option<u64> = None;
        for (&max_file, &lim_file) in MAX_POWER_FILES.iter().zip(POWER_LIMIT_FILES.iter()) {
            let max_node = domain_path.join(max_file);
            let val = sysfs
                .read(&max_node)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&uw| uw > 0)
                .or_else(|| {
                    let lim_node = domain_path.join(lim_file);
                    sysfs
                        .read(&lim_node)
                        .ok()
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .filter(|&uw| uw > 0)
                });
            if let Some(uw) = val {
                best_uw = Some(best_uw.map_or(uw, |prev| prev.max(uw)));
            }
        }
        best_uw.map(|uw| uw as f64 / 1_000_000.0)
    }
}

/// CPU telemetry readings using explicit `Option` for missing sensors (sentinels added only at IPC).
#[derive(Debug, Clone)]
pub struct CpuTelemetrySnapshot {
    pub temp_c: Option<f64>,
    pub freq_mhz: Option<u32>,
    pub power_w: Option<f64>,
    pub max_power_limit_w: Option<f64>,
    pub collected_at: Instant,
}

const SENSOR_RETRY_INTERVAL: u32 = 20;

#[derive(Debug, Clone)]
enum TempSensorCache {
    Unprobed,
    Found(Arc<PathBuf>),
    Absent { misses: u32 },
}

/// Discovers and samples CPU package temperature, scaling frequencies, and package RAPL power.
pub struct CpuTelemetryReader {
    sys_root: PathBuf,
    cpu_dir: PathBuf,
    cpu_online_path: PathBuf,
    rapl: Option<RaplEnergyCounter>,
    rapl_absent_misses: Option<u32>,
    max_power_limit_cache: Option<(Option<f64>, u32)>,
    temp_input_path: Mutex<TempSensorCache>,
    freq_paths_cache: Mutex<Option<(String, Arc<[PathBuf]>)>>,
}

impl CpuTelemetryReader {
    pub fn new(sys_root: impl AsRef<Path>) -> Self {
        let sys_root = sys_root.as_ref().to_path_buf();
        let cpu_dir = sys_root.join("sys/devices/system/cpu");
        let cpu_online_path = cpu_dir.join("online");
        Self {
            sys_root,
            cpu_dir,
            cpu_online_path,
            rapl: None,
            rapl_absent_misses: None,
            max_power_limit_cache: None,
            temp_input_path: Mutex::new(TempSensorCache::Unprobed),
            freq_paths_cache: Mutex::new(None),
        }
    }

    /// Resets the cached package RAPL baseline so the next sample establishes a fresh baseline.
    pub fn reset_rapl_baseline(&mut self) {
        if let Some(ref mut rapl) = self.rapl {
            rapl.reset();
        }
        self.max_power_limit_cache = None;
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.sys_root.join(rel.trim_start_matches('/'))
    }

    fn ensure_rapl(&mut self, sysfs: &dyn Sysfs) {
        if self.rapl.is_some() {
            return;
        }
        if let Some(ref mut misses) = self.rapl_absent_misses {
            *misses = misses.saturating_add(1);
            if *misses < SENSOR_RETRY_INTERVAL {
                return;
            }
            self.rapl_absent_misses = None;
        }
        let powercap = self.path("sys/class/powercap");
        let Ok(mut entries) = sysfs.read_dir(&powercap) else {
            self.rapl_absent_misses = Some(0);
            return;
        };
        entries.sort();
        for entry in entries {
            let Some(fname) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.starts_with("intel-rapl:") {
                continue;
            }
            if let Ok(name) = sysfs.read(&entry.join("name")) {
                if name.trim().starts_with("package-") {
                    self.rapl = Some(RaplEnergyCounter::new(entry));
                    self.rapl_absent_misses = None;
                    return;
                }
            }
        }
        self.rapl_absent_misses = Some(0);
    }

    /// Reads average online core frequency in MHz across `cpufreq/scaling_cur_freq` (kHz -> MHz).
    pub fn read_average_freq_mhz(&self, sysfs: &dyn Sysfs) -> Option<u32> {
        let mut sum_khz: u64 = 0;
        let mut count: u64 = 0;

        let mut paths: Option<Arc<[PathBuf]>> = None;
        if sysfs
            .read_with_str(&self.cpu_online_path, &mut |online_raw| {
                let mut guard = self
                    .freq_paths_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let needs_rebuild = match guard.as_ref() {
                    Some((cached_raw, _)) => cached_raw != online_raw,
                    None => true,
                };
                if needs_rebuild {
                    let cpus = parse_cpu_range_list(online_raw);
                    let built: Arc<[PathBuf]> = cpus
                        .into_iter()
                        .map(|cpu_id| {
                            self.cpu_dir
                                .join(format!("cpu{cpu_id}/cpufreq/scaling_cur_freq"))
                        })
                        .collect();
                    *guard = Some((online_raw.to_string(), built));
                }
                paths = guard.as_ref().map(|(_, p)| Arc::clone(p));
            })
            .is_ok()
        {
            if let Some(paths) = paths {
                if !paths.is_empty() {
                    for freq_path in paths.iter() {
                        let _ = sysfs.read_with_str(freq_path, &mut |khz_str| {
                            if let Ok(khz) = khz_str.trim().parse::<u64>() {
                                if khz > 0 {
                                    sum_khz = sum_khz.saturating_add(khz);
                                    count += 1;
                                }
                            }
                        });
                    }
                    return sum_khz
                        .checked_div(count)
                        .and_then(|avg| u32::try_from(avg / 1000).ok());
                }
            }
        }

        let Ok(entries) = sysfs.read_dir(&self.cpu_dir) else {
            return None;
        };

        for entry in entries {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.len() <= 3
                || !name.starts_with("cpu")
                || !name[3..].bytes().all(|b| b.is_ascii_digit())
            {
                continue;
            }
            if let Ok(online) = sysfs.read(&entry.join("online")) {
                if online.trim() != "1" {
                    continue;
                }
            }
            if let Ok(khz_str) = sysfs.read(&entry.join("cpufreq/scaling_cur_freq")) {
                if let Ok(khz) = khz_str.trim().parse::<u64>() {
                    if khz > 0 {
                        sum_khz = sum_khz.saturating_add(khz);
                        count += 1;
                    }
                }
            }
        }

        sum_khz
            .checked_div(count)
            .and_then(|avg| u32::try_from(avg / 1000).ok())
    }

    /// Reads CPU package temperature in Celsius from `coretemp`, `k10temp`, or `zenpower` hwmon nodes.
    pub fn read_package_temp_c(&self, sysfs: &dyn Sysfs) -> Option<f64> {
        let cached_path = {
            let mut guard = self
                .temp_input_path
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut reset_to_unprobed = false;
            let found = match &mut *guard {
                TempSensorCache::Found(path) => Some(Arc::clone(path)),
                TempSensorCache::Absent { misses } => {
                    *misses = misses.saturating_add(1);
                    if *misses < SENSOR_RETRY_INTERVAL {
                        return None;
                    }
                    reset_to_unprobed = true;
                    None
                }
                TempSensorCache::Unprobed => None,
            };
            if reset_to_unprobed {
                *guard = TempSensorCache::Unprobed;
            }
            found
        };
        if let Some(ref path) = cached_path {
            let name_still_valid = path
                .parent()
                .and_then(|dir| sysfs.read(&dir.join("name")).ok())
                .is_some_and(|n| matches!(n.trim(), "coretemp" | "k10temp" | "zenpower"));
            let mut parsed: Option<i64> = None;
            if name_still_valid
                && sysfs
                    .read_with_str(path, &mut |milli_c| {
                        parsed = milli_c.trim().parse::<i64>().ok();
                    })
                    .is_ok()
            {
                if let Some(val) = parsed {
                    if (0..=150_000).contains(&val) {
                        return Some(val as f64 / 1000.0);
                    }
                }
            }
            *self
                .temp_input_path
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = TempSensorCache::Unprobed;
        }

        let hwmon_root = self.path("sys/class/hwmon");
        let Ok(mut entries) = sysfs.read_dir(&hwmon_root) else {
            *self
                .temp_input_path
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = TempSensorCache::Absent { misses: 0 };
            return None;
        };
        entries.sort();

        let mut fallback: Option<(PathBuf, f64)> = None;
        for entry in entries {
            let Ok(name) = sysfs.read(&entry.join("name")) else {
                continue;
            };
            let trimmed = name.trim();
            if !matches!(trimmed, "coretemp" | "k10temp" | "zenpower") {
                continue;
            }
            let label = sysfs
                .read(&entry.join("temp1_label"))
                .ok()
                .map(|s| s.trim().to_string());
            let preferred_match = matches!(label.as_deref(), Some("Tdie" | "Package id 0"));
            if preferred_match {
                let temp_path = entry.join("temp1_input");
                if let Ok(milli_c) = sysfs.read(&temp_path) {
                    if let Ok(val) = milli_c.trim().parse::<i64>() {
                        if (0..=150_000).contains(&val) {
                            *self
                                .temp_input_path
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) =
                                TempSensorCache::Found(Arc::new(temp_path));
                            return Some(val as f64 / 1000.0);
                        }
                    }
                }
            }
            if matches!(trimmed, "k10temp" | "zenpower") && label.as_deref() == Some("Tctl") {
                // On AMD CPUs prefer `Tdie` on temp2..=temp4 over `Tctl` (which may carry an offset).
                for idx in 2..=4u8 {
                    let lbl_path = entry.join(format!("temp{idx}_label"));
                    if sysfs.read(&lbl_path).is_ok_and(|l| l.trim() == "Tdie") {
                        let temp_path = entry.join(format!("temp{idx}_input"));
                        if let Ok(milli_c) = sysfs.read(&temp_path) {
                            if let Ok(val) = milli_c.trim().parse::<i64>() {
                                if (0..=150_000).contains(&val) {
                                    *self
                                        .temp_input_path
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner()) =
                                        TempSensorCache::Found(Arc::new(temp_path));
                                    return Some(val as f64 / 1000.0);
                                }
                            }
                        }
                    }
                }
            }
            // Fall back to temp1_input only when label is absent or explicitly `Tctl`.
            if fallback.is_none() && (label.is_none() || label.as_deref() == Some("Tctl")) {
                let temp_path = entry.join("temp1_input");
                if let Ok(milli_c) = sysfs.read(&temp_path) {
                    if let Ok(val) = milli_c.trim().parse::<i64>() {
                        if (0..=150_000).contains(&val) {
                            fallback = Some((temp_path, val as f64 / 1000.0));
                        }
                    }
                }
            }
        }
        if let Some((temp_path, temp_c)) = fallback {
            *self
                .temp_input_path
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = TempSensorCache::Found(Arc::new(temp_path));
            return Some(temp_c);
        }
        *self
            .temp_input_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = TempSensorCache::Absent { misses: 0 };
        None
    }

    pub fn sample(&mut self, sysfs: &dyn Sysfs, now: Instant) -> CpuTelemetrySnapshot {
        self.ensure_rapl(sysfs);
        let temp_c = self.read_package_temp_c(sysfs);
        let freq_mhz = self.read_average_freq_mhz(sysfs);
        let mut clear_rapl = false;
        let (power_w, max_power_limit_w) = match self.rapl.as_mut() {
            Some(rapl) => {
                let p = rapl.sample_power_watts(sysfs, now);
                let lim = match self.max_power_limit_cache {
                    Some((cached, age)) if age + 1 < SENSOR_RETRY_INTERVAL => {
                        self.max_power_limit_cache = Some((cached, age + 1));
                        cached
                    }
                    _ => {
                        let fresh = RaplEnergyCounter::read_max_power_limit_watts(
                            sysfs,
                            rapl.domain_path(),
                        );
                        self.max_power_limit_cache = Some((fresh, 0));
                        fresh
                    }
                };
                if p.is_none() && !sysfs.exists(rapl.energy_uj_path()) {
                    clear_rapl = true;
                }
                (p, if clear_rapl { None } else { lim })
            }
            None => (None, None),
        };
        if clear_rapl {
            self.rapl = None;
            self.rapl_absent_misses = None;
            self.max_power_limit_cache = None;
        }

        CpuTelemetrySnapshot {
            temp_c,
            freq_mhz,
            power_w,
            max_power_limit_w,
            collected_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::MockSysfs;

    #[test]
    fn suspend_gap_detected_checks_boottime_divergence() {
        assert!(!suspend_gap_detected(
            Some(Duration::from_secs(100)),
            Some(Duration::from_secs(101)),
            Duration::from_secs(1),
        ));
        assert!(!suspend_gap_detected(
            Some(Duration::from_secs(100)),
            Some(Duration::from_secs(102)),
            Duration::from_secs(1),
        ));
        assert!(suspend_gap_detected(
            Some(Duration::from_secs(100)),
            Some(Duration::from_millis(102_001)),
            Duration::from_secs(1),
        ));
        assert!(suspend_gap_detected(
            Some(Duration::from_secs(100)),
            Some(Duration::from_secs(160)),
            Duration::from_secs(1),
        ));
        // Synthetic Instant advancing faster than real CLOCK_BOOTTIME must not false-trigger.
        assert!(!suspend_gap_detected(
            Some(Duration::from_secs(100)),
            Some(Duration::from_millis(100_005)),
            Duration::from_secs(2),
        ));
        assert!(!suspend_gap_detected(
            None,
            Some(Duration::from_secs(200)),
            Duration::from_secs(1),
        ));
    }

    #[test]
    fn rapl_resets_baseline_on_suspend_gap_without_power_spike() {
        let sysfs = MockSysfs::new();
        let domain = PathBuf::from("/sys/class/powercap/intel-rapl:0");
        sysfs.set_file(domain.join("energy_uj"), "10000000\n");
        sysfs.set_file(domain.join("max_energy_range_uj"), "262143328850\n");

        let mut counter = RaplEnergyCounter::new(&domain);
        let t0 = Instant::now();

        // First sample establishes baseline.
        assert_eq!(
            counter.sample_power_watts_with_boottime(&sysfs, t0, Some(Duration::from_secs(100))),
            None
        );

        // Simulate 60s suspend/S0ix gap (boottime +61s, monotonic +1s) with 300J accumulated.
        sysfs.set_file(domain.join("energy_uj"), "310000000\n");
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            counter.sample_power_watts_with_boottime(&sysfs, t1, Some(Duration::from_secs(161))),
            None,
            "suspend gap must suppress bogus power spike and reset baseline"
        );

        // Next normal sample (1s later, +25J) computes 25W from the reset baseline.
        sysfs.set_file(domain.join("energy_uj"), "335000000\n");
        let t2 = t1 + Duration::from_secs(1);
        let watts = counter
            .sample_power_watts_with_boottime(&sysfs, t2, Some(Duration::from_secs(162)))
            .expect("normal post-resume sample");
        assert!((watts - 25.0).abs() < 1e-6, "expected 25.0 W, got {watts}");

        // Explicit reset clears baseline so the next sample returns None.
        counter.reset();
        sysfs.set_file(domain.join("energy_uj"), "355000000\n");
        let t3 = t2 + Duration::from_secs(1);
        assert_eq!(
            counter.sample_power_watts_with_boottime(&sysfs, t3, Some(Duration::from_secs(163))),
            None
        );
    }

    #[test]
    fn rapl_not_found_max_range_retries_on_next_sample() {
        let sysfs = MockSysfs::new();
        let domain = PathBuf::from("/sys/class/powercap/intel-rapl:0");
        sysfs.set_file(domain.join("energy_uj"), "99000000\n");
        let mut counter = RaplEnergyCounter::new(&domain);
        let t0 = Instant::now();
        assert_eq!(
            counter.sample_power_watts_with_boottime(&sysfs, t0, Some(Duration::from_secs(10))),
            None
        );

        // File appears later; next sample must probe it and wrap properly.
        sysfs.set_file(domain.join("max_energy_range_uj"), "100000000\n");
        sysfs.set_file(domain.join("energy_uj"), "5000000\n");
        let t1 = t0 + Duration::from_secs(1);
        let watts = counter
            .sample_power_watts_with_boottime(&sysfs, t1, Some(Duration::from_secs(11)))
            .expect("wrap must succeed after delayed max_energy_range_uj");
        assert!((watts - 6.0).abs() < 1e-6, "expected 6.0 W, got {watts}");
    }

    #[test]
    fn cpu_temp_accepts_zero_c_and_prefers_tdie_over_tctl() {
        let sysfs = MockSysfs::new();
        let hwmon = PathBuf::from("/sys/class/hwmon/hwmon0");
        sysfs.set_file(hwmon.join("name"), "k10temp\n");
        sysfs.set_file(hwmon.join("temp1_label"), "Tctl\n");
        sysfs.set_file(hwmon.join("temp1_input"), "55000\n");
        sysfs.set_file(hwmon.join("temp2_label"), "Tdie\n");
        sysfs.set_file(hwmon.join("temp2_input"), "0\n");

        let reader = CpuTelemetryReader::new("/");
        assert_eq!(reader.read_package_temp_c(&sysfs), Some(0.0));
    }
}
