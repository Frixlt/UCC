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
