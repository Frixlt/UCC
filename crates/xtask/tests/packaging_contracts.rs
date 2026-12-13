// SPDX-License-Identifier: GPL-3.0-or-later

mod common;

use std::path::PathBuf;

use common::repo_root;

fn filter_hash_comment_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn filter_systemd_comment_lines(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with('#') && !trimmed.starts_with(';')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn filter_slash_comment_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_tilde_version(semver: &str) -> String {
    match semver.split_once('-') {
        Some((base, pre)) => format!("{base}~{}", pre.replace('-', ".")),
        None => semver.to_string(),
    }
}

fn collect_files_recursive(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let ft = entry.file_type().unwrap();
        if ft.is_dir() {
            collect_files_recursive(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn t_pkg_02_xtask_hygiene_and_pinned_toolchain() {
    let root = repo_root();
    let toolchain_raw = std::fs::read_to_string(root.join("rust-toolchain.toml"))
        .expect("rust-toolchain.toml must exist");
    let toolchain_doc = toml_edit::Document::parse(toolchain_raw.as_str())
        .expect("rust-toolchain.toml must be valid TOML");
    let toolchain_tbl = toolchain_doc
        .get("toolchain")
        .and_then(|t| t.as_table_like())
        .expect("rust-toolchain.toml must define [toolchain] table");
    let pinned_channel = toolchain_tbl
        .get("channel")
        .and_then(|v| v.as_str())
        .expect("rust-toolchain.toml must define channel");
    assert!(
        !matches!(pinned_channel, "stable" | "beta" | "nightly")
            && pinned_channel.split('.').count() == 3
            && pinned_channel
                .split('.')
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "rust-toolchain.toml must pin an exact major.minor.patch Rust version rather than floating `{pinned_channel}`:\n{toolchain_raw}"
    );
    let profile = toolchain_tbl
        .get("profile")
        .and_then(|v| v.as_str())
        .expect("rust-toolchain.toml must define profile");
    assert_eq!(
        profile, "minimal",
        "rust-toolchain.toml should use profile = \"minimal\" to skip downloading rust-docs"
    );

    let xtask_main = filter_slash_comment_lines(
        &std::fs::read_to_string(root.join("crates/xtask/src/main.rs")).unwrap(),
    );
    assert!(
        xtask_main.contains("\"dist\""),
        "xtask must expose a 'dist' subcommand for packaging staging"
    );
    let mut xtask_all_files = Vec::new();
    collect_files_recursive(&root.join("crates/xtask/src"), &mut xtask_all_files);
    let mut xtask_rs_files = 0usize;
    for path in xtask_all_files {
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        xtask_rs_files += 1;
        let src = filter_slash_comment_lines(&std::fs::read_to_string(&path).unwrap());
        assert!(
            !src.contains("/tmp/ucc-stand-fixtures") && !src.contains("/tmp/ucc-extra-fixtures"),
            "{} must not hardcode shared /tmp/ucc-* fixture build paths",
            path.display()
        );
        assert!(
            !src.contains(".to_str().unwrap()"),
            "{} must avoid .to_str().unwrap() on filesystem paths",
            path.display()
        );
    }
    assert!(
        xtask_rs_files >= 5,
        "expected at least 5 crates/xtask/src/*.rs files"
    );
}

#[test]
fn t_pkg_03_cmake_adr01_and_no_qml_ghosts() {
    let root = repo_root();
    let top_cmake_raw = std::fs::read_to_string(root.join("CMakeLists.txt")).unwrap();
    let gui_cmake = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("ucc-gui/CMakeLists.txt")).unwrap(),
    );
    let dbus_cmake = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("libucc-dbus/CMakeLists.txt")).unwrap(),
    );

    assert!(
        !root.join("ucc-gui/qml").exists(),
        "retired ucc-gui/qml/ directory should be removed per ADR-01"
    );
    // Strip both `#[[...]]` bracket comments and `#` line comments in a single pass
    // while tracking multi-line double-quoted strings.
    fn strip_cmake_comments_single_pass(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let bytes = src.as_bytes();
        let mut i = 0usize;
        let mut in_dq = false;
        let mut prev_esc = false;
        while i < bytes.len() {
            if in_dq {
                let ch = src[i..].chars().next().unwrap();
                out.push(ch);
                if prev_esc {
                    prev_esc = false;
                } else if ch == '\\' {
                    prev_esc = true;
                } else if ch == '"' {
                    in_dq = false;
                }
                i += ch.len_utf8();
                continue;
            }
            if bytes[i] == b'#' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                    let mut eq_count = 0usize;
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j] == b'=' {
                        eq_count += 1;
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'[' {
                        let close_seq = format!("]{}]", "=".repeat(eq_count));
                        if let Some(rel_end) = src[j + 1..].find(&close_seq) {
                            for b in src[i..j + 1 + rel_end + close_seq.len()].bytes() {
                                if b == b'\n' {
                                    out.push('\n');
                                }
                            }
                            i = j + 1 + rel_end + close_seq.len();
                            continue;
                        }
                    }
                }
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            if ch == '"' {
                in_dq = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }
    fn find_cmake_closing_paren(s: &str) -> Option<usize> {
        let bytes = s.as_bytes();
        let mut i = 0usize;
        let mut in_dq = false;
        let mut depth = 1usize;
        while i < bytes.len() {
            let b = bytes[i];
            if in_dq {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_dq = false;
                }
            } else {
                match b {
                    b'"' => in_dq = true,
                    b'(' => depth += 1,
                    b')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        None
    }
    let top_cmake_clean = strip_cmake_comments_single_pass(&top_cmake_raw);
    let top_cmake_bytes = top_cmake_clean.as_bytes();
    let mut qt6_calls = 0usize;
    let mut cursor = 0usize;
    let mut in_dq = false;
    let mut prev_esc = false;
    while cursor < top_cmake_bytes.len() {
        let ch = top_cmake_clean[cursor..].chars().next().unwrap();
        if in_dq {
            if prev_esc {
                prev_esc = false;
            } else if ch == '\\' {
                prev_esc = true;
            } else if ch == '"' {
                in_dq = false;
            }
            cursor += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            in_dq = true;
            cursor += 1;
            continue;
        }
        let needle_len = "find_package".len();
        if cursor + needle_len <= top_cmake_bytes.len()
            && top_cmake_clean.is_char_boundary(cursor + needle_len)
            && top_cmake_clean[cursor..cursor + needle_len].eq_ignore_ascii_case("find_package")
        {
            let left_ok = cursor == 0
                || (!top_cmake_bytes[cursor - 1].is_ascii_alphanumeric()
                    && top_cmake_bytes[cursor - 1] != b'_');
            let after_pos = cursor + needle_len;
            let right_ok = after_pos == top_cmake_bytes.len()
                || (!top_cmake_bytes[after_pos].is_ascii_alphanumeric()
                    && top_cmake_bytes[after_pos] != b'_');
            if left_ok && right_ok {
                let after = &top_cmake_clean[after_pos..];
                let trimmed = after.trim_start();
                if let Some(body_start) = trimmed.strip_prefix('(') {
                    let body_end = find_cmake_closing_paren(body_start)
                        .expect("unclosed find_package(...) in CMakeLists.txt");
                    let tokens: Vec<&str> = body_start[..body_end]
                        .split(|c: char| c.is_ascii_whitespace() || c == ';')
                        .map(|t| t.trim_matches('"'))
                        .filter(|t| !t.is_empty())
                        .collect();
                    if let Some(pkg) = tokens.first().copied() {
                        assert!(
                            !matches!(pkg, "Qt6Qml" | "Qt6Quick" | "Qt6QuickControls2"),
                            "top-level CMakeLists.txt must not directly find_package({pkg})"
                        );
                        if pkg == "Qt6" {
                            qt6_calls += 1;
                            for forbidden_qt in ["Qml", "Quick", "QuickControls2"] {
                                assert!(
                                    !tokens.contains(&forbidden_qt),
                                    "top-level CMakeLists.txt must not require Qt6 component `{forbidden_qt}`: {tokens:?}"
                                );
                            }
                        }
                    }
                    cursor = top_cmake_clean.len() - body_start.len() + body_end + 1;
                    continue;
                }
            }
        }
        cursor += ch.len_utf8();
    }
    assert!(
        qt6_calls > 0,
        "top-level CMakeLists.txt missing find_package(Qt6 ...)"
    );
    assert!(
        !gui_cmake.contains("Bluetooth"),
        "ADR-01: ucc-gui must not link Qt6::Bluetooth (moved to uccd)"
    );
    assert!(
        dbus_cmake.contains("STATIC"),
        "ADR-01: libucc-dbus should build as STATIC internal helper library without SO ABI split"
    );

    let win_act = filter_slash_comment_lines(
        &std::fs::read_to_string(root.join("include/WindowActivation.hpp")).unwrap(),
    );
    assert!(
        win_act.contains("XDG_ACTIVATION_TOKEN"),
        "WindowActivation.hpp must forward XDG_ACTIVATION_TOKEN even when KF6::WindowSystem is absent"
    );
}

#[test]
fn t_pkg_04_packaging_manifests_consistent() {
    let root = repo_root();
    let deb_rules =
        filter_hash_comment_lines(&std::fs::read_to_string(root.join("debian/rules")).unwrap());
    assert!(
        !deb_rules.contains("obj-x86_64-linux-gnu"),
        "debian/rules must not hardcode obj-x86_64-linux-gnu on Architecture: any"
    );
    assert!(
        deb_rules.contains("cargo"),
        "debian/rules must build Rust workspace binaries"
    );
    assert!(
        !deb_rules.contains("dh_installsystemd --name=uccd"),
        "debian/rules must pass unit filenames (uccd.service) rather than --name=uccd"
    );

    let spec = filter_hash_comment_lines(&std::fs::read_to_string(root.join("ucc.spec")).unwrap());
    assert!(
        spec.contains("cargo") && spec.contains("ucc-hardware") && spec.contains("ucc-sleep"),
        "ucc.spec must build Rust components and package ucc-hardware/ucc-sleep helpers"
    );
    assert!(
        spec.contains("if [ -d /run/systemd/system ]; then") && !spec.contains("systemctl daemon-reload"),
        "ucc.spec %post must guard dbus reload on /run/systemd/system and omit redundant manual daemon-reload"
    );
    let arch_install =
        filter_hash_comment_lines(&std::fs::read_to_string(root.join("ucc.install")).unwrap());
    assert!(
        arch_install.contains("systemctl disable --no-reload"),
        "ucc.install must pass --no-reload on intermediate systemctl disable calls"
    );

    let nix =
        filter_hash_comment_lines(&std::fs::read_to_string(root.join("package.nix")).unwrap());
    let sleep_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("uccd/uccd-sleep.service")).unwrap(),
    );
    if !sleep_svc.contains("/usr/bin/systemctl") {
        for stmt in nix.split("substituteInPlace").skip(1) {
            let head = stmt.split(';').next().unwrap_or(stmt);
            let targets_sleep = head.contains("uccd-sleep.service");
            let replaces_systemctl = head.contains("--replace-fail")
                && head
                    .split_whitespace()
                    .any(|tok| tok.trim_matches(|c| c == '"' || c == '\'') == "/usr/bin/systemctl");
            assert!(
                !(targets_sleep && replaces_systemctl),
                "package.nix postFixup runs --replace-fail /usr/bin/systemctl on uccd-sleep.service where that string does not exist: {head}"
            );
        }
    }
    assert!(
        !nix.contains("wrapProgram $out/bin/uccd") && !nix.contains("wrapProgram \"$out/bin/uccd\""),
        "package.nix must keep $out/bin/uccd unwrapped so /proc/<pid>/comm stays 'uccd' for uccd --stop"
    );
    for required_nix in [
        "--exclude xtask",
        "uccd ucc-cli ucc-desktop-tray ucc-session-agent",
        "ucc-hardware ucc-sleep ucc-import-check",
        "ucc-cli.1",
        "completions bash",
        "docs/BUILDING.md",
        "docs/COMPARISON.md",
        "docs/TESTING.md",
    ] {
        assert!(
            nix.contains(required_nix),
            "package.nix missing required build/install contract: {required_nix}"
        );
    }

    let nixos_mod = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("nix/nixos-module.nix")).unwrap(),
    );
    assert!(
        nixos_mod.contains("ExecStopPost") && nixos_mod.contains("--fan-auto"),
        "nix/nixos-module.nix must mirror ExecStopPost --fan-auto safety restore"
    );
}

