# SPDX-License-Identifier: GPL-3.0-or-later
{
  lib,
  cmake,
  ninja,
  dbus,
  iw,
  kdePackages,
  stdenv,
  cargo,
  rustc,
  rustPlatform,
  pkg-config,
  libxcb-cursor,
  systemdMinimal,
  makeBinaryWrapper,
  tuxedo-drivers ? null,
  src ? ./., # default to the source tree containing this file
  version ? "1.2.0",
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
in
stdenv.mkDerivation {
  pname = "ucc";
  inherit version;

  src = filteredSrc;

  cargoDeps = rustPlatform.importCargoLock {
    lockFile = if lib.isPath src then src + "/Cargo.lock" else "${src}/Cargo.lock";
  };

  nativeBuildInputs = [
    cmake
    ninja
    cargo
    rustc
    rustPlatform.cargoSetupHook
    pkg-config
    makeBinaryWrapper
    kdePackages.wrapQtAppsHook
  ];

  buildInputs = [
    kdePackages.qtbase
    kdePackages.qtcharts
    kdePackages.qtsvg
    kdePackages.qtwayland
    libxcb-cursor
  ]
  ++ lib.optionals (tuxedo-drivers != null) [
    tuxedo-drivers
  ];

  cmakeFlags = [
    "-DCMAKE_BUILD_TYPE=Release"
    "-DBUILD_GUI=ON"
    "-DBUILD_TRAY=OFF"
    "-DBUILD_GNOME=ON"
    "-DBUILD_CLI=OFF"
    "-DUCC_PACKAGE_RUST_RUNTIME=ON"
    "-DUCC_AUTOSTART_DIR=etc/xdg/autostart"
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
      --replace-fail 'const MODINFO_BINS: [&str; 3] = ["/usr/sbin/modinfo", "/sbin/modinfo", "/usr/bin/modinfo"];' 'const MODINFO_BINS: [&str; 4] = ["/run/current-system/sw/bin/modinfo", "/usr/sbin/modinfo", "/sbin/modinfo", "/usr/bin/modinfo"];' \
      --replace-fail 'self.sys_root.join("usr/share/ucc/installed_version")' 'self.sys_root.join("run/current-system/sw/share/ucc/installed_version")'
  '';

  postBuild = ''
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
    )
  '';

  postInstall = ''
    for bin in uccd ucc-cli ucc-desktop-tray ucc-session-agent; do
      install -Dm755 "$NIX_BUILD_TOP/rust-target/release/$bin" "$out/bin/$bin"
    done
    for helper in ucc-hardware ucc-sleep ucc-import-check; do
      install -Dm755 "$NIX_BUILD_TOP/rust-target/release/$helper" "$out/lib/ucc/$helper"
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
  '';

  dontWrapQtApps = true;
  postFixup = ''
    wrapQtApp "$out/bin/ucc-gui"
    # Keep $out/bin/uccd unwrapped so /proc/<pid>/comm remains "uccd" for `uccd --stop`.
    wrapProgram "$out/bin/ucc-session-agent" \
      --prefix PATH : "${lib.makeBinPath [ dbus ]}"

    # The upstream unit/DBus activation files use /usr/bin paths which do not
    # exist on NixOS. Keep the files installed by CMake, but patch paths to the
    # store so they are usable via `systemd.packages` / `services.dbus.packages`.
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
  '';

  meta = with lib; {
    description = "ucc-rusted - Rust system control suite and Qt6 GUI for Uniwill/Clevo/TUXEDO laptops";
    homepage = "https://github.com/Frixlt/UCC";
    license = licenses.gpl3Plus;
    platforms = platforms.linux;
    maintainers = [ ];
  };
}
