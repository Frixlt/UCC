// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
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

pub(super) fn detect_system_dark() -> bool {
    if let Ok(t) = std::env::var("GTK_THEME") {
        if t.to_ascii_lowercase().contains("dark") {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let kde = std::path::PathBuf::from(home).join(".config/kdeglobals");
            if let Ok(text) = std::fs::read_to_string(kde) {
                let lower = text.to_ascii_lowercase();
                if lower.contains("breezelight") || lower.contains("colorscheme=breeze\n") {
                    return false;
                }
            }
        }
    }
    true
}

pub(super) fn detect_igpu_available() -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if !s.starts_with("card") || s.contains('-') {
                continue;
            }
            if let Ok(vendor) = std::fs::read_to_string(entry.path().join("device/vendor")) {
                let v = vendor.trim().to_ascii_lowercase();
                if v == "0x8086" || v == "0x1002" {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
pub(super) fn apply_gpu_env(active_label: &str) {
    if active_label == "iGPU" {
        std::env::remove_var("DRI_PRIME");
        std::env::remove_var("__NV_PRIME_RENDER_OFFLOAD");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "mesa");
        let mesa_egl = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
        if std::path::Path::new(mesa_egl).exists() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", mesa_egl);
        }
    } else if active_label == "dGPU" {
        std::env::set_var("__NV_PRIME_RENDER_OFFLOAD", "1");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
        let nv_egl = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";
        if std::path::Path::new(nv_egl).exists() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", nv_egl);
        }
    }
}

const RESPAWN_STATE_ENV: &str = "UCC_RESPAWN_STATE";

fn write_respawn_snapshot(
    snap: &crate::model::RespawnSnapshot,
) -> std::io::Result<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join(format!(
        "ucc-ui-respawn-{}-{}.json",
        std::process::id(),
        unix_millis()
    ));
    let payload = serde_json::to_vec(snap)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    use std::io::Write;
    file.write_all(&payload)?;
    Ok(path)
}

pub(super) fn take_respawn_snapshot() -> Option<crate::model::RespawnSnapshot> {
    let path = std::env::var_os(RESPAWN_STATE_ENV)?;
    std::env::remove_var(RESPAWN_STATE_ENV);
    let bytes = std::fs::read(&path).ok();
    let _ = std::fs::remove_file(&path);
    bytes.and_then(|b| serde_json::from_slice(&b).ok())
}

pub(super) fn respawn_process(
    snap: &crate::model::RespawnSnapshot,
) -> std::io::Result<std::process::Child> {
    let snap_path = write_respawn_snapshot(snap)?;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut child = std::process::Command::new(exe);
        child.args(std::env::args_os().skip(1));
        for key in [
            "DRI_PRIME",
            "__NV_PRIME_RENDER_OFFLOAD",
            "__GLX_VENDOR_LIBRARY_NAME",
            "__EGL_VENDOR_LIBRARY_FILENAMES",
        ] {
            child.env_remove(key);
        }
        child.env(RESPAWN_STATE_ENV, &snap_path);
        child.spawn()
    });
    if spawned.is_err() {
        let _ = std::fs::remove_file(&snap_path);
    }
    spawned
}
