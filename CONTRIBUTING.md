# Contributing to `ucc-rusted`

Technical workflow, coding standards, verification gates, and release procedures for `ucc-rusted`.

## Branching & Commit Model

- **Trunk-based development**: `main` is the integration branch; short-lived topic branches (`feat/...`, `fix/...`, `docs/...`, `hardening/...`) merge into `main` via fast-forward or clean rebase.
- **Atomic commits**: each completed logical change (feature, bugfix, refactoring step, test suite, or documentation update) is committed immediately after passing checks. Do not commit build artifacts, ELF/shared libraries, or temporary fixture files.
- **Conventional Commits**: all commit headers MUST follow `<type>(<scope>): <imperative summary>` (or `<type>!: <summary>` for breaking changes).
  - Allowed types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`.
  - Standard scopes: `uccd`, `hardware`, `lighting`, `dbus`, `cli`, `desktop`, `session`, `gui`, `xtask`, `pkg`, `docs`, `ci`, `plan`.
  - Example: `fix(uccd): restore aquaris.json RGB target on resume reconnect`

## Code Style & Static Analysis

- **Editor defaults**: `.editorconfig` enforces UTF-8, LF line endings, and language-specific indentation.
- **SPDX headers**: every tracked source file (`.rs`, `.c`, `.h`, `.cpp`, `.hpp`, `.sh`, `.py`, `.js`, `.cjs`, `.nix`, `.cmake`, and `CMakeLists.txt`, excluding `uccd/3rdparty/`, `target/`, and `docs/`) MUST contain an `SPDX-License-Identifier:` header (typically `GPL-3.0-or-later`) within the first 10 lines.
- **Rust** (`crates/*`, MSRV `1.89` in `Cargo.toml`, pinned CI/dev toolchain `1.99.1` in `rust-toolchain.toml`, edition `2021`):
  - Formatting rules in `rustfmt.toml` (`edition = "2021"`, `max_width = 100`, Unix LF). Run `cargo fmt --all -- --check` before committing.
  - Zero warnings allowed under `cargo clippy --workspace --all-targets --locked -- -D warnings`.
  - Dependency and license policy in `deny.toml` (`GPL-3.0-or-later`-compatible SPDX allowlist, `yanked = "deny"`, `wildcards = "deny"`, `crates.io` only).
- **C++20 / Qt 6** (`libucc-dbus/`, `ucc-desktop/`, `ucc-gui/`, `tests/`):
  - Formatting rules in `.clang-format` (`BasedOnStyle: LLVM`, 2-space indent, 120-column limit, Allman braces).
  - Compiler flags `-Wall -Wextra -Wpedantic` (and `-DUCC_WERROR=ON` in CI).
  - Standalone GUI builds (`ucc-gui`) MUST pass `bash scripts/check_gui_ldd.sh <build-dir>/bin/ucc-gui` (no unresolved libraries, no `KF6`, `Qt6Qml`, `Qt6Quick`, `Qt6Bluetooth`, or shared `libucc-dbus.so`).
- **Shell scripts & packaging**: scripts (`scripts/*.sh`, `tests/*.sh`, `contrib/package-rust-vendor.sh`, `run-preview.sh`, `ucc.install`, `PKGBUILD`, and `kernel/uwcc-rs` packaging files) must pass `bash -n` and `shellcheck -S warning`.
- **Nix** (`flake.nix`, `package.nix`, `nix/*.nix`, `treefmt.nix`): format with `nix fmt` and validate with `nix flake check` (`treefmt`, `nixfmt`, `deadnix`, `statix`).

## Verification Gates

Run before committing or opening a pull request:

```bash
# Rust formatting, lint, tests, and manifest/metadata checks (pinned 1.99.1 toolchain)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
dbus-run-session -- cargo test --workspace --locked --offline --no-fail-fast
cargo run -p xtask --locked --offline -- check-versions
cargo run -p xtask --locked --offline -- parser-check
cargo run -p xtask --locked --offline -- arch-check
cargo run -p xtask --locked --offline -- baseline-check
cargo run -p xtask --locked --offline -- phase2-check
cargo run -p xtask --locked --offline -- phase3-check
cargo clippy --manifest-path tools/Cargo.toml --workspace --all-targets --profile sim-mode-a --locked --offline -- -D warnings
cargo test --manifest-path tools/Cargo.toml --workspace --profile sim-mode-a --locked --offline

# Security and license auditing (requires cargo-audit and cargo-deny)
cargo audit
cargo deny --locked check
```

Verify MSRV (`1.89.0`) compatibility when changing Rust dependencies or language features (overrides `rust-toolchain.toml` just like the `rust-msrv` CI job):

```bash
RUSTUP_TOOLCHAIN=1.89.0 dbus-run-session -- cargo test --workspace --locked --no-fail-fast
```

For C++ GUI/integration builds:

```bash
cmake -S . -B /tmp/ucc-build -G Ninja \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo \
  -DUCC_WERROR=ON \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DBUILD_TRAY=OFF \
  -DBUILD_TESTS=ON
cmake --build /tmp/ucc-build
bash scripts/check_gui_ldd.sh /tmp/ucc-build/bin/ucc-gui
ctest --test-dir /tmp/ucc-build --output-on-failure
```

When modifying `kernel/uwcc-rs/`, also run the `uwcc-rs` formatting check and `no_std` unit tests (`rustfmt --edition 2021 --check kernel/uwcc-rs/src/{uwcc_rs,ring_buffer,validation}.rs` and `rustc --edition 2021 --test` on `ring_buffer.rs` and `validation.rs`). When touching portable crates (9 root: `ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`; 2 tools: `ucc-e6-registry`, `ucc-stand-ui`), CI also cross-checks `x86_64-pc-windows-gnu` and runs native `x86_64-pc-windows-msvc` clippy and tests.

## Versioning & Release Procedure (SemVer + `xtask`)

Versioning follows **Semantic Versioning 2.0.0**:

- **`1.2.0-rc.2` -> `1.2.0+`**: release candidates use `-rc.N` in SemVer manifests (`Cargo.toml`, `tools/Cargo.toml`, `CMakeLists.txt`, `libucc-dbus/CMakeLists.txt`, `package.nix`, `kernel/uwcc-rs/dkms.conf`), `1.2.0rcN` in Arch `PKGBUILD` `pkgver`, and `~rcN` / `~rc.N` in RPM `ucc.spec` and `debian/changelog` so prereleases sort before the GA release.
- Ten repository manifests share the authoritative version string (verified by `cargo xtask check-versions`):
  `Cargo.toml`, `tools/Cargo.toml`, `CMakeLists.txt`, `libucc-dbus/CMakeLists.txt`, `PKGBUILD`, `ucc.spec`, `package.nix`, `debian/changelog`, `kernel/uwcc-rs/dkms.conf`, and `kernel/uwcc-rs/packaging/arch/PKGBUILD`.

### Preparing a Release

1. Verify current manifest parity and metadata integrity:
   ```bash
   cargo run -p xtask --locked --offline -- check-versions
   cargo run -p xtask --locked --offline -- parser-check
   ```
2. Preview version updates without writing files:
   ```bash
   cargo run -p xtask --locked --offline -- release <X.Y.Z> --dry-run
   ```
3. Apply version bump across all 10 manifests (and update `CHANGELOG.md` automatically if `git-cliff` is available on `PATH`). If the release tarball or its SHA-256 digest is already available, pass `--tarball <path>` or `--sha256 <hex>` to populate `_release_sha256` in both `PKGBUILD` and `kernel/uwcc-rs/packaging/arch/PKGBUILD` in the same step:
   ```bash
   cargo run -p xtask --locked --offline -- release <X.Y.Z>
   # or, once dist/ucc-<X.Y.Z>.tar.gz has been built:
   cargo run -p xtask --locked --offline -- release <X.Y.Z> --tarball dist/ucc-<X.Y.Z>.tar.gz
   ```
4. Refresh `Cargo.lock` workspace version entries if needed, run the full Rust + security audit (`cargo audit`, `cargo deny --locked check`) + CMake/CTest verification gates, commit, and tag:
   ```bash
   cargo update --workspace --offline && cargo update --manifest-path tools/Cargo.toml --workspace --offline
   git add Cargo.toml Cargo.lock tools/Cargo.toml tools/Cargo.lock CMakeLists.txt libucc-dbus/CMakeLists.txt PKGBUILD ucc.spec package.nix \
     debian/changelog kernel/uwcc-rs/dkms.conf kernel/uwcc-rs/packaging/arch/PKGBUILD CHANGELOG.md
   git commit -m "chore(release): v<X.Y.Z>"
   git tag -a v<X.Y.Z> -m "v<X.Y.Z>"
   ```

Pushing a `v*.*.*` or `v*.*.*-*` tag triggers `.github/workflows/release.yml`, which checks tag-to-manifest version parity, runs formatting, `xtask check-versions`, `cargo audit`, `cargo deny --locked check`, `clippy`, `sim-mode-a` tests, `--release` workspace tests (`CARGO_PROFILE_RELEASE_LTO=off`, while release binaries keep `lto = "thin"`), `uwcc-rs` `no_std` and ABI checks, Qt6 `ucc-gui` RelWithDebInfo + Preview `ldd`/CTest, `rust-msrv`, and `windows-msvc-check` across 11 crates. It then builds the vendored offline archive (`make dist`), smoke-tests an offline build from the unpacked tarball, builds unsigned Arch packages, signs them, and verifies the hybrid `ML-DSA-87 + Ed25519` gate via `ucc-e6-verify` (`40/47` verified, `7/47` open on `v1.2.0-rc.2`). Prerelease/canary tags (`v*-rc.*`) publish `--prerelease` GitHub Release assets and skip GitHub Pages deployment and `main` `PKGBUILD` `_release_sha256` sync; stable tags enforce `--require-external-trust-floor`, sync `_release_sha256` on `main` via PR, and deploy the Arch pacman repository to GitHub Pages.
