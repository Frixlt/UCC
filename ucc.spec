%global _hardened_build 1
%global dist_version 1.3.0-rc.1

Name:           ucc
Epoch:          1
Version:        1.3.0~rc.1
Release:        1%{?dist}
Summary:        ucc-rusted - System control application suite for Uniwill/Clevo/TUXEDO laptops
License:        GPL-3.0-or-later

URL:            https://github.com/Frixlt/UCC
Source0:        https://github.com/Frixlt/UCC/releases/download/v%{dist_version}/ucc-%{dist_version}.tar.gz
Provides:       ucc-rusted = %{epoch}:%{version}-%{release}

BuildRequires:  cargo >= 1.95
BuildRequires:  rust >= 1.95
BuildRequires:  pkgconf-pkg-config
BuildRequires:  pkgconfig(xcb)
BuildRequires:  pkgconfig(xkbcommon)
BuildRequires:  pkgconfig(wayland-client)
BuildRequires:  pkgconfig(fontconfig)
BuildRequires:  pkgconfig(gl)
BuildRequires:  systemd-rpm-macros

Requires:       systemd
Requires:       dbus
Requires:       polkit
Requires:       hicolor-icon-theme
Requires:       libxcb
Requires:       libxkbcommon
Requires:       wayland
Requires:       fontconfig
Requires:       libglvnd-egl
Requires:       libglvnd-glx
Recommends:     (uwcc-dkms >= 1.1.3 or tuxedo-drivers)
Requires(post): systemd
Requires(preun): systemd
Requires(postun): systemd

%description
ucc-rusted (Uniwill Control Center) is a Rust-backed system control application
suite for Uniwill/Clevo/TUXEDO laptops. It provides:

- Daemon (uccd): Background service for system control and monitoring
- GUI (ucc-ui): Slint graphical user interface
- CLI (ucc-cli): Command-line interface for scripting and headless use
- System tray client for quick access

Features include fan control, keyboard backlight management, display settings,
CPU power management, and water cooler control for supported systems.

%prep
%autosetup -n ucc-%{dist_version}

%build
OFFLINE_FLAG=""
if [ -d vendor ]; then
  OFFLINE_FLAG="--offline"
fi
SEP="$(printf '\037')"
ENCODED_RUSTFLAGS=""
if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  ENCODED_RUSTFLAGS="${CARGO_ENCODED_RUSTFLAGS}"
elif [ -n "${RUSTFLAGS:-}" ]; then
  set -f
  for flag in ${RUSTFLAGS}; do
    ENCODED_RUSTFLAGS="${ENCODED_RUSTFLAGS:+${ENCODED_RUSTFLAGS}${SEP}}${flag}"
  done
  set +f
fi
BUILD_ROOT="$(cd .. && pwd)"
ENCODED_RUSTFLAGS="${ENCODED_RUSTFLAGS:+${ENCODED_RUSTFLAGS}${SEP}}--remap-path-prefix=${BUILD_ROOT}=.${SEP}--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
unset RUSTFLAGS
CARGO_ENCODED_RUSTFLAGS="${ENCODED_RUSTFLAGS}" \
  cargo build --workspace --release --locked ${OFFLINE_FLAG} %{?_smp_build_ncpus:-j%{_smp_build_ncpus}} --bins --target-dir target/rpm
CARGO_ENCODED_RUSTFLAGS="${ENCODED_RUSTFLAGS}" \
  cargo build --manifest-path crates/ucc-ui/Cargo.toml --release --locked ${OFFLINE_FLAG} %{?_smp_build_ncpus:-j%{_smp_build_ncpus}} --target-dir target/rpm-ui

%install
target/rpm/release/xtask install-runtime "%{buildroot}%{_prefix}" target/rpm/release
install -Dm755 target/rpm-ui/release/ucc-ui "%{buildroot}%{_bindir}/ucc-ui"

# Systemd units
install -Dm644 uccd/uccd.service "%{buildroot}%{_unitdir}/uccd.service"
install -Dm644 uccd/uccd-sleep.service "%{buildroot}%{_unitdir}/uccd-sleep.service"
ln -sfn uccd-sleep.service "%{buildroot}%{_unitdir}/uccd-pre-sleep.service"
install -Dm644 packaging/systemd/ucc-desktop-tray.service "%{buildroot}%{_userunitdir}/ucc-desktop-tray.service"
install -Dm644 packaging/systemd/ucc-session-agent.service "%{buildroot}%{_userunitdir}/ucc-session-agent.service"