#[test]
fn t_pkg_08_systemd_units_and_hardware_helper_dmi_gate() {
    let root = repo_root();
    let uccd_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("uccd/uccd.service")).unwrap(),
    );
    assert!(
        uccd_svc.contains("ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto"),
        "uccd.service ExecStopPost must use '-' prefix so unsupported laptops don't mark unit failed"
    );

    let uccd_ro_entries: Vec<&str> = uccd_svc
        .lines()
        .filter_map(|l| l.trim().strip_prefix("ReadOnlyPaths="))
        .flat_map(|v| v.split_whitespace())
        .collect();
    assert!(
        uccd_ro_entries.len() >= 14,
        "uccd.service expected >=14 ReadOnlyPaths entries, got: {uccd_ro_entries:?}"
    );
    assert!(
        uccd_ro_entries.iter().all(|e| e.starts_with('-')),
        "every uccd.service ReadOnlyPaths entry must start with '-' to ignore ENOENT: {uccd_ro_entries:?}"
    );
    assert!(
        uccd_ro_entries.contains(&"-/usr/lib/modules"),
        "uccd.service must expose /usr/lib/modules read-only so GetDriverHealthJSON can run modinfo for #50"
    );
    assert!(
        uccd_svc
            .lines()
            .filter_map(|l| l.trim().strip_prefix("After="))
            .flat_map(|v| v.split_whitespace())
            .any(|unit| unit == "systemd-suspend.service"),
        "uccd.service must order After= sleep units to avoid racing resume restore"
    );
    assert!(
        uccd_svc.contains("RestrictAddressFamilies=AF_UNIX AF_NETLINK"),
        "uccd.service must restrict address families to AF_UNIX AF_NETLINK"
    );

    let sleep_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("uccd/uccd-sleep.service")).unwrap(),
    );
    assert!(
        sleep_svc.contains("After=dbus.service"),
        "uccd-sleep.service must order After=dbus.service"
    );
    let sleep_ro_entries: Vec<&str> = sleep_svc
        .lines()
        .filter_map(|l| l.trim().strip_prefix("ReadOnlyPaths="))
        .flat_map(|v| v.split_whitespace())
        .collect();
    assert!(
        sleep_ro_entries.len() >= 14,
        "uccd-sleep.service expected >=14 ReadOnlyPaths entries, got: {sleep_ro_entries:?}"
    );
    assert!(
        sleep_ro_entries.iter().all(|e| e.starts_with('-')),
        "every uccd-sleep.service ReadOnlyPaths entry must start with '-' to ignore ENOENT: {sleep_ro_entries:?}"
    );
    assert!(
        sleep_svc.contains("RestrictAddressFamilies=AF_UNIX"),
        "uccd-sleep.service must restrict address families to AF_UNIX"
    );

    let nixos_mod =
        strip_nix_comments(&std::fs::read_to_string(root.join("nix/nixos-module.nix")).unwrap());
    let nix_uccd = extract_balanced_nix_block(&nixos_mod, "systemd.services.uccd =");
    let nix_sleep = extract_balanced_nix_block(&nixos_mod, "systemd.services.uccd-sleep =");

    for required in [
        "ConfigurationDirectory = \"ucc\";",
        "\"-/proc/sys\"",
        "\"-/proc/sysrq-trigger\"",
        "\"-/sys/firmware\"",
        "\"-/usr/lib/modules\"",
        "\"systemd-suspend.service\"",
        "\"AF_UNIX\"",
        "\"AF_NETLINK\"",
    ] {
        assert!(
            nix_uccd.contains(required),
            "nix/nixos-module.nix systemd.services.uccd missing synced directive: {required}"
        );
    }
    for required in [
        "after = [ \"dbus.service\" ];",
        "\"-/proc/sys\"",
        "\"-/proc/sysrq-trigger\"",
        "\"-/sys/firmware\"",
        "RestrictAddressFamilies = [ \"AF_UNIX\" ];",
    ] {
        assert!(
            nix_sleep.contains(required),
            "nix/nixos-module.nix systemd.services.uccd-sleep missing synced directive: {required}"
        );
    }
    assert!(
        !nixos_mod.contains("systemd.user.units"),
        "nix/nixos-module.nix must not use non-existent systemd.user.units.<name>.source option"
    );
    assert!(
        !nixos_mod.contains("uccdToolsPath"),
        "nix/nixos-module.nix must not pin unused legacy uccdToolsPath into uccd.service PATH"
    );
    for user_unit in [
        "systemd.packages = [",
        "pkgs.linkFarm \"ucc-user-units\"",
        "lib/systemd/user/ucc-desktop-tray.service",
        "lib/systemd/user/ucc-session-agent.service",
    ] {
        assert!(
            nixos_mod.contains(user_unit),
            "nix/nixos-module.nix missing user unit packaging entry: {user_unit}"
        );
    }

    // Legacy C++ hardware-helper is removed in M13.7; Rust ucc-hardware must not restrict --fan-auto to one personal laptop DMI
    assert!(
        !root.join("uccd/src/hardware-helper.cpp").exists(),
        "legacy C++ uccd/src/hardware-helper.cpp should be removed in M13.7"
    );
    let hw_helper = filter_slash_comment_lines(
        &std::fs::read_to_string(root.join("crates/uccd/src/bin/ucc-hardware.rs")).unwrap(),
    );
    assert!(
        !hw_helper.contains("YAOSHI Series-X6AR55xY"),
        "Rust ucc-hardware must not hardcode one personal laptop DMI board_name blocking fan auto restore everywhere else"
    );
    assert!(
        root.join("crates/uccd/src/bin/ucc-hardware.rs").is_file()
            && std::fs::read_to_string(root.join("crates/uccd/Cargo.toml"))
                .unwrap()
                .contains("ucc-hardware"),
        "Rust workspace must provide crates/uccd/src/bin/ucc-hardware.rs and register ucc-hardware in Cargo.toml (ISSUE-04)"
    );

    let tray_svc =
        std::fs::read_to_string(root.join("packaging/systemd/ucc-desktop-tray.service")).unwrap();
    let forbidden_keys = [
        "PrivateTmp",
        "NoNewPrivileges",
        "LockPersonality",
        "RestrictNamespaces",
    ];
    for line in tray_svc.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            if forbidden_keys.contains(&key) {
                let norm = val.trim().to_ascii_lowercase();
                assert!(
                    matches!(norm.as_str(), "no" | "false" | "0" | "off"),
                    "ucc-desktop-tray.service must not enable {key}={val} (breaks child ucc-gui X11/pkexec/Flatpak)"
                );
            }
        }
    }
}

#[test]
fn t_client_09_gnome_extension_contract() {
    let root = repo_root();
    let meta = std::fs::read_to_string(root.join("ucc-gnome/metadata.json")).unwrap();
    assert!(
        !meta.contains("\"settings-schema\""),
        "ucc-gnome/metadata.json must not reference nonexistent settings-schema"
    );

    let client_js = filter_slash_comment_lines(
        &std::fs::read_to_string(root.join("ucc-gnome/uccdClient.js")).unwrap(),
    );
    assert!(
        !client_js.contains("GetKeyboardBacklightControlEnabled"),
        "uccdClient.js must not call removed GetKeyboardBacklightControlEnabled"
    );

    let ext_js = filter_slash_comment_lines(
        &std::fs::read_to_string(root.join("ucc-gnome/extension.js")).unwrap(),
    );
    assert!(
        ext_js.contains("getWaterCoolerConnected")
            || ext_js.contains("GetWaterCoolerConnected"),
        "ucc-gnome/extension.js must derive wcConnected from GetWaterCoolerConnected rather than GetPowerState == power_wc"
    );
    assert!(
        ext_js.contains("fanProfileId"),
        "ucc-gnome/extension.js ApplyFanProfiles must include fanProfileId so radio button state persists"
    );
}

#[test]
fn t_client_01_cpp_libucc_dbus_bool_methods_use_call_method_bool() {
    use std::collections::BTreeSet;

    fn extract_first_string_arg(after_open_paren: &str) -> Option<&str> {
        let mut rest = after_open_paren.trim_start();
        if let Some(after_qsl) = rest.strip_prefix("QStringLiteral") {
            let after_ws = after_qsl.trim_start();
            if let Some(inner) = after_ws.strip_prefix('(') {
                rest = inner.trim_start();
            }
        }
        let after_quote = rest.strip_prefix('"')?;
        let end_quote = after_quote.find('"')?;
        Some(&after_quote[..end_quote])
    }

    fn strip_cpp_comments(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        let mut seg_start = 0;
        let mut in_string = false;
        let mut in_char = false;
        let mut escaped = false;

        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if in_char {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'\'' {
                    in_char = false;
                }
                i += 1;
                continue;
            }
            if b == b'R' && i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
                let is_raw_prefix = (i == 0 || !is_ident(bytes[i - 1]))
                    || (matches!(bytes[i - 1], b'L' | b'u' | b'U')
                        && (i == 1 || !is_ident(bytes[i - 2])))
                    || (i >= 2
                        && bytes[i - 2] == b'u'
                        && bytes[i - 1] == b'8'
                        && (i == 2 || !is_ident(bytes[i - 3])));
                if is_raw_prefix {
                    let delim_start = i + 2;
                    let mut j = delim_start;
                    while j < bytes.len()
                        && j - delim_start <= 16
                        && !matches!(
                            bytes[j],
                            b'(' | b')' | b'\\' | b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c
                        )
                    {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'(' {
                        let delim = &bytes[delim_start..j];
                        let mut k = j + 1;
                        let mut closed = false;
                        while k < bytes.len() {
                            if bytes[k] == b')'
                                && k + 1 + delim.len() < bytes.len()
                                && &bytes[k + 1..k + 1 + delim.len()] == delim
                                && bytes[k + 1 + delim.len()] == b'"'
                            {
                                i = k + 1 + delim.len() + 1;
                                closed = true;
                                break;
                            }
                            k += 1;
                        }
                        if !closed {
                            i = bytes.len();
                        }
                        continue;
                    }
                }
            }
            if b == b'"' {
                in_string = true;
                i += 1;
            } else if b == b'\'' && !(i > 0 && bytes[i - 1].is_ascii_alphanumeric()) {
                in_char = true;
                i += 1;
            } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                out.push_str(&src[seg_start..i]);
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                seg_start = i;
            } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                out.push_str(&src[seg_start..i]);
                out.push(' ');
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < bytes.len() {
                    i + 2
                } else {
                    bytes.len()
                };
                seg_start = i;
            } else {
                i += 1;
            }
        }
        out.push_str(&src[seg_start..]);
        out
    }

    fn find_matching_paren(after_open: &str) -> Option<usize> {
        let bytes = after_open.as_bytes();
        let mut depth = 1usize;
        let mut i = 0usize;
        let mut in_string = false;
        let mut in_char = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if in_char {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'\'' {
                    in_char = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'\'' if !(i > 0 && bytes[i - 1].is_ascii_alphanumeric()) => in_char = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    // Verify strip_cpp_comments preserves C++11 raw string literals containing comment tokens.
    let raw_lit_fixture = "auto s = R\"delim(/* keep */ // keep)delim\"; // strip me\nauto t = R\"(/* keep2 */)\"; /* strip2 */";
    let raw_lit_stripped = strip_cpp_comments(raw_lit_fixture);
    assert!(
        raw_lit_stripped.contains("R\"delim(/* keep */ // keep)delim\"")
            && raw_lit_stripped.contains("R\"(/* keep2 */)\"")
            && !raw_lit_stripped.contains("strip me")
            && !raw_lit_stripped.contains("strip2"),
        "strip_cpp_comments must preserve C++11 raw string literals: {raw_lit_stripped}"
    );

    let root = repo_root();
    let raw_cpp = std::fs::read_to_string(root.join("libucc-dbus/UccdClient.cpp")).unwrap();
    let cpp = strip_cpp_comments(&raw_cpp);

    const BOOL_METHODS: [&str; 14] = [
        "SetStateMap",
        "SetBatchStateMap",
        "SetActiveProfile",
        "ApplyProfile",
        "SaveCustomProfile",
        "DeleteCustomProfile",
        "SetWebcam",
        "SetDisplayRefreshRate",
        "SetChargingProfile",
        "SetChargingPriority",
        "SetChargeStartThreshold",
        "SetChargeEndThreshold",
        "SetChargeType",
        "SetNVIDIAPowerOffset",
    ];

    // 1. Inspect every callVoidMethod(...) call site (including whitespace before `(`),
    //    normalizing optional QStringLiteral(...), forbidding non-literal method names and
    //    any of the 14 bool-returning D-Bus methods.
    for (idx, _) in cpp.match_indices("callVoidMethod") {
        let prev_char = cpp[..idx].chars().next_back();
        if prev_char.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let after_ident = &cpp[idx + "callVoidMethod".len()..];
        let Some(after_paren) = after_ident.trim_start().strip_prefix('(') else {
            continue;
        };
        if cpp[..idx].trim_end().ends_with("::") {
            let first_arg = after_paren.trim_start();
            let starts_with_cpp_type = first_arg.starts_with("const ")
                || first_arg.starts_with("const\t")
                || first_arg.starts_with("const\n")
                || first_arg.starts_with("const\r");
            let followed_by_def = find_matching_paren(after_paren).is_some_and(|close_rel| {
                let after_close = after_paren[close_rel + 1..].trim_start();
                after_close.starts_with('{')
                    || after_close.strip_prefix("const").is_some_and(|rest| {
                        rest.is_empty()
                            || !rest
                                .as_bytes()
                                .first()
                                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    })
            });
            if starts_with_cpp_type || followed_by_def {
                continue;
            }
        }
        let method = extract_first_string_arg(after_paren).unwrap_or_else(|| {
            let snippet: String = after_paren.chars().take(60).collect();
            panic!(
                "UccdClient.cpp calls callVoidMethod with a non-literal first argument (cannot audit bool-returning methods): {snippet:?}"
            );
        });
        assert!(
            !BOOL_METHODS.contains(&method),
            "UccdClient.cpp discards bool return value of {method} via callVoidMethod"
        );
    }

    // 2. Collect all callMethod<bool, ...>(...) and callBoolAsync[Impl](...) call sites.
    let mut sync_bool_methods = BTreeSet::new();
    for (idx, _) in cpp.match_indices("callMethod<") {
        let after_lt = &cpp[idx + "callMethod<".len()..];
        let Some(gt_rel) = after_lt.find('>') else {
            continue;
        };
        let first_tparam = after_lt[..gt_rel].split(',').next().unwrap_or("").trim();
        if first_tparam != "bool" {
            continue;
        }
        let after_gt = after_lt[gt_rel + 1..].trim_start();
        if let Some(after_paren) = after_gt.strip_prefix('(') {
            if let Some(method) = extract_first_string_arg(after_paren) {
                sync_bool_methods.insert(method);
            }
        }
    }

    let mut async_bool_methods = BTreeSet::new();
    for marker in ["callBoolAsync(", "callBoolAsyncImpl("] {
        for (idx, _) in cpp.match_indices(marker) {
            let prev_char = cpp[..idx].chars().next_back();
            if prev_char.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            if cpp[..idx].trim_end().ends_with("::") {
                continue;
            }
            let after_paren = &cpp[idx + marker.len()..];
            if let Some(method) = extract_first_string_arg(after_paren) {
                async_bool_methods.insert(method);
            }
        }
    }

    // Sync bool methods in UccdClient.cpp must explicitly use callMethod<bool>(...).
    for method in [
        "SetBatchStateMap",
        "SetActiveProfile",
        "ApplyProfile",
        "SaveCustomProfile",
        "DeleteCustomProfile",
        "SetWebcam",
    ] {
        assert!(
            sync_bool_methods.contains(method),
            "UccdClient.cpp must invoke {method} via callMethod<bool>(...)"
        );
    }

    // Async-only bool methods in UccdClient.cpp must explicitly use callBoolAsync(...).
    // (SetStateMap, SetDisplayRefreshRate, SetNVIDIAPowerOffset are listed in kPolkitMethods
    // and remain forbidden from callVoidMethod above, with no direct wrapper in UccdClient.cpp.)
    for method in [
        "SetChargingProfile",
        "SetChargingPriority",
        "SetChargeStartThreshold",
        "SetChargeEndThreshold",
        "SetChargeType",
    ] {
        assert!(
            async_bool_methods.contains(method) || sync_bool_methods.contains(method),
            "UccdClient.cpp must invoke {method} via callBoolAsync(...) or callMethod<bool>(...)"
        );
    }
}

#[test]
fn dist_stages_all_runtime_binaries_from_cargo_target_dir() {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("custom target");
    let bins = target.join("release");
    let dest = target.join("dist");
    fs::create_dir_all(&bins).unwrap();
    let expected = [
        ("uccd", "bin"),
        ("ucc-cli", "bin"),
        ("ucc-desktop-tray", "bin"),
        ("ucc-session-agent", "bin"),
        ("ucc-hardware", "lib/ucc"),
        ("ucc-sleep", "lib/ucc"),
        ("ucc-import-check", "lib/ucc"),
    ];
    let create_executable = |name: &str| {
        let file = bins.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&file, name).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("dist")
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .unwrap()
    };

    create_executable("uccd");
    let incomplete = run();
    assert!(!incomplete.status.success());
    assert!(String::from_utf8_lossy(&incomplete.stderr).contains("ucc-cli"));
    assert!(!dest.exists());

    for (name, _) in expected {
        create_executable(name);
    }
    let complete = run();
    assert!(
        complete.status.success(),
        "{}",
        String::from_utf8_lossy(&complete.stderr)
    );
    for (name, subdir) in expected {
        let file = dest
            .join(subdir)
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(fs::read_to_string(&file).unwrap(), name);
        #[cfg(unix)]
        assert_ne!(file.metadata().unwrap().permissions().mode() & 0o111, 0);
    }
    assert!(dest.join("share/man/man1/ucc-cli.1").is_file());
    assert!(
        fs::metadata(dest.join("share/man/man8/uccd.8"))
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false),
        "dist must stage non-empty share/man/man8/uccd.8"
    );
    assert!(dest.join("lib/systemd/system/uccd.service").is_file());
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(dest.join("lib/systemd/system/uccd-pre-sleep.service")).unwrap(),
        PathBuf::from("uccd-sleep.service")
    );
    #[cfg(not(unix))]
    assert!(dest
        .join("lib/systemd/system/uccd-pre-sleep.service")
        .is_file());
}

