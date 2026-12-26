// SPDX-License-Identifier: GPL-3.0-or-later

//! Display backlight, brightness control, Fn-Lock discovery, DRM/PRIME, and Display MUX (`ISSUE-19`, `ISSUE-21`).

use super::LiveUccdBackend;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

const BACKLIGHT_RAMP_MAX_WAIT_MS: usize = 250;
const BACKLIGHT_RAMP_POLL_STEP: Duration = Duration::from_millis(5);
const BACKLIGHT_RAMP_MAX_STEP: Duration = Duration::from_millis(40);
const PRIME_SELECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum internal eDP refresh rate exposed during raw EDID fallback when the Display MUX
/// routes the panel through the iGPU / MSHybrid path (`#65`).
const IGPU_EDID_MAX_REFRESH_HZ: i32 = 240;
const EMPTY_DISPLAY_MODES_JSON: &str = r#"{"activeMode":{"refreshRates":[],"xResolution":0,"yResolution":0},"displayModes":[],"displayName":""}"#;

struct BrightnessWriteSeqGuard<'a> {
    seq: &'a std::sync::atomic::AtomicU64,
    armed: bool,
}

impl<'a> BrightnessWriteSeqGuard<'a> {
    fn new(seq: &'a std::sync::atomic::AtomicU64) -> Self {
        Self { seq, armed: true }
    }

    fn finish(mut self) -> u64 {
        self.armed = false;
        self.seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    }
}

impl Drop for BrightnessWriteSeqGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.seq.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl LiveUccdBackend {
    fn is_backlight_internal_connector(name: &str) -> bool {
        name.contains("-eDP-") || name.contains("-LVDS-") || name.contains("-DSI-")
    }

    fn backlight_connector_score(&self, dir: &Path) -> i32 {
        let status = self.sysfs.read(&dir.join("status")).unwrap_or_default();
        let enabled = self.sysfs.read(&dir.join("enabled")).unwrap_or_default();
        if status.trim() == "disconnected" || enabled.trim() == "disabled" {
            return -1;
        }
        if enabled.trim() == "enabled" {
            return 300;
        }
        if status.trim() == "connected" {
            200
        } else {
            100
        }
    }

    fn backlight_topology_score(&self, entry: &Path) -> i32 {
        let canonical = std::fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
        let mut cursor = canonical.as_path();
        loop {
            if self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                return -1;
            }
            if let Some(name) = cursor.file_name().and_then(|n| n.to_str()) {
                if Self::is_backlight_internal_connector(name) {
                    return self.backlight_connector_score(cursor);
                }
            }
            let drm_sub = cursor.join("drm");
            #[allow(clippy::disallowed_methods)] // sysfs drm subdir presence check before read_dir
            if drm_sub.is_dir() {
                let mut best = -1;
                let mut found = false;
                if let Ok(cards) = std::fs::read_dir(&drm_sub) {
                    for card in cards.flatten() {
                        #[allow(clippy::disallowed_methods)]
                        // sysfs drm card subdir check before read_dir
                        if !card.path().is_dir() {
                            continue;
                        }
                        if let Ok(conns) = std::fs::read_dir(card.path()) {
                            for conn in conns.flatten() {
                                if self.cooler_suspending.load(Ordering::SeqCst)
                                    || self.is_domain_poisoned(
                                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                                    )
                                {
                                    return -1;
                                }
                                if let Some(cname) = conn.file_name().to_str() {
                                    if Self::is_backlight_internal_connector(cname) {
                                        found = true;
                                        let conn_score =
                                            self.backlight_connector_score(&conn.path());
                                        if self.cooler_suspending.load(Ordering::SeqCst)
                                            || self.is_domain_poisoned(
                                                ucc_daemon_core::HardwareDomain::SysfsDevice,
                                            )
                                        {
                                            return -1;
                                        }
                                        best = best.max(conn_score);
                                    }
                                }
                            }
                        }
                    }
                }
                if found {
                    return best;
                }
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
        100
    }

    /// Selects best backlight device using `DisplayBacklight.hpp` priority (DRM topology + `raw`>`platform`>`firmware`).
    pub(super) fn discover_backlight_device(&self) -> Option<(PathBuf, i32)> {
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        let bl_dir = self.sys_root.join("sys/class/backlight");
        let Ok(mut entries) = self.sysfs.read_dir(&bl_dir) else {
            return None;
        };
        entries.sort();
        let mut best: Option<(i32, PathBuf, i32)> = None;
        for entry in entries {
            if self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                return None;
            }
            let Ok(max_raw) = self.sysfs.read(&entry.join("max_brightness")) else {
                continue;
            };
            let Ok(max_val) = max_raw.trim().parse::<i32>() else {
                continue;
            };
            if max_val <= 0 || self.sysfs.read(&entry.join("brightness")).is_err() {
                continue;
            }
            let topo = self.backlight_topology_score(&entry);
            if self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            {
                return None;
            }
            if topo < 0 {
                continue;
            }
            let kind = self.sysfs.read(&entry.join("type")).unwrap_or_default();
            let type_bonus = match kind.trim() {
                "raw" => 2,
                "platform" => 1,
                _ => 0,
            };
            let score = topo * 10 + type_bonus;

            match best {
                Some((best_score, _, _)) if score <= best_score => {}
                _ => {
                    best = Some((score, entry, max_val));
                }
            }
        }
        if self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        best.map(|(_, path, max_val)| (path, max_val))
    }

    fn read_backlight_percent(&self, dev: &Path, max_val: i32) -> i32 {
        let raw = self
            .sysfs
            .read(&dev.join("actual_brightness"))
            .or_else(|_| self.sysfs.read(&dev.join("brightness")))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        match raw {
            Some(v) if v >= 0 => {
                let adjusted = v.clamp(0, max_val);
                ((f64::from(adjusted) / f64::from(max_val)) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as i32
            }
            _ => -1,
        }
    }

    pub(super) fn get_display_brightness_impl(&self) -> i32 {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return -1;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return -1;
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return -1;
        }
        let Some((dev, max_val)) = self.discover_backlight_device() else {
            return -1;
        };
        self.read_backlight_percent(&dev, max_val)
    }

    pub(super) fn set_display_brightness_internal(&self, brightness: i32) -> bool {
        self.set_display_brightness_internal_checked(brightness, false)
    }

    pub(super) fn set_display_brightness_internal_checked(
        &self,
        brightness: i32,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        self.set_display_brightness_internal_counted(brightness, allow_during_shutdown_rollback)
            .0
    }

