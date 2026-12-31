// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;

#[test]
fn uccd_systemd_unit_and_nixos_module_order_after_nvidia_and_allow_nvidia_devices() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let unit = std::fs::read_to_string(repo_root.join("uccd/uccd.service"))
        .expect("read uccd/uccd.service");
    let nix = std::fs::read_to_string(repo_root.join("nix/nixos-module.nix"))
        .expect("read nix/nixos-module.nix");

    for required in [
        "systemd-modules-load.service",
        "nvidia-persistenced.service",
        "nvidia-powerd.service",
        "DevicePolicy=closed",
        "DeviceAllow=char-nvidia rw",
        "DeviceAllow=char-nvidia-frontend rw",
        "DeviceAllow=char-nvidia-caps rw",
    ] {
        assert!(
            unit.contains(required),
            "uccd/uccd.service missing `{required}`"
        );
    }

    for required in [
        "\"systemd-modules-load.service\"",
        "\"nvidia-persistenced.service\"",
        "\"nvidia-powerd.service\"",
        "DevicePolicy = \"closed\";",
        "\"char-nvidia rw\"",
        "\"char-nvidia-frontend rw\"",
        "\"char-nvidia-caps rw\"",
    ] {
        assert!(
            nix.contains(required),
            "nix/nixos-module.nix missing `{required}`"
        );
    }
}

#[test]
fn sleep_units_and_packaging_prevent_deadlock_and_dbus_auto_activation() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let unit = std::fs::read_to_string(repo_root.join("uccd/uccd.service"))
        .expect("read uccd/uccd.service");
    let sleep = std::fs::read_to_string(repo_root.join("uccd/uccd-sleep.service"))
        .expect("read uccd/uccd-sleep.service");
    let nix = std::fs::read_to_string(repo_root.join("nix/nixos-module.nix"))
        .expect("read nix/nixos-module.nix");

    for bad in [
        "systemd-suspend.service",
        "systemd-hibernate.service",
        "systemd-hybrid-sleep.service",
        "systemd-suspend-then-hibernate.service",
    ] {
        assert!(
            !unit.contains(bad),
            "uccd.service must not order after `{bad}`"
        );
    }

    assert!(!sleep.contains("RequiredBy=sleep.target"));
    for req in [
        "WantedBy=sleep.target",
        "ExecStart=-",
        "ExecStopPost=-",
        "Conflicts=shutdown.target",
        "nvidia-resume.service",
        "shutdown.target",
    ] {
        assert!(
            sleep.contains(req),
            "uccd/uccd-sleep.service missing `{req}`"
        );
    }

    let nix_sleep = nix
        .split("systemd.services.uccd-sleep")
        .nth(1)
        .expect("nix uccd-sleep section");
    assert!(!(nix_sleep.contains("requiredBy") && nix_sleep.contains("sleep.target")));
    for req in [
        "wantedBy = [ \"sleep.target\" ];",
        "ExecStart = \"-",
        "ExecStopPost = \"-",
        "nvidia-resume.service",
        "shutdown.target",
    ] {
        assert!(nix_sleep.contains(req), "nix uccd-sleep missing `{req}`");
    }

    for pkg_rel in [
        "PKGBUILD",
        "debian/rules",
        "debian/ucc.install",
        "ucc.spec",
        "package.nix",
    ] {
        let content = std::fs::read_to_string(repo_root.join(pkg_rel))
            .unwrap_or_else(|e| panic!("read {pkg_rel}: {e}"));
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            assert!(
                !trimmed.contains("com.uniwill.uccd.service"),
                "{pkg_rel} must not install com.uniwill.uccd.service: {trimmed}"
            );
        }
    }
}
