# Security Policy

## Supported Versions

Security fixes are provided for the latest stable release series on `main`:

| Version | Supported |
| :--- | :--- |
| `1.2.x` (`v1.2.0-rc.2` canary) | Yes |
| `1.1.x` | Upgrade to `1.2.x` |
| `1.0.x` | Upgrade to `1.2.x` |
| `< 1.0.0` (`0.3.0` legacy C++) | No |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for unpatched security vulnerabilities (especially privilege-escalation, Polkit/D-Bus authorization, `/dev/uwcc` kernel UAPI, or EC register safety bugs).

Instead, report vulnerabilities privately through **GitHub Security Advisories**:

- Navigate to the **Security** tab of `Frixlt/UCC` and select **Report a vulnerability** (`https://github.com/Frixlt/UCC/security/advisories/new`).

Please include:
1. Affected component (`uccd`, `kernel/uwcc-rs`, `ucc-dbus`, `ucc-config`, `ucc-gui`, packaging, or CI).
2. Exact version or commit SHA and kernel/OS version.
3. Minimal reproduction steps or proof-of-concept and observed impact.

## Response & Disclosure Process

- **Initial acknowledgment:** within 5 business days.
- **Triage & fix plan:** confirmed `P0`/`P1` security issues (privilege boundary, unsafe EC/fan writes, symlink/TOCTOU, UAPI bounds) are prioritized for an out-of-band patch release.
- **Coordinated disclosure:** once a fix is published, credit is included in the release notes unless you prefer to remain anonymous.

## Security Architecture & Boundaries (`v1.2.0-rc.2`)

- **E6 Hybrid PQC Verification (`ucc-e6-registry` v3):** Evidence and release verification use hybrid `ML-DSA-87 + Ed25519` logical `AND` signatures validated by `ucc-e6-verify`. Status on `v1.2.0-rc.2`: `40/47` requirements verified, `7/47` open. Final GA tags (`>= 1.2.0` without prerelease suffix) enforce `--require-external-trust-floor` in `.github/workflows/release.yml`.
- **Polkit & Named Pipe Authorization:** Privileged Linux D-Bus actions on `com.uniwill.uccd` are gated by `uccd/com.uniwill.uccd.policy`. On Windows, `\\.\pipe\ucc-rusted` enforces a protected SDDL DACL (`D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)`), `PIPE_REJECT_REMOTE_CLIENTS`, and restricts `Interactive Users` to read/write without `FILE_CREATE_PIPE_INSTANCE`.
- **IPC Payload Cap:** Both Linux D-Bus JSON payloads and Windows Named Pipe IPC frames enforce a `256 KiB` (`262_144` bytes) ceiling prior to JSON parsing.
- **Hardware Safety Guards:** Water cooler pump voltage code `1` (`PumpVoltage::V12`) is rejected across API, protocol encoder, and transport layers (valid manual codes: `0` / `11V`, `2` / `7V`, `3` / `8V`, `4` / `Off`). `/dev/uwcc` (`uwcc-rs`) validates UAPI struct layouts and ioctl bounds and restores automatic fan control on daemon stop (`ucc-hardware --fan-auto`).
- **Dependency Auditing:** `cargo-audit` and `cargo-deny` run in CI against both root (`Cargo.toml` / `Cargo.lock`) and `tools/` (`tools/Cargo.toml` / `tools/Cargo.lock`).
