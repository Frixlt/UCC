// SPDX-License-Identifier: GPL-3.0-or-later
mod common;

use ucc_config::{
    create_default_settings, system_config_path, SettingsManager, TccSettings, UccSettings,
};

#[test]
fn legacy_config_path_is_preserved() {
    let _env_lock = common::lock_env();
    #[cfg(not(windows))]
    {
        assert_eq!(
            system_config_path(),
            std::path::PathBuf::from("/etc/ucc/settings")
        );
    }

    #[cfg(windows)]
    {
        let dir = tempfile::tempdir().unwrap();
        let _program_data = common::EnvVarGuard::set("PROGRAMDATA", dir.path());
        let expected = dir.path().join("ucc-rusted").join("settings.json");
        assert_eq!(system_config_path(), expected);
        assert_eq!(
            system_config_path(),
            ucc_config::default_system_settings_path()
        );
    }
}

#[test]
fn legacy_negative_manual_sentinels_load_through_gui_config_model() {
    let input = r#"{"profiles":{"p":{"id":"p","name":"p","fan":{"manualFanSpeed":-1,"manualPumpVoltage":-1}}}}"#;
    assert!(
        UccSettings::from_json(input).is_ok(),
        "Baseline serializer emits -1 manual sentinels; GUI load must accept them"
    );
}

#[test]
fn fresh_install_assignments_match_baseline_policy() {
    let state_map = create_default_settings().state_map;
    // Actual baseline loadSettings(), not the stale TccSettings constructor comment:
    // selects one detected highest-TDP default and uses it for AC/BAT/WC.
    assert_eq!(
        state_map.get("power_ac"),
        state_map.get("power_bat"),
        "Baseline fresh install assigns the same detected profile to AC and battery"
    );
    assert_eq!(state_map.get("power_ac"), state_map.get("power_wc"));
}

#[test]
fn legacy_settings_writer_obeys_preview_guard() {
    let _env_lock = common::lock_env();
    if std::env::var_os("UCC_TEST_PREVIEW_CHILD").is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "legacy_settings_writer_obeys_preview_guard",
            "--nocapture",
        ])
        .env("UCC_TEST_PREVIEW_CHILD", "1")
        .env("UCC_READ_ONLY_PREVIEW", "1");
        let out = run_output_with_timeout(&mut cmd, std::time::Duration::from_secs(15)).unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "subprocess preview test did not execute expected test: {out:?}"
        );
        return;
    }
    assert!(ucc_config::is_read_only_preview());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");
    let result = SettingsManager::new(&path).write_settings(&TccSettings::default());
    assert!(
        result.is_err() && !path.exists(),
        "write_settings created a file in preview: result={result:?} exists={}",
        path.exists()
    );
}

#[test]
fn ycbcr_legacy_object_array_is_not_rejected() {
    let input = r#"{"ycbcr420Workaround":[{"eDP-1":true}]}"#;
    assert!(
        UccSettings::from_json(input).is_ok(),
        "Legacy workaround entries are objects, not strings"
    );
}

#[cfg(unix)]
#[test]
fn restore_from_backup_preserves_private_mode() {
    let _env_lock = common::lock_env();
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let primary = dir.path().join("settings.json");
    let backup = dir.path().join("settings.json.bak");
    std::fs::write(&primary, b"corrupt").unwrap();
    std::fs::write(&backup, create_default_settings().to_json_pretty().unwrap()).unwrap();
    for p in [&primary, &backup] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    ucc_config::ConfigManager::restore_from_backup(&primary).unwrap();
    let mode = std::fs::metadata(&primary).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "restored file mode drifted to {mode:04o}");
}

fn run_output_with_timeout(
    cmd: &mut std::process::Command,
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "subprocess timed out",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}
