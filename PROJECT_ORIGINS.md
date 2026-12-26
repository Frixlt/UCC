# ucc-rusted (formerly Frixit Control Center): project origins

This project combines two historical codebases and their behavior before migrating both the background runtime and the desktop UI to pure Rust:

1. **Frixit's original ControlCenter** — the personal power/device policy model,
   AC / Type-C / Battery behavior, calibrated physical keyboard, front lightbar,
   notification animations, desktop tray, battery/GPU process tools and KDE
   refresh suggestions. Personal settings and LED calibration take priority.
2. **UCC Revorked by noteMASTER11** — the historical Qt/C++ interface, system daemon and
   D-Bus architecture, profile editor, monitoring, fan and water-cooler controls,
   Mechrevo hardware integration and Fluent-style presentation.

The original Python behavior has been ported into the native Rust suite, and in
`v1.3` (`1.3.0-rc.1`) the desktop configuration window was cut over from legacy
C++20/Qt6 (`ucc-gui`) to pure Rust/Slint (`ucc-ui`, powered by Slint `1.19.1`,
`i-slint-backend-winit`, vendored `softbuffer`, and `ucc-i18n` with ICU4X).
The combined project uses `uccd`, `ucc-ui`, `ucc-desktop-tray`, `ucc-session-agent`
and `ucc-cli`. D-Bus identifiers and preference paths remain compatible with UCC
so existing settings and integrations keep working.

## Source snapshots

| Source | Baseline commit | Role |
| --- | --- | --- |
| Original ControlCenter root | `55a1d5c` | Source/configuration snapshot and `SOURCE_SNAPSHOT.json` |
| Original Python daemon | `4cedca2` | Power policies, devices, lightbar and desktop behavior |
| Original Python GUI | `53a493b` | Personal interface behavior and physical LED calibration |
| UCC Revorked | `eb98bfa` | Native application/backend foundation before the Rust port |

The original Python sources are published at
[Frixlt/ControlCenter-Python](https://github.com/Frixlt/ControlCenter-Python),
with immutable snapshot tag `python-archive-2026-10-22` and a file-hash manifest.
That archive joins the original daemon/GUI source snapshots without publishing
private Data files or their Git history. It carries Apache-2.0 and a Frixit NOTICE.
The integrated native suite remains GPL-3.0-or-later with existing upstream notices.

The maintained integrated project is published on `main`; development commits also
remain on `codex/frixit-control-center`. Imported personal data and machine-specific
deployment bundles are local ignored artifacts.

## Upstream projects and attribution

- [UCC Revorked](https://github.com/noteMASTER11/UCC-Revorked), by noteMASTER11.
- [Uniwill Control Center](https://github.com/nanomatters/ucc), by nanomatters,
  is the earlier UCC foundation.
- [TUXEDO Control Center](https://github.com/tuxedocomputers/tuxedo-control-center)
  supplies the original TUXEDO IO layer; the separate kernel drivers retain their
  own licensing and notices.
- [LACT](https://github.com/ilya-zlobintsev/LACT), by Ilya Zlobintsev (**MIT**),
  provides the Linux NVIDIA NvAPI reference for V/F curve tuning, core voltage,
  and Blackwell/GDDR7 temperature sensors.

Existing upstream history, copyright headers and license notices are preserved.
The combined native suite remains GPL-3.0-or-later. See
[open-source notices](THIRD_PARTY.md).

## Scope and publication

The original CPU temperature-limit implementation and `gpu-run` are excluded at
the owner's request. Imported profiles and settings override conflicting upstream
defaults; Enter uses physical LED 56, left Shift 21 and left Ctrl 0.

The combined fork is hosted at [Frixlt/UCC](https://github.com/Frixlt/UCC),
configured as `origin`. [UCC Revorked](https://github.com/noteMASTER11/UCC-Revorked)
is retained as `upstream`. Integration build links point to Frixlt/UCC.
The original local repositories remain intact; the public Python archive is a
separate source export. Their Git histories have not been merged into UCC history.