# D-Bus and Polkit
install -Dm644 uccd/com.uniwill.uccd.service "%{buildroot}%{_datadir}/dbus-1/system-services/com.uniwill.uccd.service"
install -Dm644 uccd/com.uniwill.uccd.conf "%{buildroot}%{_datadir}/dbus-1/system.d/com.uniwill.uccd.conf"
install -Dm644 uccd/com.uniwill.uccd.policy "%{buildroot}%{_datadir}/polkit-1/actions/com.uniwill.uccd.policy"

# Desktop entry & XDG autostart
install -Dm644 packaging/desktop/ucc-ui.desktop "%{buildroot}%{_datadir}/applications/ucc-ui.desktop"
install -Dm644 packaging/xdg/autostart/ucc-desktop-tray.desktop "%{buildroot}%{_sysconfdir}/xdg/autostart/ucc-desktop-tray.desktop"
install -Dm644 ucc-session/ucc-session-agent.desktop "%{buildroot}%{_sysconfdir}/xdg/autostart/ucc-session-agent.desktop"

# Manpage
install -Dm644 uccd/uccd.8 "%{buildroot}%{_mandir}/man8/uccd.8"

# GNOME Shell extension
install -Dm644 ucc-gnome/metadata.json "%{buildroot}%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/metadata.json"
install -Dm644 ucc-gnome/extension.js "%{buildroot}%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/extension.js"
install -Dm644 ucc-gnome/uccdClient.js "%{buildroot}%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/uccdClient.js"
install -Dm644 ucc-gnome/stylesheet.css "%{buildroot}%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/stylesheet.css"

# Icons
install -Dm644 icons/ucc-gui.svg "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/ucc-gui.svg"
install -Dm644 icons/ucc-tray.svg "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/ucc-tray.svg"
for sz in 16 24 32 48 64 128; do
  install -Dm644 "icons/ucc-gui_${sz}.png" "%{buildroot}%{_datadir}/icons/hicolor/${sz}x${sz}/apps/ucc-gui.png"
  install -Dm644 "icons/ucc-tray_${sz}.png" "%{buildroot}%{_datadir}/icons/hicolor/${sz}x${sz}/apps/ucc-tray.png"
done

# Docs
for doc in THIRD_PARTY.md PROJECT_ORIGINS.md README.md README.ru.md CHANGELOG.md; do
  install -Dm644 "$doc" "%{buildroot}%{_datadir}/doc/ucc/$doc"
done

# Create configuration directory
mkdir -p -- "%{buildroot}%{_sysconfdir}/ucc"

# Set permissions
chmod 755 -- "%{buildroot}%{_sysconfdir}/ucc"

%check
bash scripts/check_gui_ldd.sh "%{buildroot}%{_bindir}/ucc-ui"

%post
if [ "$1" -ge 2 ] && [ -d /run/systemd/system ]; then
  _ucc_sleep_state="$(systemctl is-enabled uccd-sleep.service 2>/dev/null || true)"
  case "${_ucc_sleep_state}" in
    masked|masked-runtime)
      ;;
    enabled)
      systemctl disable --no-reload uccd-pre-sleep.service uccd-sleep.service >/dev/null 2>&1 || true
      systemctl enable --no-reload uccd-sleep.service >/dev/null 2>&1 || true
      ;;
    enabled-runtime)
      systemctl disable --runtime --no-reload uccd-pre-sleep.service uccd-sleep.service >/dev/null 2>&1 || true
      systemctl enable --runtime --no-reload uccd-sleep.service >/dev/null 2>&1 || true
      ;;
    *)
      _ucc_sleep_mig=""
      for _ucc_t in suspend hibernate hybrid-sleep suspend-then-hibernate; do
        if [ -L "/etc/systemd/system/${_ucc_t}.target.wants/uccd-pre-sleep.service" ]; then
          _ucc_sleep_mig="enabled"
          break
        fi
      done
      if [ -z "${_ucc_sleep_mig}" ]; then
        for _ucc_t in suspend hibernate hybrid-sleep suspend-then-hibernate; do
          if [ -L "/run/systemd/system/${_ucc_t}.target.wants/uccd-pre-sleep.service" ]; then
            _ucc_sleep_mig="enabled-runtime"
            break
          fi
        done
      fi
      case "${_ucc_sleep_mig}" in
        enabled)
          systemctl disable --no-reload uccd-pre-sleep.service uccd-sleep.service >/dev/null 2>&1 || true
          systemctl enable --no-reload uccd-sleep.service >/dev/null 2>&1 || true
          ;;
        enabled-runtime)
          systemctl disable --runtime --no-reload uccd-pre-sleep.service uccd-sleep.service >/dev/null 2>&1 || true
          systemctl enable --runtime --no-reload uccd-sleep.service >/dev/null 2>&1 || true
          ;;
      esac
      ;;
  esac
fi
if [ -d /run/systemd/system ]; then
  systemctl reload dbus.service > /dev/null 2>&1 || true
