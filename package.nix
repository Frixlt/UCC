# SPDX-License-Identifier: GPL-3.0-or-later
{
  lib,
  dbus,
  fontconfig,
  iw,
  libGL,
  libxkbcommon,
  wayland,
  xorg,
  stdenv,
  cargo,
  rustc,
  rustPlatform,
  pkg-config,
  systemdMinimal,
  makeBinaryWrapper,
  tuxedo-drivers ? null,
  src ? ./., # default to the source tree containing this file
  version ? "1.3.0-rc.1",
}:

let
  filteredSrc =
    if lib.isDerivation src then
      src
    else
      lib.cleanSourceWith {
        inherit src;
        filter =
          path: type:
          let
            rel = lib.removePrefix "${toString src}/" (toString path);
          in
          lib.cleanSourceFilter path type
          && (
            !(lib.hasPrefix "docs/" rel)
            || lib.elem rel [
              "docs/BUILDING.md"
              "docs/COMPARISON.md"
              "docs/TESTING.md"
              "docs/design"
              "docs/design/v2-phase-a"
              "docs/design/v2-phase-a/tokens.json"
            ]
          )
          && !(lib.elem rel [
            ".github"
            "AGENTS.md"
            "CONTRIBUTING.md"
            "Makefile"
            "PKGBUILD"
            "SECURITY.md"
            "build"
            "cliff.toml"
            "contrib"
            "debian"
            "deny.toml"
            "dist"
            "evidence"
            "extra-fixtures"
            "flake.lock"
            "flake.nix"
            "kernel"
            "nix"
            "package.nix"
            "run-preview.sh"
            "screenshots"
            "scripts"
            "specs"
            "stand-fixtures"
            "target"
            "tests"
            "tools"
            "treefmt.nix"
            "ucc.install"
            "ucc.spec"
          ]);
      };

  uiCargoDeps = rustPlatform.importCargoLock {
    lockFile =
      if lib.isPath src then src + "/crates/ucc-ui/Cargo.lock" else "${src}/crates/ucc-ui/Cargo.lock";
  };

  uiRuntimeLibs = [
    wayland
    libxkbcommon
    libGL
    fontconfig
    xorg.libxcb
    xorg.libX11
    xorg.libXcursor
    xorg.libXi
    xorg.libXrandr
  ];
