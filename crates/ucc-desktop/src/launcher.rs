// SPDX-License-Identifier: GPL-3.0-or-later

//! Locates and launches `ucc-gui` with optional `XDG_ACTIVATION_TOKEN` handoff.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command as TokioCommand;

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn find_binary_named(env_var: &str, name: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(env_var) {
        let p = PathBuf::from(explicit);
        if is_executable_file(&p) {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(name);
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }

    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    for fallback in fallbacks {
        let p = Path::new(fallback);
        if is_executable_file(p) {
            return Some(p.to_path_buf());
        }
    }

    None
}

pub fn find_gui_binary() -> Option<PathBuf> {
    find_binary_named(
        "UCC_GUI_BIN",
        "ucc-gui",
        &["/usr/bin/ucc-gui", "/usr/local/bin/ucc-gui"],
    )
}

pub fn find_preview_gui_binary() -> Option<PathBuf> {
    find_binary_named("UCC_GUI_PREVIEW_BIN", "ucc-gui-preview", &[])
}

pub const GUI_DBUS_SERVICE: &str = "com.uniwill.UccGui";
pub const GUI_DBUS_PREVIEW_SERVICE: &str = "com.uniwill.UccGuiPreview";
pub const GUI_DBUS_PATH: &str = "/com/uniwill/UccGui";
pub const GUI_DBUS_PREVIEW_PATH: &str = "/com/uniwill/UccGuiPreview";
pub const GUI_DBUS_INTERFACE: &str = "com.uniwill.UccGui";

fn spawn_gui_binary_tokio(
    handle: &tokio::runtime::Handle,
    bin: &Path,
    activation_token: Option<&str>,
) -> std::io::Result<()> {
    let _guard = handle.enter();
    let mut cmd = TokioCommand::new(bin);
    cmd.arg("--show")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    let mut child = cmd.spawn()?;
    handle.spawn(async move {
        if let Err(err) = child.wait().await {
            tracing::debug!("Failed to reap spawned GUI process: {err}");
        }
    });
    Ok(())
}

fn spawn_gui_binary(bin: &Path, activation_token: Option<&str>) -> std::io::Result<()> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return spawn_gui_binary_tokio(&handle, bin, activation_token);
    }
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--show")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    let mut child = cmd.spawn()?;
    std::thread::Builder::new()
        .name("ucc-gui-reaper".to_string())
        .spawn(move || {
            if let Err(err) = child.wait() {
                tracing::debug!("Failed to reap spawned GUI process: {err}");
            }
        })?;
    Ok(())
}

pub fn launch_gui(activation_token: Option<&str>) -> std::io::Result<()> {
    let bin = find_gui_binary().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "ucc-gui executable not found in UCC_GUI_BIN, sibling directory, or PATH",
        )
    })?;
    spawn_gui_binary(&bin, activation_token)
}

pub async fn activate_gui_dbus_on(
    conn: &zbus::Connection,
    service_name: &str,
    activation_token: Option<&str>,
) -> zbus::Result<()> {
    let object_path = if service_name == GUI_DBUS_PREVIEW_SERVICE {
        GUI_DBUS_PREVIEW_PATH
    } else {
        GUI_DBUS_PATH
    };
    let proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(conn)
        .destination(service_name)?
        .path(object_path)?
        .interface(GUI_DBUS_INTERFACE)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let call_timeout = std::time::Duration::from_secs(3);
    if let Some(token) = activation_token.filter(|t| !t.trim().is_empty()) {
        match tokio::time::timeout(
            call_timeout,
            proxy.call::<_, _, ()>("ActivateWithToken", &(token,)),
        )
        .await
        {
            Ok(Ok(())) => return Ok(()),
            Err(_) => {
                return Err(zbus::Error::Failure(
                    "GUI D-Bus ActivateWithToken call timed out".to_string(),
                ));
            }
            Ok(Err(_)) => {}
        }
    }
    tokio::time::timeout(call_timeout, proxy.call::<_, _, ()>("Activate", &()))
        .await
        .map_err(|_| zbus::Error::Failure("GUI D-Bus Activate call timed out".to_string()))?
}

pub async fn activate_gui_dbus(activation_token: Option<&str>, preview: bool) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let service = if preview {
        GUI_DBUS_PREVIEW_SERVICE
    } else {
        GUI_DBUS_SERVICE
    };
    activate_gui_dbus_on(&conn, service, activation_token).await
}

pub async fn activate_or_launch_gui(
    activation_token: Option<&str>,
    preview: bool,
) -> std::io::Result<()> {
    if matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            activate_gui_dbus(activation_token, preview),
        )
        .await,
        Ok(Ok(()))
    ) {
        return Ok(());
    }
    let handle = tokio::runtime::Handle::current();
    if preview {
        let bin = find_preview_gui_binary().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Preview ucc-gui instance not running and no preview binary available",
            )
        })?;
        spawn_gui_binary_tokio(&handle, &bin, activation_token)
    } else {
        let bin = find_gui_binary().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "ucc-gui executable not found in UCC_GUI_BIN, sibling directory, or PATH",
            )
        })?;
        spawn_gui_binary_tokio(&handle, &bin, activation_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_gui_binary_returns_none_or_executable() {
        if let Some(path) = find_gui_binary() {
            assert!(is_executable_file(&path));
        }
    }

    #[tokio::test]
    async fn preview_activation_never_falls_back_to_production_gui() {
        let prev_bin = std::env::var_os("UCC_GUI_BIN");
        let prev_preview = std::env::var_os("UCC_GUI_PREVIEW_BIN");
        let prev_path = std::env::var_os("PATH");

        let dir = PathBuf::from(format!("/tmp/ucc-r09-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prod_marker = dir.join("prod-launched");
        let prod_bin = dir.join("ucc-gui");
        std::fs::write(
            &prod_bin,
            format!("#!/bin/sh\ntouch {}\n", prod_marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&prod_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::env::set_var("UCC_GUI_BIN", &prod_bin);
        std::env::remove_var("UCC_GUI_PREVIEW_BIN");
        std::env::set_var("PATH", &dir);

        let res = activate_or_launch_gui(None, true).await;
        assert!(res.is_err());
        assert!(!prod_marker.exists());

        match prev_bin {
            Some(v) => std::env::set_var("UCC_GUI_BIN", v),
            None => std::env::remove_var("UCC_GUI_BIN"),
        }
        match prev_preview {
            Some(v) => std::env::set_var("UCC_GUI_PREVIEW_BIN", v),
            None => std::env::remove_var("UCC_GUI_PREVIEW_BIN"),
        }
        match prev_path {
            Some(v) => std::env::set_var("PATH", v),
            None => std::env::remove_var("PATH"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn async_gui_spawn_uses_tokio_process_and_reaps_child_without_zombies() {
        let dir = std::env::temp_dir().join(format!("ucc-tokio-spawn-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let marker = dir.join("spawned.txt");
        let fake_bin = dir.join("fake-gui");
        std::fs::write(
            &fake_bin,
            format!(
                "#!/bin/sh\nprintf '%s|%s' \"$*\" \"${{XDG_ACTIVATION_TOKEN:-}}\" > {}\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handle = tokio::runtime::Handle::current();
        spawn_gui_binary_tokio(&handle, &fake_bin, Some("tok-123")).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !marker.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let contents = std::fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(contents, "--show|tok-123");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
