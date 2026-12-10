# Security Policy

## Supported Versions

Security fixes are provided for the latest stable release series on `main`:

| Version | Supported |
| :--- | :--- |
| `1.2.x` | Yes |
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