in
stdenv.mkDerivation {
  pname = "ucc";
  inherit version;

  src = filteredSrc;

  cargoDeps = rustPlatform.importCargoLock {
    lockFile = if lib.isPath src then src + "/Cargo.lock" else "${src}/Cargo.lock";
  };

  nativeBuildInputs = [
    cargo
    rustc
    rustPlatform.cargoSetupHook
    pkg-config
    makeBinaryWrapper
  ];

  buildInputs =
    uiRuntimeLibs
    ++ lib.optionals (tuxedo-drivers != null) [
      tuxedo-drivers
    ];

  postPatch = ''
    rustSourceRoot="$PWD"
    # NixOS does not populate /usr/bin; bake store/system paths into trusted
    # executable allowlists so ucc-sleep and PowerDeviceController work in release builds.
    substituteInPlace crates/uccd/src/sleep_state.rs \
      --replace-fail '"/usr/bin/systemctl"' '"${systemdMinimal}/bin/systemctl"'
    substituteInPlace crates/ucc-hardware/src/devices/controller.rs \
      --replace-fail '"/bin/systemctl",' '"/bin/systemctl", "${systemdMinimal}/bin/systemctl",' \
      --replace-fail '"/sbin/iw",' '"/sbin/iw", "${iw}/bin/iw",' \
      --replace-fail 'Self::new("/sys", "/proc", default_process_runner(), "/usr/bin")' 'Self::new("/sys", "/proc", default_process_runner(), "/run/current-system/sw/bin")'
    substituteInPlace crates/uccd/src/backend/system_info.rs \
      --replace-fail 'self.sys_root.join("usr/share/ucc/installed_version")' 'self.sys_root.join("run/current-system/sw/share/ucc/installed_version")'
  '';

  buildPhase = ''
    runHook preBuild
    (
      cd "$rustSourceRoot"
      sep=$(printf '\037')
      encoded_rustflags=""
      if [ -n "''${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
        encoded_rustflags="$CARGO_ENCODED_RUSTFLAGS"
      elif [ -n "''${RUSTFLAGS:-}" ]; then
        set -f; set -- $RUSTFLAGS; set +f
        if [ "$#" -gt 0 ]; then
          old_ifs="$IFS"; IFS="$sep"; encoded_rustflags="$*"; IFS="$old_ifs"
        fi
      fi
      remap_src="--remap-path-prefix=$rustSourceRoot=."
      remap_cargo="--remap-path-prefix=''${CARGO_HOME:-$NIX_BUILD_TOP/.cargo}=/cargo"
      if [ -n "$encoded_rustflags" ]; then
        encoded_rustflags="''${encoded_rustflags}''${sep}''${remap_src}''${sep}''${remap_cargo}"
      else
        encoded_rustflags="''${remap_src}''${sep}''${remap_cargo}"
      fi
      unset RUSTFLAGS

      CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" \
        cargo build --workspace --exclude xtask --bins --release --locked --offline -j "$NIX_BUILD_CORES" --target-dir "$NIX_BUILD_TOP/rust-target"

      CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" \
        cargo build --manifest-path crates/ucc-ui/Cargo.toml \
          --config 'source.crates-io.replace-with="vendored-sources"' \
          --config 'source.vendored-sources.directory="${uiCargoDeps}"' \
          --release --locked --offline -j "$NIX_BUILD_CORES" --target-dir "$NIX_BUILD_TOP/rust-ui-target"
    )
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    for bin in uccd ucc-cli ucc-desktop-tray ucc-session-agent; do
      install -Dm755 "$NIX_BUILD_TOP/rust-target/release/$bin" "$out/bin/$bin"
    done
    install -Dm755 "$NIX_BUILD_TOP/rust-ui-target/release/ucc-ui" "$out/bin/ucc-ui"
    for helper in ucc-hardware ucc-sleep ucc-import-check; do
      install -Dm755 "$NIX_BUILD_TOP/rust-target/release/$helper" "$out/lib/ucc/$helper"
    done

    # Systemd units
    install -Dm644 "$rustSourceRoot/uccd/uccd.service" "$out/lib/systemd/system/uccd.service"
    install -Dm644 "$rustSourceRoot/uccd/uccd-sleep.service" "$out/lib/systemd/system/uccd-sleep.service"
    ln -sfn uccd-sleep.service "$out/lib/systemd/system/uccd-pre-sleep.service"
    install -Dm644 "$rustSourceRoot/packaging/systemd/ucc-desktop-tray.service" \
      "$out/lib/systemd/user/ucc-desktop-tray.service"
    install -Dm644 "$rustSourceRoot/packaging/systemd/ucc-session-agent.service" \
      "$out/lib/systemd/user/ucc-session-agent.service"

    # D-Bus and Polkit
    install -Dm644 "$rustSourceRoot/uccd/com.uniwill.uccd.service" \
      "$out/share/dbus-1/system-services/com.uniwill.uccd.service"
    install -Dm644 "$rustSourceRoot/uccd/com.uniwill.uccd.conf" \
      "$out/share/dbus-1/system.d/com.uniwill.uccd.conf"
    install -Dm644 "$rustSourceRoot/uccd/com.uniwill.uccd.policy" \
      "$out/share/polkit-1/actions/com.uniwill.uccd.policy"

    # Desktop entry & XDG autostart
    install -Dm644 "$rustSourceRoot/packaging/desktop/ucc-ui.desktop" \
      "$out/share/applications/ucc-ui.desktop"
    install -Dm644 "$rustSourceRoot/packaging/xdg/autostart/ucc-desktop-tray.desktop" \
      "$out/etc/xdg/autostart/ucc-desktop-tray.desktop"
    install -Dm644 "$rustSourceRoot/ucc-session/ucc-session-agent.desktop" \
      "$out/etc/xdg/autostart/ucc-session-agent.desktop"

    # Version marker & manpage
    install -dm755 "$out/share/ucc"
    printf '%s\n' "${version}" > "$out/share/ucc/installed_version"
    install -Dm644 "$rustSourceRoot/uccd/uccd.8" "$out/share/man/man8/uccd.8"

    # GNOME Shell extension
    gnome_dir="$out/share/gnome-shell/extensions/ucc@uniwill.com"
    install -Dm644 "$rustSourceRoot/ucc-gnome/metadata.json" "$gnome_dir/metadata.json"
    install -Dm644 "$rustSourceRoot/ucc-gnome/extension.js" "$gnome_dir/extension.js"
    install -Dm644 "$rustSourceRoot/ucc-gnome/uccdClient.js" "$gnome_dir/uccdClient.js"
    install -Dm644 "$rustSourceRoot/ucc-gnome/stylesheet.css" "$gnome_dir/stylesheet.css"

    # Icons
    install -Dm644 "$rustSourceRoot/icons/ucc-gui.svg" "$out/share/icons/hicolor/scalable/apps/ucc-gui.svg"
    install -Dm644 "$rustSourceRoot/icons/ucc-tray.svg" "$out/share/icons/hicolor/scalable/apps/ucc-tray.svg"
    for sz in 16 24 32 48 64 128; do
      install -Dm644 "$rustSourceRoot/icons/ucc-gui_''${sz}.png" \
        "$out/share/icons/hicolor/''${sz}x''${sz}/apps/ucc-gui.png"
      install -Dm644 "$rustSourceRoot/icons/ucc-tray_''${sz}.png" \
        "$out/share/icons/hicolor/''${sz}x''${sz}/apps/ucc-tray.png"
    done

    # Docs
    for doc in LICENSE COPYING THIRD_PARTY.md PROJECT_ORIGINS.md README.md README.ru.md CHANGELOG.md; do
      install -Dm644 "$rustSourceRoot/$doc" "$out/share/doc/ucc/$doc"
    done
  ''
  + lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    install -d \
      "$out/share/man/man1" \
      "$out/share/bash-completion/completions" \
      "$out/share/zsh/site-functions" \
      "$out/share/fish/vendor_completions.d"
    "$out/bin/ucc-cli" man > "$out/share/man/man1/ucc-cli.1"
    "$out/bin/ucc-cli" completions bash > "$out/share/bash-completion/completions/ucc-cli"
    "$out/bin/ucc-cli" completions zsh > "$out/share/zsh/site-functions/_ucc-cli"
    "$out/bin/ucc-cli" completions fish > "$out/share/fish/vendor_completions.d/ucc-cli.fish"
  ''
  + ''
    runHook postInstall
  '';

  postFixup = ''
    wrapProgram "$out/bin/ucc-ui" \
      --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath uiRuntimeLibs}"
    # Keep $out/bin/uccd unwrapped so /proc/<pid>/comm remains "uccd" for `uccd --stop`.
    wrapProgram "$out/bin/ucc-session-agent" \
      --prefix PATH : "${lib.makeBinPath [ dbus ]}"

    # The upstream unit/DBus activation files use /usr/bin paths which do not
    # exist on NixOS. Patch paths to the store so they are usable via
    # `systemd.packages` / `services.dbus.packages`.
    if [ -f "$out/lib/systemd/system/uccd.service" ]; then
      substituteInPlace "$out/lib/systemd/system/uccd.service" \
        --replace-fail "/usr/bin/uccd" "$out/bin/uccd"
    fi
    if [ -f "$out/share/dbus-1/system-services/com.uniwill.uccd.service" ]; then
      substituteInPlace "$out/share/dbus-1/system-services/com.uniwill.uccd.service" \
        --replace-fail "/usr/bin/uccd" "$out/bin/uccd"
    fi
    if [ -f "$out/lib/systemd/system/uccd.service" ] && grep -q '/usr/lib/ucc/ucc-hardware' "$out/lib/systemd/system/uccd.service"; then
      substituteInPlace "$out/lib/systemd/system/uccd.service" \
        --replace-fail "/usr/lib/ucc/ucc-hardware" "$out/lib/ucc/ucc-hardware"
    fi
    substituteInPlace "$out/lib/systemd/system/uccd-sleep.service" \
      --replace-fail "/usr/lib/ucc/ucc-sleep" "$out/lib/ucc/ucc-sleep"

    if [ -f "$out/lib/systemd/user/ucc-desktop-tray.service" ]; then
      substituteInPlace "$out/lib/systemd/user/ucc-desktop-tray.service" \
        --replace-fail "/usr/bin/ucc-desktop-tray" "$out/bin/ucc-desktop-tray"
    fi
    if [ -f "$out/lib/systemd/user/ucc-session-agent.service" ]; then
      substituteInPlace "$out/lib/systemd/user/ucc-session-agent.service" \
        --replace-fail "/usr/bin/ucc-session-agent" "$out/bin/ucc-session-agent"
    fi
    if [ -f "$out/share/applications/ucc-ui.desktop" ]; then
      substituteInPlace "$out/share/applications/ucc-ui.desktop" \
        --replace-fail "/usr/bin/ucc-ui" "$out/bin/ucc-ui"
    fi
  '';

  meta = with lib; {
    description = "ucc-rusted - Rust system control suite and Slint GUI for Uniwill/Clevo/TUXEDO laptops";
    homepage = "https://github.com/Frixlt/UCC";
    license = licenses.gpl3Plus;
    platforms = platforms.linux;
    maintainers = [ ];
  };
}