#[test]
fn t_m11_6_shell_adapter_boundary_no_cpp_backend_and_no_plasma_tray() {
    let root = repo_root();

    for manifest in ["PKGBUILD", "ucc.spec", "package.nix", "debian/rules"] {
        let text =
            filter_hash_comment_lines(&std::fs::read_to_string(root.join(manifest)).unwrap());
        assert!(
            text.contains("-DBUILD_TRAY=OFF"),
            "{manifest} must disable legacy C++/QML Plasma tray with -DBUILD_TRAY=OFF"
        );
        assert!(
            text.contains("-DUCC_PACKAGE_RUST_RUNTIME=ON"),
            "{manifest} must enable -DUCC_PACKAGE_RUST_RUNTIME=ON"
        );
    }

    let deb_install = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("debian/ucc.install")).unwrap(),
    );
    for gjs_file in [
        "usr/share/gnome-shell/extensions/ucc@uniwill.com/metadata.json",
        "usr/share/gnome-shell/extensions/ucc@uniwill.com/extension.js",
        "usr/share/gnome-shell/extensions/ucc@uniwill.com/uccdClient.js",
        "usr/share/gnome-shell/extensions/ucc@uniwill.com/stylesheet.css",
    ] {
        assert!(
            deb_install.contains(gjs_file),
            "debian/ucc.install must ship pure-GJS adapter file {gjs_file}"
        );
    }
    assert!(
        !deb_install.contains("plasma/plasmoids") && !deb_install.contains("libucc_tray"),
        "debian/ucc.install must not ship retired Plasma tray plugin or QML C++ backend"
    );

    let mut gnome_files = Vec::new();
    collect_files_recursive(&root.join("ucc-gnome"), &mut gnome_files);
    for path in gnome_files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_ne!(
            name,
            "CMakeLists.txt",
            "ucc-gnome must not have native CMake build: {}",
            path.display()
        );
        for forbidden_ext in [".c", ".cpp", ".h", ".hpp", ".so"] {
            assert!(
                !name.ends_with(forbidden_ext),
                "ucc-gnome must remain pure GJS without native file {}",
                path.display()
            );
        }
    }

    let adr03 = std::fs::read_to_string(
        root.join("docs/rust/execution/decisions/ADR-03-shell-embedding-policy.md"),
    )
    .unwrap();
    assert!(
        adr03.contains("ucc-desktop-tray") && adr03.contains("ucc-gnome"),
        "ADR-03 must document ucc-desktop-tray SNI replacement and thin GJS ucc-gnome exception"
    );
}

#[test]
fn t_m11_8_research_probes_excluded_from_runtime_and_attribution_preserved() {
    let root = repo_root();

    for packaging_file in [
        "CMakeLists.txt",
        "libucc-dbus/CMakeLists.txt",
        "PKGBUILD",
        "ucc.spec",
        "package.nix",
        "debian/ucc.install",
        "crates/xtask/src/main.rs",
    ] {
        let raw = std::fs::read_to_string(root.join(packaging_file)).unwrap();
        let text = if packaging_file.ends_with(".rs") {
            filter_slash_comment_lines(&raw)
        } else {
            filter_hash_comment_lines(&raw)
        };
        assert!(
            !text.contains("nvidia_findings"),
            "{packaging_file} must never package or install research probes from nvidia_findings"
        );
    }

    for doc in [
        "COPYING",
        "LICENSE",
        "PROJECT_ORIGINS.md",
        "THIRD_PARTY.md",
        "docs/research/nvidia/README.md",
        "docs/research/nvidia/nvidia_undocumented_api_findings.md",
    ] {
        let path = root.join(doc);
        assert!(path.is_file(), "missing attribution/historical doc {doc}");
        assert!(
            std::fs::metadata(&path).unwrap().len() > 0,
            "attribution/historical doc {doc} must not be empty"
        );
    }
}

#[test]
fn t_pkg_09_gui_ldd_invariant_script_and_ci_wiring() {
    let root = repo_root();

    let script_path = root.join("scripts/check_gui_ldd.sh");
    assert!(
        script_path.is_file(),
        "scripts/check_gui_ldd.sh must exist to enforce ucc-gui shared-library invariants"
    );
    let script = std::fs::read_to_string(&script_path)
        .expect("scripts/check_gui_ldd.sh must be readable UTF-8");
    assert!(
        script.contains("ldd"),
        "scripts/check_gui_ldd.sh must inspect ucc-gui dynamic dependencies via ldd"
    );
    assert!(
        script.contains("not found"),
        "scripts/check_gui_ldd.sh must fail on unresolved 'not found' shared libraries"
    );
    assert!(
        script.contains("KF6"),
        "scripts/check_gui_ldd.sh must forbid KF6 linkage in ucc-gui"
    );
    let checks_qml_quick = (script.contains("Qt6Qml") && script.contains("Qt6Quick"))
        || (script.contains("Qt6") && script.contains("Qml") && script.contains("Quick"));
    assert!(
        checks_qml_quick,
        "scripts/check_gui_ldd.sh must forbid Qt6Qml/Qt6Quick linkage in ucc-gui"
    );
    assert!(
        script.contains("Qt6Bluetooth"),
        "scripts/check_gui_ldd.sh must forbid Qt6Bluetooth linkage in ucc-gui"
    );
    assert!(
        script.contains("libucc-dbus.so") || script.contains(r"libucc-dbus\.so"),
        "scripts/check_gui_ldd.sh must forbid dynamic libucc-dbus.so linkage in ucc-gui"
    );

    let build_yml = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join(".github/workflows/build.yml"))
            .expect(".github/workflows/build.yml must exist"),
    );
    assert!(
        build_yml.contains("scripts/check_gui_ldd.sh"),
        ".github/workflows/build.yml must invoke scripts/check_gui_ldd.sh in CI"
    );
    assert!(
        script.contains("[[ \"$ldd_out\" =~ $pattern ]]") && script.contains("[ \"$rc\" -eq 2 ]"),
        "scripts/check_gui_ldd.sh must use pure-Bash fail-closed regex matching"
    );

    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};

        let spawn_case = |ldd_output: &str, label: &str| {
            Command::new("bash")
                .arg(&script_path)
                .env("UCC_LDD_OUTPUT", ldd_output)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("run check_gui_ldd.sh {label}: {e}"))
        };

        let ok_child = spawn_case(
            "\tlibQt6Widgets.so.6 => /usr/lib/libQt6Widgets.so.6\n\tlibc.so.6 => /usr/lib/libc.so.6\n",
            "clean",
        );
        let empty_child = spawn_case("   \n\t  ", "empty");

        let bad_children: Vec<_> = [
            ("\tlibfoo.so.1 => not found", "FAIL [not found]"),
            (
                "\tlibKF6WidgetsAddons.so.6 => /usr/lib/libKF6WidgetsAddons.so.6",
                "FAIL [KF6]",
            ),
            (
                "\tlibQt6Qml.so.6 => /usr/lib/libQt6Qml.so.6",
                "FAIL [Qt6Qml]",
            ),
            (
                "\tlibQt6Quick.so.6 => /usr/lib/libQt6Quick.so.6",
                "FAIL [Qt6Quick]",
            ),
            (
                "\tlibQt6Bluetooth.so.6 => /usr/lib/libQt6Bluetooth.so.6",
                "FAIL [Qt6Bluetooth]",
            ),
            (
                "\tlibucc-dbus.so => /usr/lib/libucc-dbus.so",
                "FAIL [libucc-dbus.so]",
            ),
            (
                "\tlibucc-dbus-preview.so => /usr/lib/libucc-dbus-preview.so",
                "FAIL [libucc-dbus.so]",
            ),
        ]
        .into_iter()
        .map(|(bad_line, expected_err)| {
            let ldd_output = format!("\tlibc.so.6 => /usr/lib/libc.so.6\n{bad_line}\n");
            (bad_line, expected_err, spawn_case(&ldd_output, "bad"))
        })
        .collect();

        let ok_out = ok_child
            .wait_with_output()
            .expect("wait check_gui_ldd.sh clean");
        let empty_out = empty_child
            .wait_with_output()
            .expect("wait check_gui_ldd.sh empty");
        let bad_outputs: Vec<_> = bad_children
            .into_iter()
            .map(|(bad_line, expected_err, child)| {
                (
                    bad_line,
                    expected_err,
                    child.wait_with_output().expect("wait check_gui_ldd.sh bad"),
                )
            })
            .collect();

        assert!(
            ok_out.status.success(),
            "clean ldd output must exit 0: {}",
            String::from_utf8_lossy(&ok_out.stderr)
        );
        assert_eq!(
            empty_out.status.code(),
            Some(1),
            "whitespace-only ldd output must exit 1"
        );
        let empty_stderr = String::from_utf8_lossy(&empty_out.stderr);
        assert!(
            empty_stderr.contains("ERROR: empty ldd output"),
            "expected empty ldd diagnostic, got: {empty_stderr}"
        );
        for (bad_line, expected_err, out) in bad_outputs {
            assert_eq!(
                out.status.code(),
                Some(1),
                "forbidden ldd line must exit 1: {bad_line}"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains(expected_err),
                "expected `{expected_err}` in stderr for `{bad_line}`, got: {stderr}"
            );
        }
    }
}