    pub(super) fn set_display_brightness_internal_counted(
        &self,
        brightness: i32,
        allow_during_shutdown_rollback: bool,
    ) -> (bool, u64) {
        let mut own_writes = 0u64;
        let aborted = || {
            let shutdown_aborted = if allow_during_shutdown_rollback {
                self.shutdown_wait_expired.load(Ordering::SeqCst)
            } else {
                self.write_aborted_by_shutdown()
            };
            shutdown_aborted
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if !(0..=100).contains(&brightness) || aborted() {
            return (false, own_writes);
        }
        let Some((dev, max_val)) = self.discover_backlight_device() else {
            return (false, own_writes);
        };
        let brightness_path = dev.join("brightness");
        let prev_raw = self.sysfs.read(&brightness_path).ok();
        if aborted() {
            return (false, own_writes);
        }
        let raw = ((f64::from(brightness) / 100.0) * f64::from(max_val))
            .round()
            .clamp(0.0, f64::from(max_val)) as i32;
        let actual_path = dev.join("actual_brightness");
        let mut has_actual = true;
        if prev_raw
            .as_deref()
            .and_then(|s| s.trim().parse::<i32>().ok())
            == Some(raw)
        {
            match self.sysfs.read(&actual_path) {
                Ok(s) => {
                    if s.trim().parse::<i32>().ok() == Some(raw) {
                        return (true, own_writes);
                    }
                }
                Err(_) => return (true, own_writes),
            }
        }
        self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
        let _write_seq_guard = BrightnessWriteSeqGuard::new(&self.brightness_write_seq);
        own_writes = own_writes.wrapping_add(1);
        let write_ok = self.sysfs.write(&brightness_path, &raw.to_string()).is_ok();
        let expected_seq = _write_seq_guard.finish();
        own_writes = own_writes.wrapping_add(1);
        if !write_ok {
            return (false, own_writes);
        }
        let raw_to_percent = |v: i32| -> i32 {
            let adjusted = v.clamp(0, max_val);
            ((f64::from(adjusted) / f64::from(max_val)) * 100.0)
                .round()
                .clamp(0.0, 100.0) as i32
        };
        let tol = ((100.0 / f64::from(max_val)).ceil() as i32).max(1);
        let deadline = self.clock.now() + Duration::from_millis(BACKLIGHT_RAMP_MAX_WAIT_MS as u64);
        let mut step = BACKLIGHT_RAMP_POLL_STEP;
        loop {
            if aborted() {
                break;
            }
            let read_raw = if has_actual {
                match self.sysfs.read(&actual_path) {
                    Ok(s) => Some(s),
                    Err(_) => {
                        has_actual = false;
                        self.sysfs.read(&brightness_path).ok()
                    }
                }
            } else {
                self.sysfs.read(&brightness_path).ok()
            };
            let actual = match read_raw.and_then(|s| s.trim().parse::<i32>().ok()) {
                Some(v) if v >= 0 => raw_to_percent(v),
                _ => -1,
            };
            if aborted() {
                break;
            }
            if actual < 0 && !self.sysfs.exists(&dev) {
                break;
            }
            if actual >= 0 && (actual - brightness).abs() <= tol {
                return (true, own_writes);
            }
            let now = self.clock.now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(step.min(remaining));
            step = (step * 2).min(BACKLIGHT_RAMP_MAX_STEP);
        }
        if !allow_during_shutdown_rollback
            && !self.shutdown_wait_expired.load(Ordering::SeqCst)
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            if let Some(prev) = prev_raw {
                if self
                    .brightness_write_seq
                    .compare_exchange(
                        expected_seq,
                        expected_seq.wrapping_add(1),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
                {
                    own_writes = own_writes.wrapping_add(1);
                    let _rb_write_seq_guard =
                        BrightnessWriteSeqGuard::new(&self.brightness_write_seq);
                    if let Err(err) = self.sysfs.write(&brightness_path, prev.trim()) {
                        tracing::warn!(
                            path = %brightness_path.display(),
                            error = %err,
                            "failed to restore previous display brightness during rollback"
                        );
                    }
                    drop(_rb_write_seq_guard);
                    own_writes = own_writes.wrapping_add(1);
                }
            }
        }
        (false, own_writes)
    }

    fn parse_drm_mode_line(line: &str) -> Option<(i32, i32, Option<i32>)> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (res_part, hz) = if let Some((left, right)) = trimmed.split_once('@') {
            let hz_num = right
                .trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.')
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v.round() as i32)
                .filter(|&v| (20..=1000).contains(&v));
            (left, hz_num)
        } else {
            (trimmed, None)
        };
        let cleaned = res_part.trim_end_matches(['p', 'i', 'r']);
        let (w_str, h_str) = cleaned.split_once('x')?;
        let w = w_str.parse::<i32>().ok().filter(|&v| v > 0)?;
        let h = h_str.parse::<i32>().ok().filter(|&v| v > 0)?;
        Some((w, h, hz))
    }

    fn parse_edid_dtd(dtd: &[u8]) -> Option<(i32, i32, i32)> {
        if dtd.len() < 18 {
            return None;
        }
        let pclk_10khz = u32::from(u16::from_le_bytes([dtd[0], dtd[1]]));
        if pclk_10khz == 0 {
            return None;
        }
        let h_active = u32::from(dtd[2]) | (u32::from(dtd[4] >> 4) << 8);
        let h_blank = u32::from(dtd[3]) | (u32::from(dtd[4] & 0x0f) << 8);
        let v_active = u32::from(dtd[5]) | (u32::from(dtd[7] >> 4) << 8);
        let v_blank = u32::from(dtd[6]) | (u32::from(dtd[7] & 0x0f) << 8);
        let total = u64::from(h_active.checked_add(h_blank)?)
            .checked_mul(u64::from(v_active.checked_add(v_blank)?))?;
        if h_active == 0 || v_active == 0 || total == 0 {
            return None;
        }
        let hz = ((f64::from(pclk_10khz) * 10_000.0) / total as f64).round() as i32;
        if (20..=1000).contains(&hz) {
            Some((h_active as i32, v_active as i32, hz))
        } else {
            None
        }
    }

    fn parse_displayid_detailed_timing(d: &[u8], pclk_unit_hz: f64) -> Option<(i32, i32, i32)> {
        if d.len() < 20 {
            return None;
        }
        let pclk_raw = u32::from(d[0]) | (u32::from(d[1]) << 8) | (u32::from(d[2]) << 16);
        let pclk = u64::from(pclk_raw) + 1;
        let h_active = u32::from(u16::from_le_bytes([d[4], d[5]])) + 1;
        let h_blank = u32::from(u16::from_le_bytes([d[6], d[7]])) + 1;
        let v_active = u32::from(u16::from_le_bytes([d[12], d[13]])) + 1;
        let v_blank = u32::from(u16::from_le_bytes([d[14], d[15]])) + 1;
        let total = u64::from(h_active + h_blank).checked_mul(u64::from(v_active + v_blank))?;
        if total == 0 {
            return None;
        }
        let hz = ((pclk as f64 * pclk_unit_hz) / total as f64).round() as i32;
        if (20..=1000).contains(&hz) {
            Some((h_active as i32, v_active as i32, hz))
        } else {
            None
        }
    }

    pub(crate) fn parse_edid_refresh_rates(edid: &[u8]) -> Vec<(i32, i32, i32)> {
        let mut out = Vec::new();
        if edid.len() < 128 {
            return out;
        }
        // Base EDID 1.3/1.4: 4 Detailed Timing Descriptors at offsets 54, 72, 90, 108.
        for off in [54usize, 72, 90, 108] {
            if let Some(m) = Self::parse_edid_dtd(&edid[off..off + 18]) {
                out.push(m);
            }
        }
        // Extension blocks (128 bytes each).
        let mut blk_start = 128usize;
        while blk_start + 128 <= edid.len() {
            let blk = &edid[blk_start..blk_start + 128];
            match blk[0] {
                // CEA-861 extension block
                0x02 => {
                    let dtd_start = usize::from(blk[2]);
                    if (4..=127).contains(&dtd_start) {
                        let mut off = dtd_start;
                        while off + 18 <= 127 {
                            if blk[off] == 0 && blk[off + 1] == 0 {
                                break;
                            }
                            if let Some(m) = Self::parse_edid_dtd(&blk[off..off + 18]) {
                                out.push(m);
                            }
                            off += 18;
                        }
                    }
                }
                // DisplayID 1.3 / 2.0 extension block
                0x70 => {
                    let payload_len = usize::from(blk[2]).min(121);
                    let payload_end = (5 + payload_len).min(127);
                    let mut off = 5usize;
                    while off + 3 <= payload_end {
                        let tag = blk[off];
                        let len = usize::from(blk[off + 2]);
                        let data_start = off + 3;
                        let data_end = data_start.saturating_add(len).min(payload_end);
                        match tag {
                            // Type I Detailed Timing (DisplayID 1.3: 10 kHz units, 20 bytes/entry)
                            0x03 => {
                                let mut p = data_start;
                                while p + 20 <= data_end {
                                    if let Some(m) = Self::parse_displayid_detailed_timing(
                                        &blk[p..p + 20],
                                        10_000.0,
                                    ) {
                                        out.push(m);
                                    }
                                    p += 20;
                                }
                            }
                            // Type VII Detailed Timing (DisplayID 2.0: 1 kHz units, 20 bytes/entry)
                            0x22 => {
                                let mut p = data_start;
                                while p + 20 <= data_end {
                                    if let Some(m) = Self::parse_displayid_detailed_timing(
                                        &blk[p..p + 20],
                                        1_000.0,
                                    ) {
                                        out.push(m);
                                    }
                                    p += 20;
                                }
                            }
                            _ => {}
                        }
                        if data_end <= off {
                            break;
                        }
                        off = data_end;
                    }
                }
                _ => {}
            }
            blk_start += 128;
        }
        out
    }

    fn read_connector_edid_bytes(path: &Path) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(
                (nix::fcntl::OFlag::O_NONBLOCK
                    | nix::fcntl::OFlag::O_CLOEXEC
                    | nix::fcntl::OFlag::O_NOFOLLOW
                    | nix::fcntl::OFlag::O_NOCTTY)
                    .bits(),
            );
        }
        #[allow(clippy::disallowed_methods)] // O_NOFOLLOW sysfs read wrapper
        let file = opts.open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut buf = Vec::with_capacity(256);
        file.take(4096).read_to_end(&mut buf).ok()?;
        if buf.len() >= 128 {
            Some(buf)
        } else {
            None
        }
    }

    pub(super) fn get_display_modes_json_impl(&self) -> String {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return EMPTY_DISPLAY_MODES_JSON.to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return EMPTY_DISPLAY_MODES_JSON.to_string();
        };
        if sysfs_blocked() {
            return EMPTY_DISPLAY_MODES_JSON.to_string();
        }
        let drm_dir = self.sys_root.join("sys/class/drm");
        let Ok(mut entries) = self.sysfs.read_dir(&drm_dir) else {
            return EMPTY_DISPLAY_MODES_JSON.to_string();
        };
        entries.sort();

        let mut internal: Vec<(String, String, PathBuf)> = Vec::new();
        let mut external: Vec<(String, String, PathBuf)> = Vec::new();
        for entry in entries {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("card") {
                continue;
            }
            let Some((card_name, conn_name)) = name.split_once('-') else {
                continue;
            };
            let is_internal = conn_name.starts_with("eDP")
                || conn_name.starts_with("LVDS")
                || conn_name.starts_with("DSI");
            let item = (card_name.to_string(), conn_name.to_string(), entry);
            if is_internal {
                internal.push(item);
            } else {
                external.push(item);
            }
        }

        for (not_internal, tier) in [(false, internal), (true, external)] {
            let ordered: Vec<(String, String, PathBuf)> = if tier.len() > 1 {
                let mut keyed: Vec<(bool, String, String, PathBuf)> = tier
                    .into_iter()
                    .map(|(card_name, conn_name, entry)| {
                        let is_disabled = self
                            .sysfs
                            .read(&entry.join("enabled"))
                            .ok()
                            .is_some_and(|e| e.trim().eq_ignore_ascii_case("disabled"));
                        (is_disabled, card_name, conn_name, entry)
                    })
                    .collect();
                keyed.sort_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.1.cmp(&b.1))
                });
                keyed
                    .into_iter()
                    .map(|(_, card, name, entry)| (card, name, entry))
                    .collect()
            } else {
                tier
            };

            for (card_name, display_name, entry) in ordered {
                let Ok(status) = self.sysfs.read(&entry.join("status")) else {
                    continue;
                };
                if status.trim() != "connected" {
                    continue;
                }

                // #65: Prefer authoritative compositor-enumerated modes (e.g., Hyprland) if staged,
                // then live non-probing Linux DRM KMS connector/CRTC modes, then sysfs `modes` +
                // Display-MUX-filtered EDID fallback so rates unavailable on the active GPU are never offered.
                let compositor_info = self.query_compositor_modes(&display_name);
                let mut mode_source = "drm";
                let mut active = self
                    .sysfs
                    .read(&entry.join("mode"))
                    .ok()
                    .and_then(|m| Self::parse_drm_mode_line(&m));

                let mut order: Vec<(i32, i32)> = Vec::new();
                let mut grouped: BTreeMap<(i32, i32), Vec<i32>> = BTreeMap::new();
                let mut resolved_from_compositor = false;

                if let Some((comp_active, comp_modes)) = compositor_info {
                    if !comp_modes.is_empty() {
                        mode_source = "compositor";
                        resolved_from_compositor = true;
                        order.reserve(comp_modes.len());
                        for ((w, h), mut rates) in comp_modes {
                            rates.sort_unstable_by(|a, b| b.cmp(a));
                            rates.dedup();
                            order.push((w, h));
                            grouped.insert((w, h), rates);
                        }
                        order.sort_unstable_by(|a, b| {
                            (i64::from(b.0) * i64::from(b.1))
                                .cmp(&(i64::from(a.0) * i64::from(a.1)))
                                .then_with(|| b.0.cmp(&a.0))
                        });
                    }
                    if let Some((cw, ch, chz)) = comp_active {
                        active = Some((cw, ch, Some(chz)));
                    }
                }

                if !resolved_from_compositor {
                    let kms_info = ucc_hardware::drm_kms::query_drm_kms_connector_modes(
                        &self.sys_root,
                        self.sysfs.as_ref(),
                        &card_name,
                        &display_name,
                    );
                    if let Some(kms) = kms_info {
                        if let Some(am) = kms.active_mode {
                            active = Some((am.width, am.height, Some(am.refresh_hz)));
                        }
                        if !kms.modes.is_empty() {
                            let (kms_order, kms_grouped) =
                                ucc_hardware::drm_kms::group_drm_kms_modes(&kms.modes);
                            order = kms_order;
                            grouped = kms_grouped;
                            mode_source = "drm";
                        }
                    }
                }

                if order.is_empty() {
                    if let Ok(modes_raw) = self.sysfs.read(&entry.join("modes")) {
                        for line in modes_raw.lines() {
                            if let Some((w, h, hz_opt)) = Self::parse_drm_mode_line(line) {
                                let rates = grouped.entry((w, h)).or_insert_with(|| {
                                    order.push((w, h));
                                    Vec::new()
                                });
                                if let Some(hz) = hz_opt {
                                    if !rates.contains(&hz) {
                                        rates.push(hz);
                                    }
                                }
                            }
                        }
                        if !order.is_empty() {
                            let missing_resolutions: std::collections::BTreeSet<(i32, i32)> =
                                grouped
                                    .iter()
                                    .filter(|(_, rates)| rates.is_empty())
                                    .map(|(res, _)| *res)
                                    .collect();
                            if !missing_resolutions.is_empty() {
                                if let Some(edid_bytes) =
                                    Self::read_connector_edid_bytes(&entry.join("edid"))
                                {
                                    let mux_state = if !not_internal
                                        && !self.write_aborted_by_shutdown()
                                        && !self.is_ec_poisoned()
                                        && !self.cooler_suspending.load(Ordering::SeqCst)
                                    {
                                        self.platform.read_mux_state().ok()
                                    } else {
                                        None
                                    };
                                    let edid_rates = Self::filter_edid_refresh_rates_for_mux(
                                        Self::parse_edid_refresh_rates(&edid_bytes),
                                        mux_state,
                                    );
                                    let mut used_edid = false;
                                    for (ew, eh, ehz) in edid_rates {
                                        if missing_resolutions.contains(&(ew, eh)) {
                                            if let Some(rates) = grouped.get_mut(&(ew, eh)) {
                                                if !rates.contains(&ehz) {
                                                    rates.push(ehz);
                                                    used_edid = true;
                                                }
                                            }
                                        }
                                    }
                                    if used_edid {
                                        mode_source = "edid_fallback";
                                    }
                                }
                            }
                            for rates in grouped.values_mut() {
                                rates.sort_unstable_by(|a, b| b.cmp(a));
                            }
                        }
                    }
                }

                if order.is_empty() {
                    continue;
                }
                let active_json = match active {
                    Some((aw, ah, Some(ahz))) => json!({
                        "xResolution": aw,
                        "yResolution": ah,
                        "refreshRates": [ahz],
                    }),
                    Some((aw, ah, None)) => json!({
                        "xResolution": aw,
                        "yResolution": ah,
                        "refreshRates": [],
                    }),
                    None => json!({
                        "xResolution": 0,
                        "yResolution": 0,
                        "refreshRates": [],
                    }),
                };
                let display_modes: Vec<Value> = order
                    .into_iter()
                    .map(|(w, h)| {
                        let rates = grouped.remove(&(w, h)).unwrap_or_default();
                        json!({
                            "xResolution": w,
                            "yResolution": h,
                            "refreshRates": rates,
                        })
                    })
                    .collect();
                return json!({
                    "displayName": display_name,
                    "activeMode": active_json,
                    "displayModes": display_modes,
                    "modeSource": mode_source,
                })
                .to_string();
            }
        }
        EMPTY_DISPLAY_MODES_JSON.to_string()
    }

    /// Parses compositor monitor JSON (e.g., `hyprctl monitors -j` or fixture file
    /// `/run/ucc/compositor_modes.json`) for `connector_name`, returning
    /// `(active_mode, grouped_modes)` (`#65`).
    #[allow(clippy::type_complexity)]
    fn parse_compositor_modes_json(
        raw: &str,
        connector_name: &str,
    ) -> Option<(Option<(i32, i32, i32)>, BTreeMap<(i32, i32), Vec<i32>>)> {
        let val: Value = serde_json::from_str(raw).ok()?;
        let monitors = val.as_array()?;
        for mon in monitors {
            let Some(name) = mon.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !name.eq_ignore_ascii_case(connector_name) {
                continue;
            }
            let active = match (
                mon.get("width")
                    .and_then(Value::as_i64)
                    .and_then(|w| i32::try_from(w).ok()),
                mon.get("height")
                    .and_then(Value::as_i64)
                    .and_then(|h| i32::try_from(h).ok()),
                mon.get("refreshRate").and_then(Value::as_f64),
            ) {
                (Some(w), Some(h), Some(hz)) if w > 0 && h > 0 && hz.is_finite() => {
                    let hz_i = hz.round() as i32;
                    (20..=1000).contains(&hz_i).then_some((w, h, hz_i))
                }
                _ => None,
            };
            let mut grouped: BTreeMap<(i32, i32), Vec<i32>> = BTreeMap::new();
            if let Some(avail) = mon.get("availableModes").and_then(Value::as_array) {
                for item in avail {
                    if let Some(s) = item.as_str() {
                        // Format: "2560x1600@240.00Hz" or "2560x1600@60Hz"
                        let cleaned = s.trim().trim_end_matches(['H', 'h', 'Z', 'z', ' ']);
                        if let Some((res, hz_part)) = cleaned.split_once('@') {
                            if let Some((w_s, h_s)) = res.split_once('x') {
                                if let (Ok(w), Ok(h), Ok(hz_f)) = (
                                    w_s.parse::<i32>(),
                                    h_s.parse::<i32>(),
                                    hz_part.parse::<f64>(),
                                ) {
                                    if hz_f.is_finite() {
                                        let hz = hz_f.round() as i32;
                                        if w > 0 && h > 0 && (20..=1000).contains(&hz) {
                                            let rates = grouped.entry((w, h)).or_default();
                                            if !rates.contains(&hz) {
                                                rates.push(hz);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            return Some((active, grouped));
        }
        None
    }

    /// Returns the maximum EDID fallback refresh rate allowed for the active Display MUX route,
    /// filtering dGPU-only high refresh rates (e.g., 300 Hz) while iGPU / MSHybrid is active (`#65`).
    fn edid_max_refresh_hz_for_mux(mux: Option<ucc_hardware::MuxState>) -> Option<i32> {
        let mux = mux?;
        let igpu_limited = mux.active_gpu == ucc_hardware::MuxActiveGpu::Igpu
            || (mux.active_gpu != ucc_hardware::MuxActiveGpu::Dgpu
                && matches!(
                    mux.boot_mode,
                    ucc_hardware::MuxBootMode::MsHybrid | ucc_hardware::MuxBootMode::IgpuOnly
                ));
        if igpu_limited {
            Some(IGPU_EDID_MAX_REFRESH_HZ)
        } else {
            None
        }
    }

    fn filter_edid_refresh_rates_for_mux(
        rates: Vec<(i32, i32, i32)>,
        mux: Option<ucc_hardware::MuxState>,
    ) -> Vec<(i32, i32, i32)> {
        let Some(max_hz) = Self::edid_max_refresh_hz_for_mux(mux) else {
            return rates;
        };
        rates
            .into_iter()
            .filter(|&(_, _, hz)| hz <= max_hz)
            .collect()
    }

    #[allow(clippy::type_complexity)]
    fn query_compositor_modes(
        &self,
        connector_name: &str,
    ) -> Option<(Option<(i32, i32, i32)>, BTreeMap<(i32, i32), Vec<i32>>)> {
        let fixture_path = self.sys_root.join("run/ucc/compositor_modes.json");
        if let Ok(raw) = self.sysfs.read(&fixture_path) {
            if let Some(parsed) = Self::parse_compositor_modes_json(&raw, connector_name) {
                return Some(parsed);
            }
        }
        None
    }

    pub(super) fn get_is_x11_impl(&self) -> bool {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if !sysfs_blocked() {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                if !sysfs_blocked() {
                    let sessions_dir = self.sys_root.join("run/systemd/sessions");
                    if let Ok(mut entries) = self.sysfs.read_dir(&sessions_dir) {
                        entries.sort();
                        for entry in entries {
                            if sysfs_blocked() {
                                break;
                            }
                            if entry
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.ends_with(".ref"))
                            {
                                continue;
                            }
                            let Ok(content) = self.sysfs.read(&entry) else {
                                continue;
                            };
                            let mut active = false;
                            let mut session_type = None::<String>;
                            for line in content.lines() {
                                let line = line.trim();
                                if let Some(val) = line.strip_prefix("ACTIVE=") {
                                    active |= val.trim() == "1";
                                } else if let Some(val) = line.strip_prefix("STATE=") {
                                    active |= val.trim() == "active";
                                } else if let Some(val) = line.strip_prefix("TYPE=") {
                                    session_type = Some(val.trim().to_ascii_lowercase());
                                }
                            }
                            if active {
                                match session_type.as_deref() {
                                    Some("x11") => return true,
                                    Some("wayland") => return false,
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }

        let session = std::env::var("XDG_SESSION_TYPE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if session == "wayland" {
            return false;
        }
        if session == "x11" {
            return true;
        }
        std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
    }

    fn is_safe_drm_port(port: &str) -> bool {
        !port.is_empty() && !port.contains("..") && !port.contains('/') && !port.contains('\\')
    }

    fn configured_ycbcr_targets(&self) -> Vec<(i32, String)> {
        let ycbcr = self.read_rw(&self.settings).ycbcr420_workaround.clone();
        let Some(entries) = ycbcr else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.into_iter().enumerate() {
            let default_card = idx as i32;
            match entry {
                ucc_config::YCbCrWorkaroundEntry::Map(map) => {
                    for port in map.into_keys() {
                        out.push((default_card, port));
                    }
                }
                ucc_config::YCbCrWorkaroundEntry::Port { port, .. } => {
                    out.push((0, port));
                }
                ucc_config::YCbCrWorkaroundEntry::Card { card, ports } => {
                    for item in ports {
                        if let Some(p) = item.as_str() {
                            out.push((card, p.to_string()));
                        } else if let Some(obj) = item.as_object() {
                            if let Some(p) = obj.get("port").and_then(|v| v.as_str()) {
                                out.push((card, p.to_string()));
                            } else {
                                for k in obj.keys() {
                                    out.push((card, k.clone()));
                                }
                            }
                        }
                    }
                }
                ucc_config::YCbCrWorkaroundEntry::String(port) => {
                    out.push((0, port));
                }
            }
        }
        out
    }

    pub(super) fn get_force_yuv420_output_switch_available_impl(&self) -> bool {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return false;
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return false;
        };
        if sysfs_blocked() {
            return false;
        }
        let targets = self.configured_ycbcr_targets();
        if !targets.is_empty() {
            return targets.into_iter().any(|(card, port)| {
                Self::is_safe_drm_port(&port)
                    && (self.sysfs.exists(&self.sys_root.join(format!(
                        "sys/kernel/debug/dri/{card}/{port}/force_yuv420_output"
                    ))) || self.sysfs.exists(&self.sys_root.join(format!(
                        "sys/class/drm/card{card}-{port}/force_yuv420_output"
                    ))))
            });
        }

        let dri_dir = self.sys_root.join("sys/kernel/debug/dri");
        if let Ok(cards) = self.sysfs.read_dir(&dri_dir) {
            for card_dir in cards {
                if let Ok(ports) = self.sysfs.read_dir(&card_dir) {
                    if ports
                        .into_iter()
                        .any(|port_dir| self.sysfs.exists(&port_dir.join("force_yuv420_output")))
                    {
                        return true;
                    }
                }
            }
        }

        let drm_dir = self.sys_root.join("sys/class/drm");
        let Ok(entries) = self.sysfs.read_dir(&drm_dir) else {
            return false;
        };
        entries
            .into_iter()
            .any(|entry| self.sysfs.exists(&entry.join("force_yuv420_output")))
    }

    fn map_prime_token(token: &str) -> Option<String> {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(match trimmed.to_ascii_lowercase().as_str() {
            "nvidia" | "on" => "dGPU".to_string(),
            "intel" | "off" => "iGPU".to_string(),
            "on-demand" => "on-demand".to_string(),
            _ => "off".to_string(),
        })
    }

    pub(super) fn get_mux_state_json_impl(&self) -> String {
        let supports_dds = self.mux_supports_dds;
        let supported_modes: &[&str] = if supports_dds {
            &["dynamic", "dgpu_only", "igpu_only", "mshybrid"]
        } else {
            &["dgpu_only", "igpu_only", "mshybrid"]
        };
        let writable = !ucc_config::is_read_only_preview()
            && !self.is_vendor_unsupported()
            && !self.is_ec_poisoned()
            && !self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            && !self.write_aborted_by_shutdown()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.is_tx_journal_blocked()
            && self.allows_runtime_mutation()
            && self.platform.is_available();
        let ec_blocked = || {
            self.write_aborted_by_shutdown()
                || self.is_ec_poisoned()
                || self.cooler_suspending.load(Ordering::SeqCst)
        };
        let _op_guard = if ec_blocked() {
            None
        } else {
            self.enter_worker_hw_op()
        };
        let mux_res = if _op_guard.is_none() || ec_blocked() {
            Err(ucc_hardware::PlatformError::Unavailable)
        } else {
            self.platform.read_mux_state()
        };
        match mux_res {
            Ok(mux) => {
                let pending = {
                    let mut guard = self.lock_mutex(&self.pending_mux_boot_mode);
                    if guard.is_some_and(|p| p.mode == mux.boot_mode) {
                        *guard = None;
                    }
                    let tracked = *guard;
                    drop(guard);
                    // Keep GetMuxStateJSON read-only with respect to `pending_mux_boot_mode` so an
                    // unverified OEM byte never poisons `prev_pending` in `set_mux_boot_mode_impl`.
                    tracked.or_else(|| {
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                        {
                            return None;
                        }
                        ucc_hardware::read_uniwill_oem_mux_mode(&self.sys_root).and_then(
                            |oem_mode| {
                                (!ucc_hardware::oem_mux_mode_matches_boot_mode(
                                    oem_mode,
                                    mux.boot_mode,
                                ))
                                .then_some(
                                    super::PendingMuxChange {
                                        mode: oem_mode,
                                        cold_reboot_required: false,
                                    },
                                )
                            },
                        )
                    })
                };
                serde_json::json!({
                    "available": true,
                    "activeGpu": mux.active_gpu.as_str(),
                    "bootMode": mux.boot_mode.as_str(),
                    "pendingBootMode": pending.map(|p| p.mode.as_str()),
                    "coldRebootRequired": pending.is_some_and(|p| p.cold_reboot_required),
                    "supportsDds": supports_dds,
                    "writable": writable,
                    "firmwareManaged": false,
                    "supportedModes": supported_modes,
                })
                .to_string()
            }
            Err(_) => serde_json::json!({
                "available": false,
                "supportsDds": supports_dds,
                "writable": false,
                "firmwareManaged": false,
                "supportedModes": [],
            })
            .to_string(),
        }
    }

    pub(super) fn set_mux_boot_mode_impl(&self, mode: &str) -> bool {
        if ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.write_aborted_by_shutdown()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let parsed = match mode.trim().to_ascii_lowercase().as_str() {
            "dynamic" => {
                if !self.mux_supports_dds {
                    tracing::warn!("Rejecting MUX boot mode 'dynamic' on non-DDS chassis");
                    return false;
                }
                ucc_hardware::MuxBootMode::Dynamic
            }
            "dgpu_only" => ucc_hardware::MuxBootMode::DgpuOnly,
            "igpu_only" => ucc_hardware::MuxBootMode::IgpuOnly,
            "mshybrid" => ucc_hardware::MuxBootMode::MsHybrid,
            _ => return false,
        };
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let prev_boot_mode = self.platform.read_mux_state().ok().map(|m| m.boot_mode);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let prev_pending_change = *self.lock_mutex(&self.pending_mux_boot_mode);
        let platform_change_pending = prev_pending_change.is_some_and(|p| p.cold_reboot_required);
        let prev_efi_pending = prev_pending_change
            .filter(|p| !p.cold_reboot_required)
            .map(|p| p.mode);

        if !platform_change_pending {
            match ucc_hardware::try_write_uniwill_oem_mux_mode(
                &self.sys_root,
                parsed,
                prev_boot_mode,
                prev_efi_pending,
            ) {
                Ok(
                    outcome @ (ucc_hardware::UniwillOemMuxWriteOutcome::Written
                    | ucc_hardware::UniwillOemMuxWriteOutcome::Unchanged),
                ) => {
                    tracing::info!(
                        mode = %parsed.as_str(),
                        "Display MUX boot mode staged via Uniwill OemMagicVariable EFI path"
                    );
                    let is_unchanged =
                        matches!(outcome, ucc_hardware::UniwillOemMuxWriteOutcome::Unchanged);
                    let preserve_existing_pending = prev_boot_mode != Some(parsed)
                        && is_unchanged
                        && prev_efi_pending == Some(parsed);
                    if !preserve_existing_pending {
                        let matches_boot_mode = match prev_boot_mode {
                            Some(prev) if prev == parsed => true,
                            Some(prev) if is_unchanged && prev_efi_pending != Some(parsed) => {
                                ucc_hardware::oem_mux_mode_matches_boot_mode(parsed, prev)
                            }
                            _ => false,
                        };
                        let mut guard = self.lock_mutex(&self.pending_mux_boot_mode);
                        *guard = if matches_boot_mode {
                            None
                        } else {
                            Some(super::PendingMuxChange {
                                mode: parsed,
                                cold_reboot_required: false,
                            })
                        };
                    }
                    {
                        let mut cache = self.lock_mutex(&self.prime_state_cache);
                        self.prime_state_cache_gen.fetch_add(1, Ordering::SeqCst);
                        *cache = None;
                    }
                    return true;
                }
                Ok(ucc_hardware::UniwillOemMuxWriteOutcome::NotApplicable) => {}
                Err(err) => {
                    tracing::warn!(
                        mode = %parsed.as_str(),
                        error = %err,
                        "Uniwill OemMagicVariable MUX write failed; falling back to platform backend"
                    );
                }
            }
        }

        drop(_reconcile_guard);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::Ec,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return false;
                }
                let latest_prev_boot_mode =
                    self.platform.read_mux_state().ok().map(|m| m.boot_mode);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return false;
                }
                match self.platform.set_mux_boot_mode(parsed) {
                    Ok(()) => {
                        {
                            let mut guard = self.lock_mutex(&self.pending_mux_boot_mode);
                            *guard = match latest_prev_boot_mode {
                                Some(prev) if prev == parsed => None,
                                _ => Some(super::PendingMuxChange {
                                    mode: parsed,
                                    cold_reboot_required: true,
                                }),
                            };
                        }
                        {
                            let mut cache = self.lock_mutex(&self.prime_state_cache);
                            self.prime_state_cache_gen.fetch_add(1, Ordering::SeqCst);
                            *cache = None;
                        }
                        true
                    }
                    Err(err) => {
                        tracing::warn!(mode = %mode.trim(), error = %err, "Failed to set MUX boot mode");
                        false
                    }
                }
            },
        )
        .unwrap_or(false)
    }

    pub(super) fn get_prime_state_impl(&self) -> String {
        const PRIME_STATE_CACHE_TTL: Duration = Duration::from_secs(10);
        let cache_gen = {
            let cache = self.lock_mutex(&self.prime_state_cache);
            if let Some((cached_at, ref val)) = *cache {
                if self.clock.elapsed_since(cached_at) < PRIME_STATE_CACHE_TTL {
                    return val.clone();
                }
            }
            self.prime_state_cache_gen.load(Ordering::SeqCst)
        };
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return "-1".to_string();
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return "-1".to_string();
        };
        if sysfs_blocked() {
            return "-1".to_string();
        }
        let prime_cmd = if self.sys_root == Path::new("/") {
            [
                PathBuf::from("/usr/bin/prime-select"),
                PathBuf::from("/sbin/prime-select"),
                PathBuf::from("/run/current-system/sw/bin/prime-select"),
            ]
            .into_iter()
            .find(|p| {
                // RATIONALE: checks existence of fixed root-owned system prime-select binary path.
                #[allow(clippy::disallowed_methods)]
                {
                    p.is_file()
                }
            })
        } else {
            [
                self.sys_root.join("usr/bin/prime-select"),
                self.sys_root.join("sbin/prime-select"),
                self.sys_root.join("bin/prime-select"),
                self.sys_root.join("run/current-system/sw/bin/prime-select"),
            ]
            .into_iter()
            .find(|p| {
                #[allow(clippy::disallowed_methods)] // static prime-select binary lookup
                {
                    p.is_file()
                }
            })
        };
        if let Some(cmd) = prime_cmd {
            let mut prime_cmd_failed = false;
            match std::process::Command::new(cmd)
                .arg("query")
                .env_remove("LD_PRELOAD")
                .env_remove("LD_LIBRARY_PATH")
                .env_remove("LD_AUDIT")
                .env_remove("PYTHONPATH")
                .env_remove("PYTHONHOME")
                .env(
                    "PATH",
                    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                )
                .env("LANG", "C")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    const MAX_PRIME_SELECT_STDOUT_BYTES: u64 = 64 * 1024;
                    use crate::backend::READER_DRAIN_TIMEOUT;
                    let reader = child.stdout.take().and_then(|stdout| {
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        std::thread::Builder::new()
                            .name("prime-select-read".into())
                            .spawn(move || {
                                let mut buf = Vec::new();
                                let mut limited =
                                    std::io::Read::take(stdout, MAX_PRIME_SELECT_STDOUT_BYTES);
                                let _ = std::io::Read::read_to_end(&mut limited, &mut buf);
                                drop(limited);
                                let _ = tx.send(buf);
                            })
                            .map_err(|err| {
                                tracing::warn!(
                                    worker = "prime-select-read",
                                    error = %err,
                                    "Failed to spawn stdout reader thread"
                                );
                            })
                            .ok()
                            .map(|handle| (handle, rx))
                    });
                    let deadline = self.clock.now() + PRIME_SELECT_TIMEOUT;
                    let mut exit_status = None;
                    loop {
                        match child.try_wait() {
                            Ok(Some(status)) => {
                                exit_status = Some(status);
                                break;
                            }
                            Ok(None) => {
                                if sysfs_blocked() {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    return "-1".to_string();
                                }
                                if self.clock.now() >= deadline {
                                    prime_cmd_failed = true;
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            Err(_) => {
                                prime_cmd_failed = true;
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                        }
                    }
                    // Only collect stdout when the child exited normally, and bound the wait so a
                    // grandchild holding the pipe fd open cannot block forever on `handle.join()`.
                    let stdout_bytes = if exit_status.is_some() {
                        let drained = super::drain_reader_thread(
                            "prime-select",
                            reader,
                            READER_DRAIN_TIMEOUT,
                        );
                        if drained.is_none() {
                            prime_cmd_failed = true;
                        }
                        drained
                    } else {
                        drop(reader);
                        None
                    };
                    if let (Some(status), Some(bytes)) = (exit_status, stdout_bytes) {
                        if status.success() {
                            let stdout = String::from_utf8_lossy(&bytes);
                            if let Some(mapped) = Self::map_prime_token(&stdout) {
                                if !sysfs_blocked() {
                                    let mut cache = self.lock_mutex(&self.prime_state_cache);
                                    if self.prime_state_cache_gen.load(Ordering::SeqCst)
                                        == cache_gen
                                    {
                                        *cache = Some((self.clock.now(), mapped.clone()));
                                    }
                                }
                                return mapped;
                            }
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "Failed to spawn prime-select");
                    prime_cmd_failed = true;
                }
            }
            if prime_cmd_failed {
                if sysfs_blocked() {
                    return "-1".to_string();
                }
                let prime_file = self.sys_root.join("etc/prime-discrete");
                if let Ok(raw) = self.sysfs.read(&prime_file) {
                    return Self::map_prime_token(&raw).unwrap_or_else(|| "-1".to_string());
                }
                return "-1".to_string();
            }
        }
        if sysfs_blocked() {
            return "-1".to_string();
        }
        let prime_file = self.sys_root.join("etc/prime-discrete");
        let (result, should_cache) = if let Ok(raw) = self.sysfs.read(&prime_file) {
            (
                Self::map_prime_token(&raw).unwrap_or_else(|| "-1".to_string()),
                // Keep non-root mock sysfs `/etc/prime-discrete` uncached so tests that mutate
                // `etc/prime-discrete` between consecutive calls observe live changes.
                self.sys_root == Path::new("/"),
            )
        } else {
            ("-1".to_string(), true)
        };
        if should_cache && !sysfs_blocked() {
            let mut cache = self.lock_mutex(&self.prime_state_cache);
            if self.prime_state_cache_gen.load(Ordering::SeqCst) == cache_gen {
                *cache = Some((self.clock.now(), result.clone()));
            }
        }
        result
    }
}

#[cfg(test)]
mod edid_tests {
    use super::*;

    #[test]
    fn parses_base_edid_60hz_and_displayid_240hz_for_2560x1600() {
        let mut edid = vec![0u8; 256];
        // Base EDID DTD at offset 54: 2560x1600 @ 60 Hz (hblank=160 -> 2720, vblank=52 -> 1652, pclk=269.61 MHz -> 26961)
        let dtd = &mut edid[54..72];
        dtd[0..2].copy_from_slice(&26961u16.to_le_bytes());
        dtd[2] = (2560 & 0xff) as u8;
        dtd[3] = (160 & 0xff) as u8;
        dtd[4] = (((2560 >> 8) as u8) << 4) | ((160 >> 8) as u8);
        dtd[5] = (1600 & 0xff) as u8;
        dtd[6] = (52 & 0xff) as u8;
        dtd[7] = (((1600 >> 8) as u8) << 4) | ((52 >> 8) as u8);

        // Extension block 1: DisplayID 2.0 (tag 0x70) with Type VII Detailed Timing (tag 0x22) for 2560x1600 @ 240 Hz
        // total = 2720 * 1652 = 4_493_440; 240 Hz => pclk = 1_078_426 kHz (stored as pclk - 1)
        let ext = &mut edid[128..256];
        ext[0] = 0x70;
        ext[1] = 0x20;
        ext[2] = 23; // payload len (3-byte block header + 20-byte descriptor)
        ext[5] = 0x22; // Type VII Detailed Timing (1 kHz units)
        ext[6] = 0x00;
        ext[7] = 20;
        let desc = &mut ext[8..28];
        let pclk_val: u32 = 1_078_426 - 1;
        desc[0] = (pclk_val & 0xff) as u8;
        desc[1] = ((pclk_val >> 8) & 0xff) as u8;
        desc[2] = ((pclk_val >> 16) & 0xff) as u8;
        desc[4..6].copy_from_slice(&(2560u16 - 1).to_le_bytes());
        desc[6..8].copy_from_slice(&(160u16 - 1).to_le_bytes());
        desc[12..14].copy_from_slice(&(1600u16 - 1).to_le_bytes());
        desc[14..16].copy_from_slice(&(52u16 - 1).to_le_bytes());

        let parsed = LiveUccdBackend::parse_edid_refresh_rates(&edid);
        assert!(parsed.contains(&(2560, 1600, 60)), "got {parsed:?}");
        assert!(parsed.contains(&(2560, 1600, 240)), "got {parsed:?}");
    }

    #[test]
    fn filters_edid_300hz_when_mux_is_mshybrid_or_igpu_active_and_keeps_in_dgpu_only() {
        let mut edid = vec![0u8; 256];
        edid[126] = 1;
        let blk = &mut edid[128..256];
        blk[0] = 0x70;
        blk[1] = 0x12;
        blk[2] = 63;
        blk[5] = 0x03;
        blk[7] = 60;
        let encode_dtd = |dst: &mut [u8], hz: u32| {
            let pclk_10khz = (4_356_000u64 * u64::from(hz) / 10_000) as u32;
            let pclk_raw = pclk_10khz - 1;
            dst[0] = (pclk_raw & 0xff) as u8;
            dst[1] = ((pclk_raw >> 8) & 0xff) as u8;
            dst[2] = ((pclk_raw >> 16) & 0xff) as u8;
            dst[4..6].copy_from_slice(&(2560u16 - 1).to_le_bytes());
            dst[6..8].copy_from_slice(&(80u16 - 1).to_le_bytes());
            dst[12..14].copy_from_slice(&(1600u16 - 1).to_le_bytes());
            dst[14..16].copy_from_slice(&(50u16 - 1).to_le_bytes());
        };
        encode_dtd(&mut blk[8..28], 300);
        encode_dtd(&mut blk[28..48], 240);
        encode_dtd(&mut blk[48..68], 60);

        let parsed = LiveUccdBackend::parse_edid_refresh_rates(&edid);
        assert!(parsed.contains(&(2560, 1600, 300)), "got {parsed:?}");
        assert!(parsed.contains(&(2560, 1600, 240)), "got {parsed:?}");
        assert!(parsed.contains(&(2560, 1600, 60)), "got {parsed:?}");

        let mshybrid_rates = LiveUccdBackend::filter_edid_refresh_rates_for_mux(
            parsed.clone(),
            Some(ucc_hardware::MuxState {
                active_gpu: ucc_hardware::MuxActiveGpu::Igpu,
                boot_mode: ucc_hardware::MuxBootMode::MsHybrid,
            }),
        );
        assert!(!mshybrid_rates.contains(&(2560, 1600, 300)));
        assert!(mshybrid_rates.contains(&(2560, 1600, 240)));
        assert!(mshybrid_rates.contains(&(2560, 1600, 60)));

        let igpu_only_rates = LiveUccdBackend::filter_edid_refresh_rates_for_mux(
            parsed.clone(),
            Some(ucc_hardware::MuxState {
                active_gpu: ucc_hardware::MuxActiveGpu::Unknown,
                boot_mode: ucc_hardware::MuxBootMode::IgpuOnly,
            }),
        );
        assert!(!igpu_only_rates.contains(&(2560, 1600, 300)));
        assert!(igpu_only_rates.contains(&(2560, 1600, 240)));
        assert!(igpu_only_rates.contains(&(2560, 1600, 60)));

        let dgpu_only_rates = LiveUccdBackend::filter_edid_refresh_rates_for_mux(
            parsed.clone(),
            Some(ucc_hardware::MuxState {
                active_gpu: ucc_hardware::MuxActiveGpu::Dgpu,
                boot_mode: ucc_hardware::MuxBootMode::DgpuOnly,
            }),
        );
        assert!(dgpu_only_rates.contains(&(2560, 1600, 300)));
        assert!(dgpu_only_rates.contains(&(2560, 1600, 240)));
        assert!(dgpu_only_rates.contains(&(2560, 1600, 60)));

        let no_mux_rates = LiveUccdBackend::filter_edid_refresh_rates_for_mux(parsed, None);
        assert!(no_mux_rates.contains(&(2560, 1600, 300)));
    }
}
