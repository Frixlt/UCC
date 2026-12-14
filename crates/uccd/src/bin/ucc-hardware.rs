// SPDX-License-Identifier: GPL-3.0-or-later

//! Privileged hardware probe / fail-safe fan restore helper (`ISSUE-04`, `ISSUE-05`, `M14`).
//!
//! Uses the unified [`uccd::select_platform_backend`] selection (`UCC_PLATFORM_BACKEND` ->
//! `settings.platformBackend` -> `"auto"` `/dev/uwcc` -> `/dev/tuxedo_io`) so `ExecStopPost`
//! restores firmware automatic fan control (`RamFan 1.5` auto on `uwcc` or EC auto on
//! `tuxedo_io`) and clears `0x0741 BIT(0)` (`set_mode_enable(false)`) on any supported laptop.

#![cfg_attr(not(windows), forbid(unsafe_code))]

use std::sync::Arc;
use ucc_config::ConfigManager;
use ucc_hardware::{DmiInfo, PlatformError, RealSysfs, Sysfs};
use uccd::{select_platform_backend, ENV_PLATFORM_BACKEND};

fn write_stderr_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

fn write_stdout_line(line: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = writeln!(stdout, "{line}") {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
            write_stderr_line(&format!("ucc-hardware: failed writing to stdout: {err}"));
        }
    }
}

fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 2 || (args[1] != "--audit" && args[1] != "--fan-auto") {
        write_stderr_line("Usage: ucc-hardware --audit | --fan-auto");
        return 2;
    }

    if args[1] == "--fan-auto" && ucc_config::is_read_only_preview() {
        write_stdout_line("Firmware fan control restore: SKIPPED (UCC_READ_ONLY_PREVIEW)");
        return 0;
    }

    let sysfs: Arc<dyn Sysfs> = Arc::new(RealSysfs);
    let dmi = DmiInfo::read_from_sysfs(sysfs.as_ref());
    let settings_choice = ConfigManager::new()
        .resolve_read_path()
        .and_then(|path| ConfigManager::load_with_recovery(&path).ok())
        .and_then(|(settings, _)| settings.platform_backend);
    let env_override = std::env::var(ENV_PLATFORM_BACKEND).ok();
    let backend = select_platform_backend(
        env_override.as_deref(),
        settings_choice.as_deref(),
        &dmi,
        &sysfs,
    );
    if !backend.is_available() {
        return 4;
    }

    if args[1] == "--fan-auto" {
        let mut ok = true;
        match backend.set_pwup(false, 0) {
            Ok(()) | Err(PlatformError::Unsupported(_)) => {}
            Err(err) => {
                write_stderr_line(&format!(
                    "ucc-hardware: failed to disable PWUP during --fan-auto: {err}"
                ));
                ok = false;
            }
        }
        match backend.set_mode_enable(false) {
            Ok(()) | Err(PlatformError::Unsupported(_)) => {}
            Err(err) => {
                write_stderr_line(&format!(
                    "ucc-hardware: failed to disable EC mode-enable (0x0741 BIT(0)) during --fan-auto: {err}"
                ));
                ok = false;
            }
        }
        if let Err(err) = backend.set_fans_auto() {
            write_stderr_line(&format!(
                "ucc-hardware: failed to restore firmware fan auto control: {err}"
            ));
            ok = false;
        }
        write_stdout_line(&format!(
            "Firmware fan control restore: {}",
            if ok { "OK" } else { "FAILED" }
        ));
        return if ok { 0 } else { 1 };
    }

    // Oneshot read-only --audit must not execute `UwccBackend::drop` EC teardown writes,
    // which would clobber a running `uccd` daemon's active EC state on exit or unwind.
    let backend = std::mem::ManuallyDrop::new(backend);
    let fan_count = backend.capabilities().device.number_of_fans.max(1);
    let mut ok = true;
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    for fan in 0..fan_count {
        let speed = match backend.read_fan_speed_percent(fan) {
            Ok(v) => i32::from(v),
            Err(_) => {
                ok = false;
                -1
            }
        };
        let temp = match backend.read_fan_temp(fan) {
            Ok(v) => v,
            Err(_) => {
                ok = false;
                -1
            }
        };
        let write_res = match backend.read_fan_rpm(fan) {
            Ok(rpm) => writeln!(stdout, "fan={fan} EC-duty={speed} temp={temp} rpm={rpm}"),
            Err(_) => writeln!(stdout, "fan={fan} EC-duty={speed} temp={temp}"),
        };
        if let Err(err) = write_res {
            if err.kind() == std::io::ErrorKind::BrokenPipe {
                break;
            }
            ok = false;
        }
    }
    if ok {
        0
    } else {
        1
    }
}

fn main() {
    std::process::exit(run());
}
