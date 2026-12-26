// SPDX-License-Identifier: GPL-3.0-or-later
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const KDEGLOBALS_MAX_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DrmCardInfo {
    pub vendor: GpuVendor,
    pub boot_vga: bool,
}

// Wall-clock millisecond timestamp helper for local desktop state and temp filenames.
#[allow(clippy::disallowed_methods)]
pub(super) fn unix_millis() -> i64 {
    let ms: u128 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(ms).unwrap_or(i64::MAX)
}

pub(super) fn compositor() -> &'static str {
    if cfg!(windows) {
        return "DWM";
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desktop.contains("gnome") || std::env::var_os("WAYLAND_DISPLAY").is_none() {
        ""
    } else if desktop.contains("hyprland") {
        "Hyprland"
    } else if desktop.contains("kde") || desktop.contains("plasma") {
        "KWin"
    } else {
        ""
    }
}

/// Opens a regular file without following symlinks or blocking on FIFOs,
/// verifying `is_file()` and bounding the read to `max_bytes`.
// Justification: low-level open wrapper requiring Unix O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC flags.
#[allow(clippy::disallowed_methods)]
pub(super) fn read_regular_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    // Do not reject solely on `meta.len() > max_bytes`: Linux sysfs attributes
    // (e.g. `/sys/class/drm/card0/device/vendor`) report `st_size == 4096` even
    // when their actual payload is only a few bytes.
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes).min(64 * 1024) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds size cap",
        ));
    }
    Ok(buf)
}

#[cfg(unix)]
pub(super) fn current_euid() -> Option<u32> {
    if let Ok(bytes) = read_regular_bounded(Path::new("/proc/self/status"), 64 * 1024) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    if let Some(euid) = rest
                        .split_whitespace()
                        .nth(1)
                        .and_then(|s| s.parse::<u32>().ok())
                    {
                        return Some(euid);
                    }
                }
            }
        }
    }
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

pub(super) fn parse_kde_color_scheme_dark(text: &str) -> Option<bool> {
    let mut in_general = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_general = sec.trim().eq_ignore_ascii_case("General");
            continue;
        }
        if !in_general {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("ColorScheme") {
                let lower = val.trim().to_ascii_lowercase();
                if lower.contains("light") || lower == "breeze" {
                    return Some(false);
                }
                if lower.contains("dark") {
                    return Some(true);
                }
                return None;
            }
        }
    }
    None
}

pub(super) fn detect_system_dark() -> bool {
    if let Ok(t) = std::env::var("GTK_THEME") {
        if t.to_ascii_lowercase().contains("dark") {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let kde = PathBuf::from(home).join(".config/kdeglobals");
            if let Ok(bytes) = read_regular_bounded(&kde, KDEGLOBALS_MAX_BYTES) {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Some(is_dark) = parse_kde_color_scheme_dark(text) {
                        return is_dark;
                    }
                }
            }
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn scan_drm_cards() -> Vec<DrmCardInfo> {
    let mut cards = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return cards;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("card") || s.contains('-') {
            continue;
        }
        let dev = entry.path().join("device");
        let Ok(vendor_bytes) = read_regular_bounded(&dev.join("vendor"), 64) else {
            continue;
        };
        let v = String::from_utf8_lossy(&vendor_bytes)
            .trim()
            .to_ascii_lowercase();
        let vendor = match v.as_str() {
            "0x8086" => GpuVendor::Intel,
            "0x1002" => GpuVendor::Amd,
            "0x10de" => GpuVendor::Nvidia,
            _ => GpuVendor::Other,
        };
        let boot_vga = read_regular_bounded(&dev.join("boot_vga"), 16)
            .ok()
            .is_some_and(|b| String::from_utf8_lossy(&b).trim() == "1");
        cards.push(DrmCardInfo { vendor, boot_vga });
    }
    cards
}

/// Returns true only when an integrated GPU is reliably present.
/// Conservative for AMD (`0x1002`): single-GPU AMD systems default to false so
/// discrete AMD cards are not misidentified as iGPUs.
pub(super) fn classify_igpu_available(cards: &[DrmCardInfo]) -> bool {
    if cards.iter().any(|c| c.vendor == GpuVendor::Intel) {
        return true;
    }
    if cards.len() > 1 {
        return cards
            .iter()
            .any(|c| c.vendor == GpuVendor::Amd && c.boot_vga);
    }
    false
}

/// Selects the discrete GPU vendor for offload env configuration.
pub(super) fn classify_dgpu_vendor(cards: &[DrmCardInfo]) -> Option<GpuVendor> {
    if cards.iter().any(|c| c.vendor == GpuVendor::Nvidia) {
        return Some(GpuVendor::Nvidia);
    }
    if cards
        .iter()
        .any(|c| c.vendor == GpuVendor::Amd && !c.boot_vga)
        || cards.iter().filter(|c| c.vendor == GpuVendor::Amd).count() > 1
    {
        return Some(GpuVendor::Amd);
    }
    if cards.len() == 1 && cards[0].vendor == GpuVendor::Amd {
        return Some(GpuVendor::Amd);
    }
    None
}

pub(super) fn detect_igpu_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        classify_igpu_available(&scan_drm_cards())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
// Justification: mutates GPU offload env vars single-threaded during startup before spawning threads.
#[allow(clippy::disallowed_methods)]
pub(super) fn apply_gpu_env(active_label: &str) {
    if active_label == "iGPU" {
        std::env::remove_var("DRI_PRIME");
        std::env::remove_var("__NV_PRIME_RENDER_OFFLOAD");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "mesa");
        let mesa_egl = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
        if std::fs::metadata(mesa_egl).is_ok() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", mesa_egl);
        }
    } else if active_label == "dGPU" {
        match classify_dgpu_vendor(&scan_drm_cards()) {
            Some(GpuVendor::Nvidia) => {
                std::env::remove_var("DRI_PRIME");
                std::env::set_var("__NV_PRIME_RENDER_OFFLOAD", "1");
                std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
                let nv_egl = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";
                if std::fs::metadata(nv_egl).is_ok() {
                    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", nv_egl);
                }
            }
            Some(GpuVendor::Amd) => {
                std::env::remove_var("__NV_PRIME_RENDER_OFFLOAD");
                std::env::set_var("DRI_PRIME", "1");
                std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "mesa");
                let mesa_egl = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
                if std::fs::metadata(mesa_egl).is_ok() {
                    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", mesa_egl);
                }
            }
            _ => {
                std::env::remove_var("__NV_PRIME_RENDER_OFFLOAD");
                std::env::set_var("DRI_PRIME", "1");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_regular_bounded_enforces_actual_content_limit() {
        let path = std::env::temp_dir().join(format!(
            "ucc-ui-read-bounded-{}-{}.txt",
            std::process::id(),
            unix_millis()
        ));
        // Unit test writes a small fixture to a unique temp file.
        #[allow(clippy::disallowed_methods)]
        std::fs::write(&path, b"0x8086\n").unwrap();
        let ok = read_regular_bounded(&path, 16).unwrap();
        assert_eq!(ok, b"0x8086\n");
        assert!(read_regular_bounded(&path, 4).is_err());
        let _ = std::fs::remove_file(&path);

        #[cfg(target_os = "linux")]
        {
            let status = read_regular_bounded(Path::new("/proc/self/status"), 64 * 1024).unwrap();
            assert!(!status.is_empty());
        }
    }
}
