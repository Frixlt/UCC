// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform configuration, user preference, and runtime state directory paths (`M15.1`).
//!
//! Resolves standard FHS paths on Unix (`/etc/ucc`, `~/.config/ucc`, `/run/ucc`) and standard
//! `%ProgramData%` / `%APPDATA%` paths on Windows (`M15`).

use std::env;
use std::path::{Component, Path, PathBuf};

/// Identifies the host path convention used by [`resolve_platform_paths`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathPlatform {
    Unix,
    Windows,
}

impl PathPlatform {
    #[cfg(not(windows))]
    pub const fn host() -> Self {
        Self::Unix
    }

    #[cfg(windows)]
    pub const fn host() -> Self {
        Self::Windows
    }
}

/// Canonical runtime and configuration locations for a target OS convention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformPaths {
    pub system_settings_file: PathBuf,
    pub system_config_dir: PathBuf,
    pub user_config_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub sleep_state_file: PathBuf,
}

fn is_windows_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn has_windows_parent_dir(s: &str) -> bool {
    s.split(['\\', '/']).any(|seg| seg == "..")
        || Path::new(s)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
}

fn is_absolute_windows_path(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix(r"\\") {
        if let Some(dev) = rest
            .strip_prefix(r"?\")
            .or_else(|| rest.strip_prefix(r".\"))
        {
            if is_windows_drive_path(dev) {
                return true;
            }
            if dev.len() >= 4
                && dev.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
                && (dev.as_bytes()[3] == b'\\' || dev.as_bytes()[3] == b'/')
            {
                let mut parts = dev[4..].split(['\\', '/']);
                return parts.next().is_some_and(|h| !h.is_empty())
                    && parts.next().is_some_and(|sh| !sh.is_empty());
            }
            return false;
        }
        let mut parts = rest.split(['\\', '/']);
        return parts.next().is_some_and(|h| !h.is_empty())
            && parts.next().is_some_and(|sh| !sh.is_empty());
    }
    is_windows_drive_path(s)
}

fn resolve_unix_user_config_dir<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let abs_env = |key: &str| {
        get_env(key)
            .map(|v| v.trim().to_string())
            .filter(|v| v.starts_with('/'))
            .map(PathBuf::from)
            .filter(|p| !p.components().any(|c| matches!(c, Component::ParentDir)))
    };
    abs_env("XDG_CONFIG_HOME")
        .map(|p| p.join("ucc"))
        .or_else(|| abs_env("HOME").map(|h| h.join(".config").join("ucc")))
}

/// Resolves the Unix per-user config directory once from the process environment,
/// returning `None` when neither `XDG_CONFIG_HOME` nor `HOME` is a valid absolute path
/// without `..` components.
#[cfg(not(windows))]
pub(crate) fn unix_user_config_dir_from_env() -> Option<PathBuf> {
    resolve_unix_user_config_dir(|k| env::var(k).ok())
}

/// Resolves platform paths using injected environment lookup (for deterministic testing on any OS).
pub fn resolve_platform_paths<F>(platform: PathPlatform, get_env: F) -> PlatformPaths
where
    F: Fn(&str) -> Option<String>,
{
    match platform {
        PathPlatform::Unix => {
            let system_config_dir = PathBuf::from("/etc/ucc");
            let user_config_dir = resolve_unix_user_config_dir(&get_env)
                .unwrap_or_else(|| PathBuf::from("/var/lib/ucc/user-config"));
            let runtime_dir = PathBuf::from("/run/ucc");
            PlatformPaths {
                system_settings_file: system_config_dir.join("settings.json"),
                system_config_dir,
                user_config_dir,
                sleep_state_file: runtime_dir.join("sleep-state.json"),
                runtime_dir,
            }
        }
        PathPlatform::Windows => {
            let abs_win_env = |key: &str| {
                get_env(key)
                    .map(|v| v.trim().to_string())
                    .filter(|v| is_absolute_windows_path(v) && !has_windows_parent_dir(v))
            };
            let program_data =
                abs_win_env("PROGRAMDATA").unwrap_or_else(|| r"C:\ProgramData".to_string());
            let app_data = abs_win_env("APPDATA")
                .or_else(|| {
                    abs_win_env("USERPROFILE")
                        .map(|p| format!(r"{}\AppData\Roaming", p.trim_end_matches(['\\', '/'])))
                })
                .unwrap_or_else(|| program_data.clone());
            let system_config_dir = Path::new(&program_data).join("ucc-rusted");
            let runtime_dir = system_config_dir.join("run");
            PlatformPaths {
                system_settings_file: system_config_dir.join("settings.json"),
                system_config_dir,
                user_config_dir: Path::new(&app_data).join("ucc-rusted"),
                sleep_state_file: runtime_dir.join("sleep-state.json"),
                runtime_dir,
            }
        }
    }
}

/// Returns the default system settings file path on the current host OS
/// (`/etc/ucc/settings.json` on Unix, `%ProgramData%\ucc-rusted\settings.json` on Windows).
///
/// On Unix, [`crate::ConfigManager`] and [`crate::system_config_path`] also recognize the
/// legacy extensionless `/etc/ucc/settings` path first when present on disk and synchronize
/// read/write fallback with this `.json` path.
pub fn default_system_settings_path() -> PathBuf {
    resolve_platform_paths(PathPlatform::host(), |k| env::var(k).ok()).system_settings_file
}

/// Returns the default per-user configuration directory on the current host OS.
pub fn default_user_config_dir() -> PathBuf {
    resolve_platform_paths(PathPlatform::host(), |k| env::var(k).ok()).user_config_dir
}

/// Returns the default runtime state directory on the current host OS.
pub fn default_runtime_dir() -> PathBuf {
    resolve_platform_paths(PathPlatform::host(), |k| env::var(k).ok()).runtime_dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_unix_and_windows_paths_cleanly() {
        let unix = resolve_platform_paths(PathPlatform::Unix, |k| match k {
            "XDG_CONFIG_HOME" => Some("/home/tester/.cfg".to_string()),
            _ => None,
        });
        assert_eq!(
            unix.system_settings_file,
            PathBuf::from("/etc/ucc/settings.json")
        );
        assert_eq!(unix.user_config_dir, PathBuf::from("/home/tester/.cfg/ucc"));
        assert_eq!(
            unix.sleep_state_file,
            PathBuf::from("/run/ucc/sleep-state.json")
        );

        let win = resolve_platform_paths(PathPlatform::Windows, |k| match k {
            "PROGRAMDATA" => Some(r"C:\ProgramData".to_string()),
            "APPDATA" => Some(r"C:\Users\Tester\AppData\Roaming".to_string()),
            _ => None,
        });
        assert!(
            win.system_settings_file
                .to_string_lossy()
                .ends_with("ucc-rusted/settings.json")
                || win
                    .system_settings_file
                    .to_string_lossy()
                    .ends_with(r"ucc-rusted\settings.json")
        );
        assert!(win.user_config_dir.to_string_lossy().contains("Tester"));
        assert!(win
            .sleep_state_file
            .to_string_lossy()
            .contains("sleep-state.json"));
    }

    #[test]
    fn unix_ignores_relative_and_windows_style_env_paths() {
        let fallback_home = resolve_platform_paths(PathPlatform::Unix, |k| match k {
            "XDG_CONFIG_HOME" => Some("relative/xdg".to_string()),
            "HOME" => Some("  /home/alice  ".to_string()),
            _ => None,
        });
        assert_eq!(
            fallback_home.user_config_dir,
            PathBuf::from("/home/alice/.config/ucc")
        );

        let fallback_default = resolve_platform_paths(PathPlatform::Unix, |k| match k {
            "XDG_CONFIG_HOME" => Some(r"C:\Users\Alice\AppData\Roaming".to_string()),
            "HOME" => Some("relative/home".to_string()),
            _ => None,
        });
        assert_eq!(
            fallback_default.user_config_dir,
            PathBuf::from("/var/lib/ucc/user-config")
        );

        let fallback_parent_dir = resolve_platform_paths(PathPlatform::Unix, |k| match k {
            "XDG_CONFIG_HOME" => Some("/home/alice/../bob/.config".to_string()),
            "HOME" => Some("/home/../root".to_string()),
            _ => None,
        });
        assert_eq!(
            fallback_parent_dir.user_config_dir,
            PathBuf::from("/var/lib/ucc/user-config")
        );
    }

    #[test]
    fn windows_validates_device_unc_and_rejects_parent_dir() {
        assert!(is_absolute_windows_path(r"\\?\C:\ProgramData\ucc"));
        assert!(is_absolute_windows_path(r"\\.\D:/ucc"));
        assert!(is_absolute_windows_path(r"\\?\UNC\server\share\ucc"));
        assert!(is_absolute_windows_path(r"\\.\unc/server/share"));
        assert!(!is_absolute_windows_path(r"\\?\abé"));
        assert!(!is_absolute_windows_path(r"\\?\abé\share"));
        assert!(!is_absolute_windows_path(r"\\?\UNC\server"));
        assert!(!is_absolute_windows_path(r"\\.\invalid"));

        let fallback_parent = resolve_platform_paths(PathPlatform::Windows, |k| match k {
            "APPDATA" => Some(r"C:\Users\Alice\..\Bob\AppData\Roaming".to_string()),
            "USERPROFILE" => Some(r"\\?\UNC\server\share\..\escape".to_string()),
            "PROGRAMDATA" => Some(r"C:\ProgramData\..\Windows".to_string()),
            _ => None,
        });
        let expected_dir = Path::new(r"C:\ProgramData").join("ucc-rusted");
        assert_eq!(fallback_parent.user_config_dir, expected_dir);
        assert_eq!(fallback_parent.system_config_dir, expected_dir);
    }
}
