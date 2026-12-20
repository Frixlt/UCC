// SPDX-License-Identifier: GPL-3.0-or-later
use std::fs;
use ucc_config::{ConfigManager, UccSettings};

#[test]
fn reads_cpp_profile_with_default_cpu_fields() {
    let doc = r#"{"keyboardBacklightStates":[],"profiles":{"p":{"id":"p","name":"Profile","cpu":{"onlineCores":-1,"scalingMinFrequency":-1,"scalingMaxFrequency":-1},"fan":{"manualFanSpeed":-1,"manualPumpVoltage":-1}}},"keyboardBacklightStates":[]}"#;
    let loaded = UccSettings::from_json(doc);
    assert!(loaded.is_ok(), "{loaded:?}");
}

#[test]
fn restore_does_not_write_in_preview() {
    if std::env::var_os("UCC_TEST_V4_PREVIEW_CHILD").is_none() {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "restore_does_not_write_in_preview",
            "--nocapture",
        ])
        .env("UCC_TEST_V4_PREVIEW_CHILD", "1")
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
    fs::write(&path, "{broken").unwrap();
    fs::write(dir.path().join("settings.backup"), r#"{"fahrenheit":true}"#).unwrap();
    let result = ConfigManager::restore_from_backup(&path);
    assert!(result.is_err(), "restore succeeded in preview");
    assert_eq!(fs::read_to_string(path).unwrap(), "{broken");
}

#[test]
fn save_after_recovery_keeps_a_valid_previous_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings");
    let backup = dir.path().join("settings.backup");
    fs::write(&path, "{broken").unwrap();
    fs::write(&backup, r#"{"fahrenheit":true}"#).unwrap();
    let mgr = ConfigManager::with_custom_path(&path);
    let loaded = mgr.load().unwrap();
    assert_eq!(loaded.fahrenheit, Some(true));
    mgr.save(&loaded).unwrap();
    let has_valid_backup = [backup, dir.path().join("settings.bak")]
        .iter()
        .any(|candidate| ConfigManager::load_from_path(candidate).is_ok());
    assert!(
        has_valid_backup,
        "save rotated corrupt primary onto both backup paths"
    );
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