fi
%systemd_post uccd.service uccd-sleep.service
%systemd_user_post ucc-desktop-tray.service ucc-session-agent.service

%preun
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
  systemctl disable --runtime --no-reload uccd-pre-sleep.service uccd-sleep.service >/dev/null 2>&1 || true
fi
%systemd_preun uccd.service uccd-pre-sleep.service uccd-sleep.service
%systemd_user_preun ucc-desktop-tray.service ucc-session-agent.service

%postun
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ]; then
  systemctl reload dbus.service 2>/dev/null || true
fi
%systemd_postun_with_restart uccd.service
%systemd_postun uccd-sleep.service
%systemd_user_postun ucc-desktop-tray.service ucc-session-agent.service

%files
%license LICENSE COPYING
%{_datadir}/doc/ucc/
%{_bindir}/uccd
%{_bindir}/ucc-ui
%{_bindir}/ucc-cli
%{_bindir}/ucc-desktop-tray
%{_bindir}/ucc-session-agent
%dir %{_prefix}/lib/ucc
%{_prefix}/lib/ucc/ucc-hardware
%{_prefix}/lib/ucc/ucc-sleep
%{_prefix}/lib/ucc/ucc-import-check
%config(noreplace) %{_sysconfdir}/xdg/autostart/ucc-desktop-tray.desktop
%config(noreplace) %{_sysconfdir}/xdg/autostart/ucc-session-agent.desktop
%{_unitdir}/uccd.service
%{_unitdir}/uccd-pre-sleep.service
%{_unitdir}/uccd-sleep.service
%{_userunitdir}/ucc-desktop-tray.service
%{_userunitdir}/ucc-session-agent.service
%{_datadir}/dbus-1/system-services/com.uniwill.uccd.service
%{_datadir}/dbus-1/system.d/com.uniwill.uccd.conf
%{_datadir}/polkit-1/actions/com.uniwill.uccd.policy
%dir %{_sysconfdir}/ucc
%dir %{_datadir}/ucc
%{_datadir}/ucc/installed_version
%{_datadir}/applications/ucc-ui.desktop
# Icons (scalable SVG and sized PNGs)
%{_datadir}/icons/hicolor/scalable/apps/ucc-gui.svg
%{_datadir}/icons/hicolor/scalable/apps/ucc-tray.svg
%{_datadir}/icons/hicolor/16x16/apps/ucc-gui.png
%{_datadir}/icons/hicolor/24x24/apps/ucc-gui.png
%{_datadir}/icons/hicolor/32x32/apps/ucc-gui.png
%{_datadir}/icons/hicolor/48x48/apps/ucc-gui.png
%{_datadir}/icons/hicolor/64x64/apps/ucc-gui.png
%{_datadir}/icons/hicolor/128x128/apps/ucc-gui.png
%{_datadir}/icons/hicolor/16x16/apps/ucc-tray.png
%{_datadir}/icons/hicolor/24x24/apps/ucc-tray.png
%{_datadir}/icons/hicolor/32x32/apps/ucc-tray.png
%{_datadir}/icons/hicolor/48x48/apps/ucc-tray.png
%{_datadir}/icons/hicolor/64x64/apps/ucc-tray.png
%{_datadir}/icons/hicolor/128x128/apps/ucc-tray.png
%{_mandir}/man1/ucc-cli.1*
%{_mandir}/man8/uccd.8*
%{_datadir}/bash-completion/completions/ucc-cli
%{_datadir}/zsh/site-functions/_ucc-cli
%{_datadir}/fish/vendor_completions.d/ucc-cli.fish
# GNOME Shell extension
%dir %{_datadir}/gnome-shell/extensions/ucc@uniwill.com
%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/metadata.json
%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/extension.js
%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/uccdClient.js
%{_datadir}/gnome-shell/extensions/ucc@uniwill.com/stylesheet.css

%changelog
* Mon Dec 21 2026 frixit <05mba0622@gmail.com> - 1:1.3.0~rc.1-1
- Release 1.3.0-rc.1: Pure Rust/Slint UI (ucc-ui), Schema v2 config migration, and updated packaging and daemon hardening.

* Mon Dec 07 2026 frixit <05mba0622@gmail.com> - 1:1.2.0-1
- Release 1.2.0-1: Phase 3 M16 core & arbiter, M15.9 event-driven runtime & UccdFacade, Windows GNU/MSVC CI port, full simulation stand & interactive UI, and hybrid post-quantum E6 verification.

* Thu Dec 03 2026 frixit <05mba0622@gmail.com> - 1:1.1.3-1
- Release 1.1.3-1: kernel dead-man switch, Clock Tier-1 & ExecutionPorts, simulation stand, HardwareSpec SSOT, and Hyprland refresh-rate switching.