#[test]
fn check_versions_cli_and_kernel_dkms_packaging_contracts() {
    use std::process::Command;

    let root = repo_root();
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("check-versions")
        .output()
        .expect("xtask check-versions must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "xtask check-versions failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let workspace_version = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Cargo.toml: "))
        .map(str::trim)
        .expect("check-versions output must report Cargo.toml version");
    assert!(
        !workspace_version.is_empty(),
        "Cargo.toml workspace version must not be empty"
    );

    let expected_tilde = format_tilde_version(workspace_version);
    for manifest in [
        "Cargo.toml",
        "tools/Cargo.toml",
        "CMakeLists.txt",
        "libucc-dbus/CMakeLists.txt",
        "PKGBUILD",
        "ucc.spec",
        "package.nix",
        "debian/changelog",
        "kernel/uwcc-rs/dkms.conf",
        "kernel/uwcc-rs/packaging/arch/PKGBUILD",
    ] {
        let prefix = format!("{manifest}: ");
        let reported = stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(&prefix))
            .map(str::trim);
        let matches = match reported {
            Some(ver) if manifest == "debian/changelog" => {
                ver == workspace_version || format_tilde_version(ver) == expected_tilde
            }
            Some(ver) => ver == workspace_version,
            None => false,
        };
        assert!(
            matches,
            "check-versions output missing matching '{manifest}: {workspace_version}' (got {reported:?}):\n{stdout}"
        );
    }
    let summary = format!("All 10 versioned manifests match {workspace_version}");
    assert!(
        stdout.contains(&summary),
        "check-versions summary missing '{summary}':\n{stdout}"
    );

    let dkms_conf = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("kernel/uwcc-rs/dkms.conf"))
            .expect("kernel/uwcc-rs/dkms.conf must exist"),
    );
    assert!(
        dkms_conf.contains("PACKAGE_NAME=\"uwcc-rs\""),
        "kernel/uwcc-rs/dkms.conf must set PACKAGE_NAME=\"uwcc-rs\""
    );
    let expected_dkms_ver = format!("PACKAGE_VERSION=\"{workspace_version}\"");
    assert!(
        dkms_conf.contains(&expected_dkms_ver),
        "kernel/uwcc-rs/dkms.conf must contain {expected_dkms_ver}"
    );
    assert!(
        dkms_conf.contains("BUILT_MODULE_NAME[0]=\"uwcc_rs\""),
        "kernel/uwcc-rs/dkms.conf must build uwcc_rs module"
    );
    assert!(
        dkms_conf.contains("AUTOINSTALL=\"yes\""),
        "kernel/uwcc-rs/dkms.conf must set AUTOINSTALL=\"yes\""
    );

    let kernel_pkgbuild = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"))
            .expect("kernel/uwcc-rs/packaging/arch/PKGBUILD must exist"),
    );
    assert!(
        kernel_pkgbuild.contains("pkgname=uwcc-dkms"),
        "kernel PKGBUILD must define pkgname=uwcc-dkms"
    );
    let arch_pkgver = match workspace_version.split_once('-') {
        Some((base, pre)) => format!("{base}{}", pre.replace(['-', '.'], "")),
        None => workspace_version.to_string(),
    };
    let expected_pkgver = format!("pkgver={arch_pkgver}");
    assert!(
        kernel_pkgbuild.contains(&expected_pkgver),
        "kernel PKGBUILD must contain {expected_pkgver}"
    );
    if workspace_version.contains('-') {
        let expected_dkms_var = format!("_dkms_ver={workspace_version}");
        assert!(
            kernel_pkgbuild.contains(&expected_dkms_var),
            "kernel PKGBUILD must contain {expected_dkms_var}"
        );
    }
    let conflicts_line = kernel_pkgbuild
        .lines()
        .find(|line| line.trim_start().starts_with("conflicts=("))
        .expect("kernel PKGBUILD must declare conflicts=(...)");
    for conflict in [
        "'tuxedo-drivers'",
        "'tuxedo-drivers-dkms'",
        "'tuxedo-drivers-mechrevo-dkms'",
        "'tuxedo-drivers-mechrevo-cachyos'",
    ] {
        assert!(
            conflicts_line.contains(conflict),
            "kernel PKGBUILD conflicts=(...) must include {conflict}, got: {conflicts_line}"
        );
    }
    assert!(
        kernel_pkgbuild.contains("provides=('uwcc-driver')"),
        "kernel PKGBUILD must provide uwcc-driver"
    );

    for rel in [
        "Kbuild",
        "Makefile",
        "dkms.conf",
        "include/uapi/uwcc.h",
        "src/acpi_shim.h",
        "src/acpi_shim.c",
        "src/uwcc_rs.rs",
        "src/ring_buffer.rs",
        "src/validation.rs",
        "src/validation_gen.rs",
        "udev/99-uwcc.rules",
        "modprobe/uwcc-blacklist-tuxedo.conf",
    ] {
        assert!(
            kernel_pkgbuild.contains(rel),
            "kernel PKGBUILD must install {rel}"
        );
        assert!(
            root.join("kernel/uwcc-rs").join(rel).is_file(),
            "kernel/uwcc-rs/{rel} referenced by kernel PKGBUILD must exist"
        );
    }
}

