// SPDX-License-Identifier: GPL-3.0-or-later

//! Display refresh-rate policy preferences (`desktop.conf`) and verified compositor apply helpers.

use crate::notifications::{query_compositor_config, run_commands};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;
use ucc_session_agent::{RefreshAdvisor, RefreshBackend, RefreshPlan};

#[cfg_attr(not(unix), allow(dead_code))]
const MAX_DESKTOP_CONF_BYTES: u64 = 64 * 1024;

pub(crate) fn desktop_settings_conf_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(xdg);
        if base.is_absolute() {
            return Some(base.join("UniwillControlCenter").join("desktop.conf"));
        }
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    let base = PathBuf::from(home);
    if !base.is_absolute() {
        return None;
    }
    Some(
        base.join(".config")
            .join("UniwillControlCenter")
            .join("desktop.conf"),
    )
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn parse_refresh_rate_notifications_ini(content: &str) -> bool {
    let mut in_general = true;
    let mut enabled = true;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = &line[1..line.len() - 1];
            in_general = section.trim().eq_ignore_ascii_case("general");
            continue;
        }
        if !in_general {
            continue;
        }
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "refreshRateNotifications" {
            continue;
        }
        let val = raw_val.trim().trim_matches('"').trim();
        if val.eq_ignore_ascii_case("false") || val == "0" {
            enabled = false;
        } else if val.eq_ignore_ascii_case("true") || val == "1" {
            enabled = true;
        }
    }
    enabled
}

#[cfg(not(unix))]
pub(crate) fn read_refresh_rate_notifications_pref(_path: &Path) -> bool {
    true
}

#[cfg(unix)]
pub(crate) fn read_refresh_rate_notifications_pref(path: &Path) -> bool {
    let Ok(fd) = nix::fcntl::open(
        path,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_NONBLOCK
            | nix::fcntl::OFlag::O_CLOEXEC
            | nix::fcntl::OFlag::O_NOCTTY
            | nix::fcntl::OFlag::O_NOFOLLOW,
        nix::sys::stat::Mode::empty(),
    ) else {
        return true;
    };
    let mut file = std::fs::File::from(fd);
    let Ok(meta) = file.metadata() else {
        return true;
    };
    if !meta.is_file() {
        return true;
    }
    let mut buf = Vec::new();
    let max_len = usize::try_from(MAX_DESKTOP_CONF_BYTES).unwrap_or(usize::MAX);
    let mut chunk = [0u8; 4096];
    let mut eagain_retries = 0u8;
    while buf.len() < max_len {
        let to_read = (max_len - buf.len()).min(chunk.len());
        match std::io::Read::read(&mut file, &mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if eagain_retries < 3 {
                    eagain_retries += 1;
                    let mut pfd = nix::libc::pollfd {
                        fd: std::os::unix::io::AsRawFd::as_raw_fd(&file),
                        events: nix::libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` is valid writable storage for a single open fd.
                    unsafe {
                        let _ = nix::libc::poll(&mut pfd, 1, 10);
                    }
                    continue;
                }
                if !buf.is_empty() {
                    break;
                }
                return true;
            }
            Err(_) => return true,
        }
    }
    let content = String::from_utf8_lossy(&buf);
    parse_refresh_rate_notifications_ini(&content)
}

pub(crate) async fn refresh_rate_notifications_enabled_async() -> bool {
    let Some(path) = desktop_settings_conf_path() else {
        return true;
    };
    match tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || read_refresh_rate_notifications_pref(&path)),
    )
    .await
    {
        Ok(Ok(enabled)) => enabled,
        Ok(Err(err)) => {
            warn!(
                error = %err,
                "Failed to read desktop.conf in blocking worker; defaulting refreshRateNotifications=true"
            );
            true
        }
        Err(_) => {
            warn!("Timed out reading desktop.conf; defaulting refreshRateNotifications=true");
            true
        }
    }
}

/// Applies a validated [`RefreshPlan`] on the active Wayland compositor and verifies via readback.
pub(crate) async fn apply_refresh_plan_on_compositor(
    backend: RefreshBackend,
    fresh_plan: RefreshPlan,
) -> bool {
    let Some(cmd) = backend.command_name() else {
        return false;
    };
    let prefer_lua = if backend == RefreshBackend::Hyprland {
        match tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(RefreshAdvisor::hyprland_lua_config_present),
        )
        .await
        {
            Ok(Ok(present)) => present,
            Ok(Err(err)) => {
                warn!("Hyprland Lua config probe task failed: {err}");
                false
            }
            Err(_) => {
                warn!("Hyprland Lua config probe timed out after 2s");
                false
            }
        }
    } else {
        false
    };
    let candidates =
        RefreshAdvisor::apply_command_candidates_for_config(backend, &fresh_plan, prefer_lua);
    if candidates.is_empty() {
        warn!(
            "Skipping refresh apply for {}@{}: command arguments rejected by validator",
            fresh_plan.output, fresh_plan.target_mode
        );
        return false;
    }
    let mut verified = false;
    for cmd_args in candidates {
        run_commands(vec![(cmd, cmd_args)]).await;
        for attempt in 0..4u8 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
            if let Some(post_cfg) = query_compositor_config(backend).await {
                if RefreshAdvisor::applied(&post_cfg, &fresh_plan) {
                    verified = true;
                    break;
                }
            }
        }
        if verified {
            break;
        }
    }
    if !verified {
        warn!(
            "Refresh command for {}@{} did not verify on compositor readback",
            fresh_plan.output, fresh_plan.target_mode
        );
    }
    verified
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_refresh_rate_notifications_ini_handles_sections_and_values() {
        assert!(parse_refresh_rate_notifications_ini(""));
        assert!(parse_refresh_rate_notifications_ini(
            "[General]\nstartMinimized=true\n"
        ));
        assert!(!parse_refresh_rate_notifications_ini(
            "[General]\nrefreshRateNotifications=false\n"
        ));
        assert!(!parse_refresh_rate_notifications_ini(
            "refreshRateNotifications = 0\n"
        ));
        assert!(!parse_refresh_rate_notifications_ini(
            "[general]\nrefreshRateNotifications=\"FALSE\"\n"
        ));
        assert!(parse_refresh_rate_notifications_ini(
            "[Other]\nrefreshRateNotifications=false\n"
        ));
        assert!(parse_refresh_rate_notifications_ini(
            "[General]\nrefreshRateNotifications=false\nrefreshRateNotifications=true\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_refresh_rate_notifications_pref_reads_conf_and_defaults_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("desktop.conf");
        assert!(read_refresh_rate_notifications_pref(&conf));

        std::fs::write(&conf, "[General]\nrefreshRateNotifications=false\n").unwrap();
        assert!(!read_refresh_rate_notifications_pref(&conf));

        std::fs::write(&conf, "[General]\nrefreshRateNotifications=true\n").unwrap();
        assert!(read_refresh_rate_notifications_pref(&conf));
    }
}
