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

pub(super) fn take_restored_route() -> Option<crate::ipc::Route> {
    let raw = std::env::var("UCC_RESTORE_ROUTE").ok()?;
    std::env::remove_var("UCC_RESTORE_ROUTE");
    let (hub, tab) = raw.split_once(':')?;
    Some(crate::ipc::Route(hub.parse().ok()?, tab.parse().ok()?))
}

pub(super) fn respawn_process(route: crate::ipc::Route) -> std::io::Result<std::process::Child> {
    std::env::current_exe().and_then(|exe| {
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
        child.env("UCC_RESTORE_ROUTE", format!("{}:{}", route.0, route.1));
        child.spawn()
    })
}