#[test]
fn migration_plan_and_russian_readme_packaging_contracts() {
    let root = repo_root();

    let migration_plan_path = root.join("docs/rust/MIGRATION_PLAN.md");
    assert!(
        migration_plan_path.is_file(),
        "docs/rust/MIGRATION_PLAN.md must exist"
    );
    let migration_plan = std::fs::read_to_string(&migration_plan_path)
        .expect("docs/rust/MIGRATION_PLAN.md must be readable UTF-8");
    assert!(
        !migration_plan.trim().is_empty(),
        "docs/rust/MIGRATION_PLAN.md must not be empty"
    );
    assert!(
        migration_plan.contains("kernel/uwcc-rs/") && migration_plan.contains("uccd"),
        "docs/rust/MIGRATION_PLAN.md must document uccd and kernel/uwcc-rs/"
    );

    let readme_ru_path = root.join("README.ru.md");
    assert!(readme_ru_path.is_file(), "README.ru.md must exist");
    let readme_ru =
        std::fs::read_to_string(&readme_ru_path).expect("README.ru.md must be readable UTF-8");
    assert!(
        !readme_ru.trim().is_empty(),
        "README.ru.md must not be empty"
    );

    let cmake =
        std::fs::read_to_string(root.join("CMakeLists.txt")).expect("CMakeLists.txt must exist");
    let installs_readme_ru = cmake.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("install(FILES")
            && trimmed.contains("README.ru.md")
            && trimmed.contains("DESTINATION share/doc/ucc")
    });
    assert!(
        installs_readme_ru,
        "CMakeLists.txt must install README.ru.md to share/doc/ucc"
    );
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read directory {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn integration_tests_must_not_use_real_sysfs() {
    let root = repo_root();
    let crates_dir = root.join("crates");
    let mut violations = Vec::new();

    for entry in std::fs::read_dir(&crates_dir).expect("read crates/") {
        let tests_dir = entry.unwrap().path().join("tests");
        if !tests_dir.is_dir() {
            continue;
        }
        let mut rs_files = Vec::new();
        collect_rs_files(&tests_dir, &mut rs_files);
        for file in rs_files {
            if file.ends_with("crates/xtask/tests/packaging_contracts.rs") {
                continue;
            }
            let content = std::fs::read_to_string(&file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", file.display()));
            let mut in_block_comment = 0usize;
            let mut in_dq = false;
            let mut in_raw_str: Option<usize> = None;
            for (idx, line) in content.lines().enumerate() {
                let bytes = line.as_bytes();
                let mut code = String::with_capacity(line.len());
                let mut i = 0usize;
                while i < bytes.len() {
                    if in_block_comment > 0 {
                        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                            in_block_comment += 1;
                            i += 2;
                            continue;
                        }
                        if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                            in_block_comment -= 1;
                            i += 2;
                            continue;
                        }
                        i += 1;
                        continue;
                    }
                    if let Some(hashes) = in_raw_str {
                        if bytes[i] == b'"'
                            && i + 1 + hashes <= bytes.len()
                            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                        {
                            code.push_str(&line[i..i + 1 + hashes]);
                            i += 1 + hashes;
                            in_raw_str = None;
                            continue;
                        }
                        let ch = line[i..].chars().next().unwrap();
                        code.push(ch);
                        i += ch.len_utf8();
                        continue;
                    }
                    if in_dq {
                        let ch = line[i..].chars().next().unwrap();
                        code.push(ch);
                        if ch == '\\' && i + 1 < bytes.len() {
                            let next_ch = line[i + 1..].chars().next().unwrap();
                            code.push(next_ch);
                            i += 1 + next_ch.len_utf8();
                            continue;
                        }
                        if ch == '"' {
                            in_dq = false;
                        }
                        i += ch.len_utf8();
                        continue;
                    }
                    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                        break;
                    }
                    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        in_block_comment += 1;
                        i += 2;
                        continue;
                    }
                    // Detect Rust raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
                    let left_boundary =
                        i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    if left_boundary {
                        let r_pos = if bytes[i] == b'r' {
                            Some(i)
                        } else if matches!(bytes[i], b'b' | b'c')
                            && i + 1 < bytes.len()
                            && bytes[i + 1] == b'r'
                        {
                            Some(i + 1)
                        } else {
                            None
                        };
                        if let Some(rp) = r_pos {
                            let mut h = rp + 1;
                            while h < bytes.len() && bytes[h] == b'#' {
                                h += 1;
                            }
                            if h < bytes.len() && bytes[h] == b'"' {
                                code.push_str(&line[i..=h]);
                                in_raw_str = Some(h - (rp + 1));
                                i = h + 1;
                                continue;
                            }
                        }
                    }
                    // Skip Rust character literals such as `'"'` or `'\''` so they do not toggle `in_dq`.
                    if bytes[i] == b'\'' && i + 1 < bytes.len() {
                        let after_open = i + 1;
                        if bytes[after_open] == b'\\' && after_open + 1 < bytes.len() {
                            let esc_ch = line[after_open + 1..].chars().next().unwrap();
                            let close_idx = after_open + 1 + esc_ch.len_utf8();
                            if close_idx < bytes.len() && bytes[close_idx] == b'\'' {
                                code.push_str(&line[i..=close_idx]);
                                i = close_idx + 1;
                                continue;
                            }
                        } else if bytes[after_open] != b'\'' {
                            let lit_ch = line[after_open..].chars().next().unwrap();
                            let close_idx = after_open + lit_ch.len_utf8();
                            if close_idx < bytes.len() && bytes[close_idx] == b'\'' {
                                code.push_str(&line[i..=close_idx]);
                                i = close_idx + 1;
                                continue;
                            }
                        }
                    }
                    let ch = line[i..].chars().next().unwrap();
                    if ch == '"' {
                        in_dq = true;
                    }
                    code.push(ch);
                    i += ch.len_utf8();
                }
                if code.contains("RealSysfs") {
                    violations.push(format!("{}:{}: {}", file.display(), idx + 1, line.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Integration tests under crates/*/tests/ must use ScopedSysfs or MockSysfs instead of RealSysfs (which blocks temp paths in --release builds):\n{}",
        violations.join("\n")
    );
}

#[test]
fn uwcc_dkms_uapi_v1_minimum_version_floor_consistent_across_packaging() {
    let root = repo_root();

    let pkgbuild = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("PKGBUILD")).expect("PKGBUILD must exist"),
    );
    let pkgbuild_floor = pkgbuild
        .split("uwcc-dkms>=")
        .nth(1)
        .map(|rest| {
            rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '~')
                .next()
                .unwrap_or("")
                .trim()
        })
        .filter(|s| !s.is_empty())
        .expect("PKGBUILD optdepends must declare uwcc-dkms>=<version>");

    let spec = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("ucc.spec")).expect("ucc.spec must exist"),
    );
    let spec_floor = spec
        .lines()
        .find_map(|line| {
            let after = line.split_once("uwcc-dkms")?.1.trim_start();
            let ver_rest = after.strip_prefix(">=")?.trim_start();
            let ver = ver_rest
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '~')
                .next()
                .unwrap_or("")
                .trim();
            (!ver.is_empty()).then_some(ver)
        })
        .expect("ucc.spec must declare uwcc-dkms >= <version>");

    let control = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("debian/control")).expect("debian/control must exist"),
    );
    let control_floor = control
        .lines()
        .find_map(|line| {
            let after = line.split_once("uwcc-dkms")?.1.trim_start();
            let inside = after.strip_prefix('(')?.trim_start();
            let ver_rest = inside.strip_prefix(">=")?.trim_start();
            let ver = ver_rest.split(')').next()?.trim();
            (!ver.is_empty()).then_some(ver)
        })
        .expect("debian/control must declare uwcc-dkms (>= <version>)");

    assert_eq!(
        pkgbuild_floor, spec_floor,
        "uwcc-dkms minimum version floor mismatch between PKGBUILD ({pkgbuild_floor}) and ucc.spec ({spec_floor})"
    );
    assert_eq!(
        pkgbuild_floor, control_floor,
        "uwcc-dkms minimum version floor mismatch between PKGBUILD ({pkgbuild_floor}) and debian/control ({control_floor})"
    );

    let parse_triple = |v: &str| -> (u64, u64, u64) {
        let base = v.split(['-', '~', '+']).next().unwrap_or(v);
        let mut parts = base.split('.');
        let major = parts
            .next()
            .and_then(|p| p.parse().ok())
            .expect("valid major version");
        let minor = parts
            .next()
            .and_then(|p| p.parse().ok())
            .expect("valid minor version");
        let patch = parts
            .next()
            .and_then(|p| p.parse().ok())
            .expect("valid patch version");
        (major, minor, patch)
    };
    let floor_triple = parse_triple(pkgbuild_floor);
    assert!(
        floor_triple > (1, 1, 3)
            || (floor_triple == (1, 1, 3) && !pkgbuild_floor.contains(['~', '-'])),
        "uwcc-dkms UAPI v1 minimum version floor must be >= 1.1.3 (no prerelease suffix on 1.1.3) across PKGBUILD, ucc.spec, and debian/control (got {pkgbuild_floor})"
    );
}

#[test]
fn a4_rc_004_qualified_packages_enforce_install_upgrade_rollback_hooks() {
    let root = repo_root();

    // 1. Arch Linux package (PKGBUILD + ucc.install)
    let arch_pkgbuild = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("PKGBUILD")).expect("PKGBUILD must exist"),
    );
    assert!(
        arch_pkgbuild.contains("install=ucc.install"),
        "PKGBUILD must declare install=ucc.install lifecycle script"
    );
    assert!(
        arch_pkgbuild.contains("backup=(")
            && arch_pkgbuild.contains("etc/xdg/autostart/ucc-desktop-tray.desktop")
            && arch_pkgbuild.contains("etc/xdg/autostart/ucc-session-agent.desktop"),
        "PKGBUILD must mark autostart desktop files in backup=(...) to preserve user overrides"
    );

    let arch_install = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("ucc.install")).expect("ucc.install must exist"),
    );
    for hook in [
        "post_install()",
        "pre_upgrade()",
        "post_upgrade()",
        "pre_remove()",
        "post_remove()",
    ] {
        assert!(
            arch_install.contains(hook),
            "ucc.install must define lifecycle hook {hook}"
        );
    }
    for preservation_marker in [
        "ucc_preserve_settings",
        "ucc_restore_settings",
        "ucc_recover_pacsave_configs",
        "ucc_migrate_sleep_hook",
        "systemctl is-active --quiet uccd.service",
    ] {
        assert!(
            arch_install.contains(preservation_marker),
            "ucc.install missing settings/state preservation guard: {preservation_marker}"
        );
    }
    assert!(
        !arch_install.contains("rm -rf /etc/ucc")
            && !arch_install.contains(r#"rm -rf "$package_root/etc/ucc""#),
        "ucc.install must never wipe /etc/ucc user settings during remove or rollback"
    );

    // 2. RPM package (ucc.spec)
    let spec = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("ucc.spec")).expect("ucc.spec must exist"),
    );
    for req in [
        "Requires(post): systemd",
        "Requires(preun): systemd",
        "Requires(postun): systemd",
        "%config(noreplace) %{_sysconfdir}/xdg/autostart/ucc-desktop-tray.desktop",
        "%config(noreplace) %{_sysconfdir}/xdg/autostart/ucc-session-agent.desktop",
        "%dir %{_sysconfdir}/ucc",
    ] {
        assert!(
            spec.contains(req),
            "ucc.spec missing lifecycle/config-preservation directive: {req}"
        );
    }
    let post_idx = spec.find("\n%post\n").expect("ucc.spec must define %post");
    let preun_idx = spec
        .find("\n%preun\n")
        .expect("ucc.spec must define %preun");
    let postun_idx = spec
        .find("\n%postun\n")
        .expect("ucc.spec must define %postun");
    let files_idx = spec
        .find("\n%files\n")
        .expect("ucc.spec must define %files");
    assert!(
        post_idx < preun_idx && preun_idx < postun_idx && postun_idx < files_idx,
        "ucc.spec lifecycle sections must appear in order: %post < %preun < %postun < %files"
    );
    let spec_post = &spec[post_idx..preun_idx];
    let spec_preun = &spec[preun_idx..postun_idx];
    let spec_postun = &spec[postun_idx..files_idx];

    for marker in [
        r#"if [ "$1" -ge 2 ] && [ -d /run/systemd/system ]; then"#,
        "masked|masked-runtime",
        "%systemd_post uccd.service uccd-sleep.service",
        "%systemd_user_post ucc-desktop-tray.service ucc-session-agent.service",
    ] {
        assert!(
            spec_post.contains(marker),
            "ucc.spec %post missing install/upgrade guard: {marker}"
        );
    }
    for marker in [
        "%systemd_preun uccd.service uccd-pre-sleep.service uccd-sleep.service",
        "%systemd_user_preun ucc-desktop-tray.service ucc-session-agent.service",
    ] {
        assert!(
            spec_preun.contains(marker),
            "ucc.spec %preun missing upgrade-safe systemd preun macro: {marker}"
        );
    }
    for marker in [
        r#"if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then"#,
        "%systemd_postun_with_restart uccd.service",
        "%systemd_postun uccd-sleep.service",
        "%systemd_user_postun ucc-desktop-tray.service ucc-session-agent.service",
    ] {
        assert!(
            spec_postun.contains(marker),
            "ucc.spec %postun missing uninstall/upgrade rollback handling: {marker}"
        );
    }
    assert!(
        !spec_preun.contains("rm -rf") && !spec_postun.contains("rm -rf"),
        "ucc.spec %preun/%postun must not delete /etc/ucc user settings"
    );

    // 3. Debian package (debian/ucc.postinst, debian/ucc.postrm, debian/rules)
    let deb_postinst_raw = std::fs::read_to_string(root.join("debian/ucc.postinst"))
        .expect("debian/ucc.postinst must exist");
    let deb_postrm_raw = std::fs::read_to_string(root.join("debian/ucc.postrm"))
        .expect("debian/ucc.postrm must exist");
    let deb_rules = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("debian/rules")).expect("debian/rules must exist"),
    );

    assert!(
        deb_postinst_raw.contains("#DEBHELPER#"),
        "debian/ucc.postinst must include #DEBHELPER# for debhelper install/upgrade/abort-upgrade hooks"
    );
    assert!(
        deb_postrm_raw.contains("#DEBHELPER#"),
        "debian/ucc.postrm must include #DEBHELPER# for debhelper remove/purge/abort-upgrade hooks"
    );
    let deb_postinst = filter_hash_comment_lines(&deb_postinst_raw);
    let deb_postrm = filter_hash_comment_lines(&deb_postrm_raw);

    for marker in [
        "set -e",
        r#"if [ "$1" = "configure" ]; then"#,
        r#"if [ -n "$2" ]; then"#,
        "masked|masked-runtime",
        "_ucc_keep_sleep_not_persistent",
        "_ucc_restore_sleep_runtime",
        "systemctl reload dbus.service",
    ] {
        assert!(
            deb_postinst.contains(marker),
            "debian/ucc.postinst missing configure/upgrade guard: {marker}"
        );
    }
    assert!(
        !deb_postinst.contains("rm -rf /etc/ucc"),
        "debian/ucc.postinst must never wipe /etc/ucc"
    );

    for marker in [
        "set -e",
        r#"if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then"#,
        r#"if [ "$1" = "purge" ]; then"#,
        "systemctl reload dbus.service",
    ] {
        assert!(
            deb_postrm.contains(marker),
            "debian/ucc.postrm missing remove/purge lifecycle branch: {marker}"
        );
    }
    let purge_idx = deb_postrm
        .find(r#"if [ "$1" = "purge" ]; then"#)
        .expect("debian/ucc.postrm must isolate purge cleanup");
    let before_purge = &deb_postrm[..purge_idx];
    assert!(
        !before_purge.contains("rm -rf /etc/ucc") && !before_purge.contains("/etc/ucc"),
        "debian/ucc.postrm must only delete /etc/ucc inside the explicit purge branch, preserving settings on remove/abort-upgrade"
    );
    let mut if_depth = 0usize;
    let mut purge_end_offset = None;
    let tail = &deb_postrm[purge_idx..];
    let tbytes = tail.as_bytes();
    let mut ti = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;
    fn skip_shell_param_exp(bytes: &[u8], mut i: usize, in_double_quote: bool) -> usize {
        // Assumes bytes[i - 2..i] == b"${"
        let mut depth = 1usize;
        let mut sq = false;
        let mut dq = false;
        while i < bytes.len() && depth > 0 {
            let c = bytes[i];
            if sq {
                if c == b'\'' {
                    sq = false;
                }
                i += 1;
            } else if dq {
                if c == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    i = skip_shell_param_exp(bytes, i + 2, true);
                } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                    i = skip_shell_cmd_sub(bytes, i + 2);
                } else if c == b'"' {
                    dq = false;
                    i += 1;
                } else {
                    i += 1;
                }
            } else if c == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if !in_double_quote && c == b'\'' {
                sq = true;
                i += 1;
            } else if c == b'"' {
                dq = true;
                i += 1;
            } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                i = skip_shell_cmd_sub(bytes, i + 2);
            } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                depth += 1;
                i += 2;
            } else if c == b'}' {
                depth -= 1;
                i += 1;
            } else {
                i += 1;
            }
        }
        i
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CaseState {
        ExpectIn,
        ExpectPatternStart,
        ExpectPatternCont,
        InBody,
    }
    fn skip_shell_cmd_sub(bytes: &[u8], mut i: usize) -> usize {
        // Assumes bytes[i - 2..i] == b"$("
        let mut depth = 1usize;
        // Stack of active `case` blocks: (paren_depth, state).
        let mut case_scopes: Vec<(usize, CaseState)> = Vec::new();
        let mut at_cmd_start = true;
        let mut sq = false;
        let mut dq = false;
        while i < bytes.len() && depth > 0 {
            let c = bytes[i];
            if sq {
                if c == b'\'' {
                    sq = false;
                }
                i += 1;
            } else if dq {
                if c == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    i = skip_shell_param_exp(bytes, i + 2, true);
                } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                    i = skip_shell_cmd_sub(bytes, i + 2);
                } else if c == b'"' {
                    dq = false;
                    i += 1;
                } else {
                    i += 1;
                }
            } else if c == b'\\' && i + 1 < bytes.len() {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                at_cmd_start = false;
                i += 2;
            } else if c == b'#'
                && (i == 0
                    || bytes[i - 1].is_ascii_whitespace()
                    || matches!(
                        bytes[i - 1],
                        b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'\n'
                    ))
            {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if c == b'\'' {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                sq = true;
                at_cmd_start = false;
                i += 1;
            } else if c == b'"' {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                dq = true;
                at_cmd_start = false;
                i += 1;
            } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                i = skip_shell_param_exp(bytes, i + 2, false);
                at_cmd_start = false;
            } else if c == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                i = skip_shell_cmd_sub(bytes, i + 2);
                at_cmd_start = false;
            } else if c == b';'
                && i + 1 < bytes.len()
                && (bytes[i + 1] == b';' || bytes[i + 1] == b'&')
            {
                if let Some((d, st)) = case_scopes.last_mut() {
                    if *d == depth {
                        *st = CaseState::ExpectPatternStart;
                    }
                }
                at_cmd_start = true;
                i += if bytes[i + 1] == b';' && i + 2 < bytes.len() && bytes[i + 2] == b'&' {
                    3
                } else {
                    2
                };
            } else if c == b'|'
                && case_scopes.last().is_some_and(|&(d, st)| {
                    d == depth
                        && matches!(
                            st,
                            CaseState::ExpectPatternStart | CaseState::ExpectPatternCont
                        )
                })
            {
                case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                at_cmd_start = false;
                i += 1;
            } else if matches!(c, b';' | b'\n' | b'&' | b'|' | b'{') {
                at_cmd_start = true;
                i += 1;
            } else if c == b'(' {
                if case_scopes.last().is_some_and(|&(d, st)| {
                    d == depth
                        && matches!(
                            st,
                            CaseState::ExpectPatternStart | CaseState::ExpectPatternCont
                        )
                }) {
                    // Optional leading `(` in a POSIX `case` pattern list.
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                    at_cmd_start = false;
                } else {
                    depth += 1;
                    at_cmd_start = true;
                }
                i += 1;
            } else if c == b')' {
                if case_scopes.last().is_some_and(|&(d, st)| {
                    d == depth
                        && matches!(
                            st,
                            CaseState::ExpectPatternStart | CaseState::ExpectPatternCont
                        )
                }) {
                    // `case ... in pat)` terminator inside `$(...)`, not closing `$(...)`.
                    case_scopes.last_mut().unwrap().1 = CaseState::InBody;
                    at_cmd_start = true;
                    i += 1;
                } else {
                    depth -= 1;
                    at_cmd_start = true;
                    i += 1;
                }
            } else if c == b'}' {
                at_cmd_start = false;
                i += 1;
            } else if c.is_ascii_whitespace()
                || (at_cmd_start
                    && c == b'!'
                    && (i + 1 == bytes.len()
                        || bytes[i + 1].is_ascii_whitespace()
                        || matches!(
                            bytes[i + 1],
                            b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'#' | b'\n'
                        )))
            {
                i += 1;
            } else if c.is_ascii_alphabetic()
                && (i == 0
                    || bytes[i - 1].is_ascii_whitespace()
                    || matches!(
                        bytes[i - 1],
                        b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'\n'
                    ))
            {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let boundary_after = i == bytes.len()
                    || bytes[i].is_ascii_whitespace()
                    || matches!(
                        bytes[i],
                        b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'#' | b'\n'
                    );
                if boundary_after {
                    let word = &bytes[start..i];
                    let cur_case = case_scopes
                        .last()
                        .and_then(|&(d, st)| (d == depth).then_some(st));
                    if word == b"in" && cur_case == Some(CaseState::ExpectIn) {
                        case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternStart;
                        at_cmd_start = true;
                    } else if at_cmd_start
                        && word == b"esac"
                        && matches!(
                            cur_case,
                            Some(CaseState::ExpectPatternStart | CaseState::InBody)
                        )
                    {
                        case_scopes.pop();
                        at_cmd_start = false;
                    } else if matches!(
                        cur_case,
                        Some(CaseState::ExpectPatternStart | CaseState::ExpectPatternCont)
                    ) {
                        case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                        at_cmd_start = false;
                    } else if at_cmd_start && word == b"case" {
                        case_scopes.push((depth, CaseState::ExpectIn));
                        at_cmd_start = false;
                    } else {
                        at_cmd_start = at_cmd_start
                            && matches!(
                                word,
                                b"if" | b"elif" | b"else" | b"then" | b"do" | b"while" | b"until"
                            );
                    }
                } else {
                    if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                        case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                    }
                    at_cmd_start = false;
                }
            } else {
                if case_scopes.last() == Some(&(depth, CaseState::ExpectPatternStart)) {
                    case_scopes.last_mut().unwrap().1 = CaseState::ExpectPatternCont;
                }
                at_cmd_start = false;
                i += 1;
            }
        }
        i
    }
    let mut at_cmd_start = true;
    let mut case_scopes: Vec<CaseState> = Vec::new();
    while ti < tbytes.len() {
        let b = tbytes[ti];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
            ti += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && ti + 1 < tbytes.len() {
                ti += 2;
                continue;
            }
            if b == b'$' && ti + 1 < tbytes.len() && tbytes[ti + 1] == b'{' {
                ti = skip_shell_param_exp(tbytes, ti + 2, true);
                continue;
            }
            if b == b'$' && ti + 1 < tbytes.len() && tbytes[ti + 1] == b'(' {
                ti = skip_shell_cmd_sub(tbytes, ti + 2);
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
            ti += 1;
            continue;
        }
        if b == b'\\' && ti + 1 < tbytes.len() {
            if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            }
            at_cmd_start = false;
            ti += 2;
            continue;
        }
        if b == b'#'
            && (ti == 0
                || tbytes[ti - 1].is_ascii_whitespace()
                || matches!(
                    tbytes[ti - 1],
                    b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'\n'
                ))
        {
            while ti < tbytes.len() && tbytes[ti] != b'\n' {
                ti += 1;
            }
            continue;
        }
        if b == b'\'' {
            if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            }
            in_sq = true;
            at_cmd_start = false;
            ti += 1;
            continue;
        }
        if b == b'"' {
            if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            }
            in_dq = true;
            at_cmd_start = false;
            ti += 1;
            continue;
        }
        // Skip `${...}` parameter expansions so braces/keywords inside them do not affect command boundaries.
        if b == b'$' && ti + 1 < tbytes.len() && tbytes[ti + 1] == b'{' {
            if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            }
            ti = skip_shell_param_exp(tbytes, ti + 2, false);
            at_cmd_start = false;
            continue;
        }
        // Skip `$(...)` command substitutions as a single word token.
        if b == b'$' && ti + 1 < tbytes.len() && tbytes[ti + 1] == b'(' {
            if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            }
            ti = skip_shell_cmd_sub(tbytes, ti + 2);
            at_cmd_start = false;
            continue;
        }
        if b == b';' && ti + 1 < tbytes.len() && (tbytes[ti + 1] == b';' || tbytes[ti + 1] == b'&')
        {
            if let Some(st) = case_scopes.last_mut() {
                *st = CaseState::ExpectPatternStart;
            }
            at_cmd_start = true;
            ti += if tbytes[ti + 1] == b';' && ti + 2 < tbytes.len() && tbytes[ti + 2] == b'&' {
                3
            } else {
                2
            };
            continue;
        }
        if matches!(b, b'|' | b'(')
            && matches!(
                case_scopes.last(),
                Some(CaseState::ExpectPatternStart | CaseState::ExpectPatternCont)
            )
        {
            *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
            at_cmd_start = false;
            ti += 1;
            continue;
        }
        if b == b')' {
            if matches!(
                case_scopes.last(),
                Some(CaseState::ExpectPatternStart | CaseState::ExpectPatternCont)
            ) {
                *case_scopes.last_mut().unwrap() = CaseState::InBody;
            }
            at_cmd_start = true;
            ti += 1;
            continue;
        }
        if matches!(b, b';' | b'\n' | b'&' | b'|' | b'(' | b'{') {
            at_cmd_start = true;
            ti += 1;
            continue;
        }
        if b == b'}' {
            at_cmd_start = false;
            ti += 1;
            continue;
        }
        if b.is_ascii_whitespace()
            || (at_cmd_start
                && b == b'!'
                && (ti + 1 == tbytes.len()
                    || tbytes[ti + 1].is_ascii_whitespace()
                    || matches!(
                        tbytes[ti + 1],
                        b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'#' | b'\n'
                    )))
        {
            ti += 1;
            continue;
        }
        if (at_cmd_start || case_scopes.last() == Some(&CaseState::ExpectIn))
            && b.is_ascii_alphabetic()
            && (ti == 0
                || tbytes[ti - 1].is_ascii_whitespace()
                || matches!(
                    tbytes[ti - 1],
                    b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'\n'
                ))
        {
            let start_tok = ti;
            while ti < tbytes.len() && (tbytes[ti].is_ascii_alphanumeric() || tbytes[ti] == b'_') {
                ti += 1;
            }
            let kw = &tail[start_tok..ti];
            let boundary_after = ti == tbytes.len()
                || tbytes[ti].is_ascii_whitespace()
                || matches!(
                    tbytes[ti],
                    b';' | b'&' | b'|' | b'(' | b')' | b'{' | b'}' | b'#'
                );
            if boundary_after && kw == "in" && case_scopes.last() == Some(&CaseState::ExpectIn) {
                *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternStart;
                at_cmd_start = true;
            } else if boundary_after && at_cmd_start {
                let cur_case = case_scopes.last().copied();
                if kw == "esac"
                    && matches!(
                        cur_case,
                        Some(CaseState::ExpectPatternStart | CaseState::InBody)
                    )
                {
                    case_scopes.pop();
                    at_cmd_start = false;
                } else if matches!(
                    cur_case,
                    Some(CaseState::ExpectPatternStart | CaseState::ExpectPatternCont)
                ) {
                    *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
                    at_cmd_start = false;
                } else {
                    match kw {
                        "case" => {
                            case_scopes.push(CaseState::ExpectIn);
                            at_cmd_start = false;
                        }
                        "if" => {
                            if_depth += 1;
                            at_cmd_start = true;
                        }
                        "then" | "do" | "while" | "until" => {
                            at_cmd_start = true;
                        }
                        "else" | "elif" => {
                            assert_ne!(
                                if_depth, 1,
                                "debian/ucc.postrm purge if-block must not contain `{kw}` branch"
                            );
                            at_cmd_start = true;
                        }
                        "fi" => {
                            if_depth = if_depth.saturating_sub(1);
                            if if_depth == 0 {
                                purge_end_offset = Some(ti);
                                break;
                            }
                            at_cmd_start = false;
                        }
                        _ => {
                            at_cmd_start = false;
                        }
                    }
                }
            } else {
                if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
                    *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
                }
                at_cmd_start = false;
            }
            continue;
        }
        if case_scopes.last() == Some(&CaseState::ExpectPatternStart) {
            *case_scopes.last_mut().unwrap() = CaseState::ExpectPatternCont;
        }
        at_cmd_start = false;
        ti += 1;
    }
    let after_purge =
        &tail[purge_end_offset.expect("debian/ucc.postrm purge if-block missing closing fi")..];
    assert!(
        !after_purge.contains("rm -rf /etc/ucc") && !after_purge.contains("/etc/ucc"),
        "debian/ucc.postrm must not reference /etc/ucc after the closing fi of the purge branch"
    );

    for marker in [
        "override_dh_installsystemd:",
        "dh_installsystemd uccd.service",
        "dh_installsystemd --no-start uccd-sleep.service",
        "dh_installsystemd --no-enable --no-start uccd-pre-sleep.service",
        "override_dh_installsystemduser:",
        "dh_installsystemduser --no-enable --no-start",
    ] {
        assert!(
            deb_rules.contains(marker),
            "debian/rules missing debhelper systemd prerm/postinst/postrm wiring: {marker}"
        );
    }

    // 4. Kernel DKMS package (kernel/uwcc-rs/packaging/arch/PKGBUILD + uwcc-dkms.install)
    let dkms_pkgbuild = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("kernel/uwcc-rs/packaging/arch/PKGBUILD"))
            .expect("kernel/uwcc-rs/packaging/arch/PKGBUILD must exist"),
    );
    assert!(
        dkms_pkgbuild.contains("install=uwcc-dkms.install"),
        "kernel/uwcc-rs/packaging/arch/PKGBUILD must declare install=uwcc-dkms.install"
    );
    let dkms_install = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("kernel/uwcc-rs/packaging/arch/uwcc-dkms.install"))
            .expect("kernel/uwcc-rs/packaging/arch/uwcc-dkms.install must exist"),
    );
    for hook in [
        "_reload_udev()",
        "post_install()",
        "post_upgrade()",
        "post_remove()",
        "[ -d /run/systemd/system ] && command -v udevadm",
        "[ -d /sys/module/uwcc_rs ]",
    ] {
        assert!(
            dkms_install.contains(hook),
            "kernel/uwcc-rs/packaging/arch/uwcc-dkms.install missing lifecycle hook/guard: {hook}"
        );
    }
    assert!(
        !dkms_install.contains("rmmod")
            && !dkms_install.contains("modprobe -r")
            && !dkms_install.contains("/etc/ucc"),
        "uwcc-dkms.install must not forcefully unload active kernel module or touch /etc/ucc"
    );

    #[cfg(unix)]
    {
        use std::process::Command;

        for (shell, rel) in [
            ("bash", "ucc.install"),
            ("bash", "kernel/uwcc-rs/packaging/arch/uwcc-dkms.install"),
            ("sh", "debian/ucc.postinst"),
            ("sh", "debian/ucc.postrm"),
        ] {
            let status = Command::new(shell)
                .arg("-n")
                .arg(root.join(rel))
                .status()
                .unwrap_or_else(|e| panic!("failed to syntax-check {rel} with {shell} -n: {e}"));
            assert!(status.success(), "{shell} -n syntax check failed for {rel}");
        }
    }
}

#[test]
fn t_pkg_installed_version_marker_is_packaged() {
    let root = repo_root();
    let cmake =
        filter_hash_comment_lines(&std::fs::read_to_string(root.join("CMakeLists.txt")).unwrap());
    assert!(
        cmake.contains("installed_version") && cmake.contains("DESTINATION share/ucc"),
        "CMakeLists.txt must actively generate and install share/ucc/installed_version"
    );
    let deb_install = filter_hash_comment_lines(
        &std::fs::read_to_string(root.join("debian/ucc.install")).unwrap(),
    );
    assert!(
        deb_install.contains("usr/share/ucc/installed_version"),
        "debian/ucc.install must actively package usr/share/ucc/installed_version"
    );
    let rpm_spec =
        filter_hash_comment_lines(&std::fs::read_to_string(root.join("ucc.spec")).unwrap());
    assert!(
        rpm_spec.contains("%{_datadir}/ucc/installed_version"),
        "ucc.spec must actively package %{{_datadir}}/ucc/installed_version"
    );
}

fn join_systemd_logical_lines(unit: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut acc = String::new();
    let mut continuing = false;
    for raw in unit.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if !continuing && trimmed.is_empty() {
            continue;
        }
        if !continuing && trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.to_string();
            continue;
        }
        if let Some(prefix) = raw.trim_end().strip_suffix('\\') {
            if !acc.is_empty() {
                acc.push(' ');
            }
            acc.push_str(prefix.trim());
            continuing = true;
        } else {
            if !acc.is_empty() {
                acc.push(' ');
            }
            acc.push_str(trimmed);
            out.push((section.clone(), std::mem::take(&mut acc)));
            continuing = false;
        }
    }
    if !acc.is_empty() {
        out.push((section, acc));
    }
    out
}

fn parse_systemd_list_values(unit: &str, key: &str, split_whitespace: bool) -> Vec<String> {
    let expected_sec = if key == "Conflicts" {
        "[Unit]"
    } else {
        "[Service]"
    };
    let mut out = Vec::new();
    for (sec, line) in join_systemd_logical_lines(unit) {
        if sec != expected_sec {
            continue;
        }
        if let Some((k, val)) = line.split_once('=') {
            if k.trim() == key {
                let trimmed = val.trim();
                if trimmed.is_empty() {
                    out.clear();
                } else if split_whitespace {
                    out.extend(trimmed.split_whitespace().map(|s| s.to_string()));
                } else {
                    out.push(trimmed.to_string());
                }
            }
        }
    }
    out
}

fn parse_systemd_scalars(unit: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for (sec, line) in join_systemd_logical_lines(unit) {
        if sec != "[Service]" && sec != "[Unit]" {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if sec == "[Unit]" && key != "Conflicts" {
                continue;
            }
            map.insert(key.to_string(), v.trim().to_string());
        }
    }
    map
}

fn strip_nix_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_str = false;
    let mut in_multiline_str = false;
    let mut prev_esc = false;
    // Track `${ ... }` interpolations: each entry is `(return_to_multiline, inner_brace_depth)`.
    let mut interp_stack: Vec<(bool, usize)> = Vec::new();
    while i < bytes.len() {
        if in_str {
            if !prev_esc && bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                out.push_str("${");
                in_str = false;
                interp_stack.push((false, 0));
                i += 2;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            if prev_esc {
                prev_esc = false;
            } else if ch == '\\' {
                prev_esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if in_multiline_str {
            if src[i..].starts_with("''\\") {
                let mut step = 3;
                if i + 3 < src.len() {
                    step += src[i + 3..].chars().next().unwrap().len_utf8();
                }
                out.push_str(&src[i..i + step]);
                i += step;
                continue;
            }
            if src[i..].starts_with("''$") || src[i..].starts_with("'''") {
                out.push_str(&src[i..i + 3]);
                i += 3;
                continue;
            }
            if src[i..].starts_with("${") {
                out.push_str("${");
                in_multiline_str = false;
                interp_stack.push((true, 0));
                i += 2;
                continue;
            }
            if src[i..].starts_with("''") {
                out.push_str("''");
                i += 2;
                in_multiline_str = false;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if src[i..].starts_with("''") {
            out.push_str("''");
            i += 2;
            in_multiline_str = true;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        if ch == '"' {
            in_str = true;
        } else if ch == '{' {
            if let Some(top) = interp_stack.last_mut() {
                top.1 += 1;
            }
        } else if ch == '}' {
            if let Some(top) = interp_stack.last_mut() {
                if top.1 == 0 {
                    let ret_ml = top.0;
                    interp_stack.pop();
                    if ret_ml {
                        in_multiline_str = true;
                    } else {
                        in_str = true;
                    }
                } else {
                    top.1 -= 1;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_balanced_nix_block<'a>(src: &'a str, header: &str) -> &'a str {
    let start = src
        .find(header)
        .unwrap_or_else(|| panic!("nix file missing `{header}`"));
    let open_rel = src[start..]
        .find('{')
        .unwrap_or_else(|| panic!("nix block `{header}` missing opening `{{`"));
    let open = start + open_rel;
    let bytes = src.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut in_multiline = false;
    let mut prev_esc = false;
    let mut interp_stack: Vec<(bool, usize)> = Vec::new();
    let mut i = open;
    while i < bytes.len() {
        if in_str {
            if !prev_esc && bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                in_str = false;
                interp_stack.push((false, 0));
                i += 2;
                continue;
            }
            let ch = src[i..].chars().next().unwrap();
            if prev_esc {
                prev_esc = false;
            } else if ch == '\\' {
                prev_esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if in_multiline {
            if src[i..].starts_with("''\\") {
                i += 3;
                if i < src.len() {
                    i += src[i..].chars().next().unwrap().len_utf8();
                }
                continue;
            }
            if src[i..].starts_with("''$") || src[i..].starts_with("'''") {
                i += 3;
                continue;
            }
            if src[i..].starts_with("${") {
                in_multiline = false;
                interp_stack.push((true, 0));
                i += 2;
                continue;
            }
            if src[i..].starts_with("''") {
                in_multiline = false;
                i += 2;
                continue;
            }
            i += src[i..].chars().next().unwrap().len_utf8();
            continue;
        }
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if src[i..].starts_with("''") {
            in_multiline = true;
            i += 2;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        match ch {
            '"' => in_str = true,
            '{' => {
                if let Some(top) = interp_stack.last_mut() {
                    top.1 += 1;
                } else {
                    depth += 1;
                }
            }
            '}' => {
                if let Some(top) = interp_stack.last_mut() {
                    if top.1 == 0 {
                        let ret_ml = top.0;
                        interp_stack.pop();
                        if ret_ml {
                            in_multiline = true;
                        } else {
                            in_str = true;
                        }
                    } else {
                        top.1 -= 1;
                    }
                } else {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let after = src[i + 1..].trim_start();
                        if let Some(after_merge) = after.strip_prefix("//") {
                            if after_merge.trim_start().starts_with('{') {
                                let offset_to_brace = src[i + 1..].find('{').unwrap();
                                i = i + 1 + offset_to_brace;
                                continue;
                            }
                        }
                        return &src[start..=i];
                    }
                }
            }
            _ => {}
        }
        i += ch.len_utf8();
    }
    panic!("nix block `{header}` has unbalanced braces");
}

fn parse_nix_top_level_attrs(section: &str) -> Vec<(String, String)> {
    let cleaned_full = strip_nix_comments(section);
    let cleaned = match (cleaned_full.find('{'), cleaned_full.rfind('}')) {
        (Some(open), Some(close)) if open < close => &cleaned_full[open + 1..close],
        _ => cleaned_full.as_str(),
    };
    let bytes = cleaned.as_bytes();
    let mut attrs = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_dq = false;
    let mut in_indented = false;
    let mut brace_d = 0usize;
    let mut bracket_d = 0usize;
    let mut paren_d = 0usize;
    let mut interp_stack: Vec<(bool, usize)> = Vec::new();
    while i < bytes.len() {
        let ch = cleaned[i..].chars().next().unwrap();
        if in_dq {
            if ch == '\\' && i + 1 < bytes.len() {
                let next_ch = cleaned[i + 1..].chars().next().unwrap();
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if ch == '$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                in_dq = false;
                interp_stack.push((false, 0));
                i += 2;
                continue;
            }
            if ch == '"' {
                in_dq = false;
            }
        } else if in_indented {
            if cleaned[i..].starts_with("''\\") {
                i += 3;
                if i < cleaned.len() {
                    i += cleaned[i..].chars().next().unwrap().len_utf8();
                }
                continue;
            }
            if cleaned[i..].starts_with("''$") || cleaned[i..].starts_with("'''") {
                i += 3;
                continue;
            }
            if cleaned[i..].starts_with("${") {
                in_indented = false;
                interp_stack.push((true, 0));
                i += 2;
                continue;
            }
            if cleaned[i..].starts_with("''") {
                in_indented = false;
                i += 2;
                continue;
            }
        } else {
            if cleaned[i..].starts_with("''") {
                in_indented = true;
                i += 2;
                continue;
            }
            match ch {
                '"' => in_dq = true,
                '{' => {
                    if let Some(top) = interp_stack.last_mut() {
                        top.1 += 1;
                    } else if brace_d == 0
                        && bracket_d == 0
                        && paren_d == 0
                        && cleaned[start..i].trim() == "//"
                    {
                        // Attrset merge `} // { ... }`: skip merge boundary and continue parsing attrs.
                        start = i + 1;
                    } else {
                        brace_d += 1;
                    }
                }
                '}' => {
                    if let Some(top) = interp_stack.last_mut() {
                        if top.1 == 0 {
                            let ret_ml = top.0;
                            interp_stack.pop();
                            if ret_ml {
                                in_indented = true;
                            } else {
                                in_dq = true;
                            }
                        } else {
                            top.1 -= 1;
                        }
                    } else if brace_d == 0 && bracket_d == 0 && paren_d == 0 {
                        // Closing brace before `// { ... }` merge boundary.
                        start = i + 1;
                    } else {
                        brace_d = brace_d.saturating_sub(1);
                    }
                }
                '[' if interp_stack.is_empty() => bracket_d += 1,
                ']' if interp_stack.is_empty() => bracket_d = bracket_d.saturating_sub(1),
                '(' if interp_stack.is_empty() => paren_d += 1,
                ')' if interp_stack.is_empty() => paren_d = paren_d.saturating_sub(1),
                ';' if interp_stack.is_empty()
                    && brace_d == 0
                    && bracket_d == 0
                    && paren_d == 0 =>
                {
                    let stmt = cleaned[start..i].trim();
                    if let Some((k, v)) = stmt.split_once('=') {
                        let key = k.trim().trim_matches('"');
                        let val = v.trim();
                        if !key.is_empty() {
                            attrs.push((key.to_string(), val.to_string()));
                        }
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += ch.len_utf8();
    }
    attrs
}

fn parse_nix_scalars(section: &str) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for (key, val) in parse_nix_top_level_attrs(section) {
        if !val.starts_with('[') && !val.starts_with('{') {
            map.insert(key, val);
        }
    }
    map
}

fn parse_nix_string_list(section: &str, key: &str) -> Vec<String> {
    let raw_val = parse_nix_top_level_attrs(section)
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("nix section missing `{key} = [...]`"));
    let rest = raw_val
        .strip_prefix('[')
        .unwrap_or_else(|| panic!("nix list `{key}` must start with `[`, got `{raw_val}`"));
    let mut items = Vec::new();
    let mut chars = rest.chars().peekable();
    let mut bracket_depth = 1usize;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut val = String::new();
                while let Some(ch) = chars.next() {
                    if ch == '\\' {
                        if let Some(esc) = chars.next() {
                            val.push(esc);
                        }
                    } else if ch == '"' {
                        break;
                    } else {
                        val.push(ch);
                    }
                }
                items.push(val);
            }
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                if bracket_depth == 0 {
                    break;
                }
            }
            w if w.is_whitespace() => {}
            other => {
                panic!(
                    "nix list `{key}` contains unexpected non-string-literal token `{other}` (indented strings or expressions are not allowed in audited hardening lists)"
                );
            }
        }
    }
    assert_eq!(bracket_depth, 0, "nix list `{key}` has unbalanced brackets");
    let trailing: String = chars.collect();
    assert!(
        trailing.trim().is_empty(),
        "nix list `{key}` must not have trailing tokens after `]` (concatenation like `++ [...]` is forbidden): `{trailing}`"
    );
    items
}

#[test]
fn t_pkg_nixos_module_matches_uccd_service_hardening() {
    let root = repo_root();
    let uccd_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("uccd/uccd.service")).unwrap(),
    );
    let sleep_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("uccd/uccd-sleep.service")).unwrap(),
    );
    let session_svc = filter_systemd_comment_lines(
        &std::fs::read_to_string(root.join("packaging/systemd/ucc-session-agent.service")).unwrap(),
    );
    let nix_mod =
        strip_nix_comments(&std::fs::read_to_string(root.join("nix/nixos-module.nix")).unwrap());
    let uccd_section = extract_balanced_nix_block(&nix_mod, "systemd.services.uccd =");
    let sleep_section = extract_balanced_nix_block(&nix_mod, "systemd.services.uccd-sleep =");
    let uccd_svc_cfg = extract_balanced_nix_block(uccd_section, "serviceConfig =");
    let sleep_svc_cfg = extract_balanced_nix_block(sleep_section, "serviceConfig =");

    let uccd_scalars = parse_systemd_scalars(&uccd_svc);
    let sleep_scalars = parse_systemd_scalars(&sleep_svc);
    let nix_uccd_scalars = parse_nix_scalars(uccd_svc_cfg);
    let nix_sleep_scalars = parse_nix_scalars(sleep_svc_cfg);

    // 1. Exact list parity between systemd units and NixOS serviceConfig.
    for (label, svc, nix_sec, expected_caps, expected_devs) in [
        (
            "uccd",
            &uccd_svc,
            uccd_svc_cfg,
            vec!["CAP_NET_ADMIN", "CAP_SYS_ADMIN", "CAP_LINUX_IMMUTABLE"],
            vec![
                "char-misc rw",
                "char-hidraw rw",
                "char-drm r",
                "char-nvidia-frontend rw",
                "char-nvidia-caps rw",
            ],
        ),
        (
            "uccd-sleep",
            &sleep_svc,
            sleep_svc_cfg,
            vec!["CAP_SYS_ADMIN"],
            vec!["char-misc rw"],
        ),
    ] {
        let svc_caps = parse_systemd_list_values(svc, "CapabilityBoundingSet", true);
        let nix_caps = parse_nix_string_list(nix_sec, "CapabilityBoundingSet");
        assert_eq!(
            svc_caps, expected_caps,
            "{label}.service CapabilityBoundingSet mismatch"
        );
        assert_eq!(
            nix_caps, svc_caps,
            "nix/nixos-module.nix {label} CapabilityBoundingSet must match {label}.service"
        );
        assert!(
            !svc_caps.iter().any(|c| c == "CAP_SYS_RAWIO"),
            "{label} must not grant CAP_SYS_RAWIO"
        );

        let svc_devs = parse_systemd_list_values(svc, "DeviceAllow", false);
        let nix_devs = parse_nix_string_list(nix_sec, "DeviceAllow");
        assert_eq!(
            svc_devs, expected_devs,
            "{label}.service DeviceAllow mismatch"
        );
        assert_eq!(
            nix_devs, svc_devs,
            "nix/nixos-module.nix {label} DeviceAllow must match {label}.service"
        );

        let svc_ro = parse_systemd_list_values(svc, "ReadOnlyPaths", true);
        let nix_ro = parse_nix_string_list(nix_sec, "ReadOnlyPaths");
        assert_eq!(
            nix_ro, svc_ro,
            "nix/nixos-module.nix {label} ReadOnlyPaths must match {label}.service"
        );
        assert!(
            svc_ro.iter().all(|p| p.starts_with('-')),
            "all {label} ReadOnlyPaths must carry '-' prefix: {svc_ro:?}"
        );

        let svc_rw = parse_systemd_list_values(svc, "ReadWritePaths", true);
        let nix_rw = parse_nix_string_list(nix_sec, "ReadWritePaths");
        assert_eq!(
            nix_rw, svc_rw,
            "nix/nixos-module.nix {label} ReadWritePaths must match {label}.service"
        );

        let svc_sc = parse_systemd_list_values(svc, "SystemCallFilter", false);
        let nix_sc = parse_nix_string_list(nix_sec, "SystemCallFilter");
        assert_eq!(
            nix_sc, svc_sc,
            "nix/nixos-module.nix {label} SystemCallFilter must match {label}.service"
        );
        assert_eq!(
            svc_sc,
            vec![
                "@system-service",
                "~@mount @reboot @swap @clock @module @debug @obsolete @cpu-emulation"
            ],
            "{label} SystemCallFilter mismatch"
        );

        let svc_af = parse_systemd_list_values(svc, "RestrictAddressFamilies", true);
        let nix_af = parse_nix_string_list(nix_sec, "RestrictAddressFamilies");
        assert_eq!(
            nix_af, svc_af,
            "nix/nixos-module.nix {label} RestrictAddressFamilies must match {label}.service"
        );
    }

    // 2. Conflicts parity for uccd.
    let svc_conflicts = parse_systemd_list_values(&uccd_svc, "Conflicts", true);
    let nix_conflicts = parse_nix_string_list(uccd_section, "conflicts");
    assert_eq!(
        svc_conflicts,
        vec!["tccd.service", "tuxedo-power.service"],
        "uccd.service Conflicts mismatch"
    );
    assert_eq!(
        nix_conflicts, svc_conflicts,
        "nix/nixos-module.nix uccd conflicts must match uccd.service"
    );

    // 3. ProtectKernelModules parity: absent in uccd, enabled in uccd-sleep.
    assert!(!uccd_scalars.contains_key("ProtectKernelModules"));
    assert!(!nix_uccd_scalars.contains_key("ProtectKernelModules"));
    assert_eq!(
        sleep_scalars
            .get("ProtectKernelModules")
            .map(String::as_str),
        Some("yes")
    );
    assert_eq!(
        nix_sleep_scalars
            .get("ProtectKernelModules")
            .map(String::as_str),
        Some("true")
    );

    // 4. Last-wins scalar sandbox hardening parity across both units and NixOS serviceConfig.
    for (key, expected_svc, expected_nix) in [
        ("User", "root", "\"root\""),
        ("UMask", "0077", "\"0077\""),
        ("RuntimeDirectoryMode", "0700", "\"0700\""),
        ("PrivateTmp", "yes", "true"),
        ("ProtectSystem", "strict", "\"strict\""),
        ("ProtectHome", "yes", "true"),
        ("ProtectKernelTunables", "yes", "true"),
        ("ProtectKernelLogs", "yes", "true"),
        ("ProtectControlGroups", "yes", "true"),
        ("ProtectClock", "yes", "true"),
        ("ProtectHostname", "yes", "true"),
        ("PrivateIPC", "yes", "true"),
        ("KeyringMode", "private", "\"private\""),
        ("DevicePolicy", "closed", "\"closed\""),
        ("RestrictNamespaces", "yes", "true"),
        ("RestrictSUIDSGID", "yes", "true"),
        ("RestrictRealtime", "yes", "true"),
        ("SystemCallArchitectures", "native", "\"native\""),
        ("SystemCallErrorNumber", "EPERM", "\"EPERM\""),
        ("LockPersonality", "yes", "true"),
        ("MemoryDenyWriteExecute", "yes", "true"),
    ] {
        assert_eq!(
            uccd_scalars.get(key).map(String::as_str),
            Some(expected_svc),
            "uccd.service scalar `{key}` mismatch"
        );
        assert_eq!(
            sleep_scalars.get(key).map(String::as_str),
            Some(expected_svc),
            "uccd-sleep.service scalar `{key}` mismatch"
        );
        assert_eq!(
            nix_uccd_scalars.get(key).map(String::as_str),
            Some(expected_nix),
            "nix uccd serviceConfig `{key}` mismatch"
        );
        assert_eq!(
            nix_sleep_scalars.get(key).map(String::as_str),
            Some(expected_nix),
            "nix uccd-sleep serviceConfig `{key}` mismatch"
        );
    }

    // Unit-specific directory modes, NoNewPrivileges, and resource limits.
    for (key, expected_svc, expected_nix) in [
        ("StateDirectoryMode", "0700", "\"0700\""),
        ("ConfigurationDirectoryMode", "0755", "\"0755\""),
        ("NoNewPrivileges", "true", "true"),
        ("TasksMax", "128", "128"),
        ("MemoryMax", "512M", "\"512M\""),
    ] {
        assert_eq!(
            uccd_scalars.get(key).map(String::as_str),
            Some(expected_svc),
            "uccd.service `{key}` mismatch"
        );
        assert_eq!(
            nix_uccd_scalars.get(key).map(String::as_str),
            Some(expected_nix),
            "nix uccd `{key}` mismatch"
        );
    }
    for (key, expected_svc, expected_nix) in [
        ("NoNewPrivileges", "yes", "true"),
        ("TasksMax", "64", "64"),
        ("MemoryMax", "128M", "\"128M\""),
    ] {
        assert_eq!(
            sleep_scalars.get(key).map(String::as_str),
            Some(expected_svc),
            "uccd-sleep.service `{key}` mismatch"
        );
        assert_eq!(
            nix_sleep_scalars.get(key).map(String::as_str),
            Some(expected_nix),
            "nix uccd-sleep `{key}` mismatch"
        );
    }

    // 5. User unit `packaging/systemd/ucc-session-agent.service` hardening contract.
    let session_scalars = parse_systemd_scalars(&session_svc);
    assert!(
        !session_scalars.contains_key("PrivateTmp"),
        "ucc-session-agent.service must omit PrivateTmp so X11/XWayland sockets remain reachable"
    );
    for (key, expected) in [
        ("NoNewPrivileges", "yes"),
        ("LockPersonality", "yes"),
        ("RestrictNamespaces", "yes"),
        ("RestrictAddressFamilies", "AF_UNIX"),
        ("RestrictSUIDSGID", "yes"),
        ("RestrictRealtime", "yes"),
        ("SystemCallArchitectures", "native"),
    ] {
        assert_eq!(
            session_scalars.get(key).map(String::as_str),
            Some(expected),
            "ucc-session-agent.service missing/changed `{key}={expected}`"
        );
    }
}

#[test]
fn root_makefile_version_normalization_and_injection_guards() {
    let root = repo_root();
    let cargo_toml =
        std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let cargo_doc = toml_edit::Document::parse(cargo_toml.as_str())
        .expect("root Cargo.toml must be valid TOML");
    let canonical_version = cargo_doc
        .get("workspace")
        .and_then(|w| w.as_table_like())
        .and_then(|w| w.get("package"))
        .and_then(|p| p.as_table_like())
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .expect("Cargo.toml must declare [workspace.package] version")
        .to_string();

    let print_name = std::process::Command::new("make")
        .args(["-s", "print-name"])
        .env_remove("VERSION")
        .env_remove("_NL")
        .current_dir(&root)
        .output()
        .expect("invoke make -s print-name");
    assert!(
        print_name.status.success(),
        "make -s print-name failed: {}",
        String::from_utf8_lossy(&print_name.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&print_name.stdout).trim(),
        format!("ucc-{canonical_version}")
    );

    // RPM_VERSION and DEB_VERSION tilde normalization for prerelease versions.
    let norm = std::process::Command::new("make")
        .args([
            "-s",
            "-f",
            "Makefile",
            "--eval",
            r#"print-rpm-deb: ; @printf '%s|%s\n' '$(RPM_VERSION)' '$(DEB_VERSION)'"#,
            "VERSION=1.2.0-rc1-2",
            "print-rpm-deb",
        ])
        .env_remove("VERSION")
        .env_remove("_NL")
        .current_dir(&root)
        .output()
        .expect("invoke make RPM_VERSION/DEB_VERSION normalization check");
    assert!(
        norm.status.success(),
        "make normalization check failed: {}",
        String::from_utf8_lossy(&norm.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&norm.stdout).trim(),
        "1.2.0~rc1.2|1.2.0~rc1.2"
    );

    // Fail-closed rejection of recursive $(shell ...), newline, quote, and shell metachar payloads.
    let tmp = tempfile::tempdir().expect("tempdir");
    let canary = tmp.path().join("pwn_canary");
    let canary_str = canary.display().to_string();

    let cli_payloads = [
        format!("VERSION=1.0.0$(shell touch {canary_str})"),
        format!("VERSION=1.0.0\n$(shell touch {canary_str})"),
        "VERSION=1.0.0\n".to_string(),
        "VERSION=1.0.0\nfoo".to_string(),
        format!("VERSION=1.0.0'$(touch {canary_str})'"),
        format!("VERSION=1.0.0';touch {canary_str};'"),
        format!("VERSION=1.0.0;touch {canary_str}"),
    ];
    for payload in &cli_payloads {
        let out = std::process::Command::new("make")
            .args(["-s", "print-name", payload])
            .env_remove("VERSION")
            .env_remove("_NL")
            .current_dir(&root)
            .output()
            .expect("invoke make with malicious CLI VERSION");
        assert!(
            !out.status.success(),
            "Makefile must reject malicious CLI payload `{payload}`"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Invalid VERSION"),
            "expected `Invalid VERSION` diagnostic for CLI payload `{payload}`, got: {stderr}"
        );
        assert!(
            !canary.exists(),
            "Makefile must not execute commands for CLI payload `{payload}`"
        );
    }

    let env_payload = format!("1.0.0$(shell touch {canary_str})");
    let env_out = std::process::Command::new("make")
        .args(["-s", "-e", "print-name"])
        .env_remove("_NL")
        .env("VERSION", &env_payload)
        .current_dir(&root)
        .output()
        .expect("invoke make -e with malicious env VERSION");
    assert!(
        !env_out.status.success(),
        "Makefile must reject malicious env VERSION under make -e"
    );
    let env_stderr = String::from_utf8_lossy(&env_out.stderr);
    assert!(
        env_stderr.contains("Invalid VERSION"),
        "expected `Invalid VERSION` diagnostic for env VERSION, got: {env_stderr}"
    );
    assert!(
        !canary.exists(),
        "Makefile must not execute commands for malicious env VERSION under make -e"
    );

    // `_NL=""` under `make -e` must NOT bypass trailing-newline rejection.
    let nl_bypass_out = std::process::Command::new("make")
        .args(["-s", "-e", "print-name"])
        .env("_NL", "")
        .env("VERSION", "1.0.0\n")
        .current_dir(&root)
        .output()
        .expect("invoke make -e with _NL='' and trailing newline VERSION");
    assert!(
        !nl_bypass_out.status.success(),
        "Makefile must reject trailing-newline VERSION even with _NL='' under make -e"
    );
    let nl_stderr = String::from_utf8_lossy(&nl_bypass_out.stderr);
    assert!(
        nl_stderr.contains("Invalid VERSION"),
        "expected `Invalid VERSION` diagnostic for trailing-newline VERSION, got: {nl_stderr}"
    );

    // All 7 derived internal variables must use `override` so `make -e` cannot inject commands.
    let probe_mk = tmp.path().join("probe_derived.mk");
    std::fs::write(
        &probe_mk,
        "include Makefile\nprint-derived:\n\t@printf \"%s\\n\" \"$(DISTNAME)\" \"$(RPM_VERSION)\" \"$(DEB_VERSION)\" \"$(ARCHIVE)\" \"$(DIST_TMPDIR)\" \"$(GITHASH)\" \"$(RELEASE_TS)\"\n",
    )
    .expect("write probe makefile");
    for derived_var in [
        "DISTNAME",
        "RPM_VERSION",
        "DEB_VERSION",
        "ARCHIVE",
        "DIST_TMPDIR",
        "GITHASH",
        "RELEASE_TS",
    ] {
        let derived_out = std::process::Command::new("make")
            .arg("-s")
            .arg("-e")
            .arg("-f")
            .arg(&probe_mk)
            .arg("print-derived")
            .env_remove("VERSION")
            .env_remove("_NL")
            .env(derived_var, format!("$(shell touch {canary_str})"))
            .current_dir(&root)
            .output()
            .expect("invoke make -e with malicious derived var");
        assert!(
            derived_out.status.success(),
            "make -e with overridden derived var `{derived_var}` should ignore env and succeed: {}",
            String::from_utf8_lossy(&derived_out.stderr)
        );
        assert!(
            !canary.exists(),
            "Makefile must not execute env `{derived_var}` payload under make -e"
        );
    }
}

#[test]
fn strip_nix_comments_ignores_preceding_block_comment_before_service_block() {
    let fixture = r#"
{
  /* systemd.services.uccd = {
       serviceConfig = { ConfigurationDirectory = "fake"; };
     }; */
  systemd.services.uccd = {
    serviceConfig = {
      ConfigurationDirectory = "ucc";
      RestrictAddressFamilies = [ "AF_UNIX" "AF_NETLINK" ];
    };
  };
}
"#;
    let stripped = strip_nix_comments(fixture);
    let block = extract_balanced_nix_block(&stripped, "systemd.services.uccd =");
    assert!(
        block.contains("ConfigurationDirectory = \"ucc\";"),
        "expected real systemd.services.uccd block after stripping preceding /* ... */ comment, got: {block}"
    );
    assert!(
        !block.contains("fake"),
        "commented-out systemd.services.uccd block must not be matched: {block}"
    );
}
