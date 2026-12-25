#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build binary Arch Linux packages (ucc-rusted, uwcc-dkms), sign artifacts,
# and assemble a static pacman repository layout for GitHub Pages.

set -euo pipefail

MODE="all"
ALLOW_UNSIGNED=0
SKIP_MAKEPKG_CHECK=0
VERSION=""
TARBALL=""
PKGBUILD_PATH=""
INSTALL_PATH=""
OUT_DIR=""
REPO_URL="https://github.com/Frixlt/UCC"
PAGES_URL="https://frixlt.github.io/UCC"
KEY_BASE_URL=""

usage() {
  cat <<'EOF'
Usage:
  build_arch_repo.sh [--mode all|build-only|sign-packages|index-db|finalize-signed]
                     [--allow-unsigned] [--skip-makepkg-check]
                     [--version <ver>] [--tarball <tar.gz>]
                     [--pkgbuild <PKGBUILD>] [--install <ucc.install>]
                     --out-dir <dir> [--repo-url <url>] [--pages-url <url>]
                     [--key-base-url <url>]
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)
      MODE="${2:?missing value for --mode}"
      shift 2
      ;;
    --allow-unsigned)
      ALLOW_UNSIGNED=1
      shift
      ;;
    --skip-makepkg-check)
      SKIP_MAKEPKG_CHECK=1
      shift
      ;;
    --version)
      VERSION="${2:?missing value for --version}"
      shift 2
      ;;
    --tarball)
      TARBALL="${2:?missing value for --tarball}"
      shift 2
      ;;
    --pkgbuild)
      PKGBUILD_PATH="${2:?missing value for --pkgbuild}"
      shift 2
      ;;
    --install)
      INSTALL_PATH="${2:?missing value for --install}"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="${2:?missing value for --out-dir}"
      shift 2
      ;;
    --repo-url)
      REPO_URL="${2:?missing value for --repo-url}"
      shift 2
      ;;
    --pages-url)
      PAGES_URL="${2:?missing value for --pages-url}"
      shift 2
      ;;
    --key-base-url)
      KEY_BASE_URL="${2:?missing value for --key-base-url}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ -n "$VERSION" ]] && ! [[ "$VERSION" =~ ^[0-9]+(\.[0-9]+)+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "ERROR: invalid --version '$VERSION'" >&2
  usage >&2
  exit 2
fi

REPO_URL="${REPO_URL%/}"
PAGES_URL="${PAGES_URL%/}"
KEY_BASE_URL="${KEY_BASE_URL%/}"
for _url_var in REPO_URL PAGES_URL KEY_BASE_URL; do
  _url_val="${!_url_var}"
  if [[ -n "$_url_val" ]] && ! [[ "$_url_val" =~ ^https?://[^[:space:]]+$ ]]; then
    echo "ERROR: invalid ${_url_var} '${_url_val}' (must start with http:// or https:// and contain no whitespace)" >&2
    usage >&2
    exit 2
  fi
done
unset _url_var _url_val

case "$MODE" in
  all|build-only|sign-packages|index-db|finalize-signed)
    ;;
  *)
    echo "ERROR: unsupported --mode '$MODE'" >&2
    usage >&2
    exit 2
    ;;
esac

if [[ "$ALLOW_UNSIGNED" -eq 1 && "$MODE" != "all" ]]; then
  echo "ERROR: --allow-unsigned is only valid with --mode all" >&2
  exit 2
fi

if [[ -z "$OUT_DIR" ]]; then
  echo "ERROR: missing required argument for --out-dir" >&2
  usage >&2
  exit 2
fi

mkdir -p -- "$OUT_DIR"
OUT_DIR="$(readlink -f -- "$OUT_DIR")"
ARCH_OUT_DIR="${OUT_DIR}/arch/x86_64"

WORK_DIR=""
GPG_TMP=""
PASS_FILE=""
GPG_FPR=""
ACTIVE_TMP_FILE=""
STAGED_TMP_PATHS=()

cleanup() {
  if [[ -n "$ACTIVE_TMP_FILE" && -f "$ACTIVE_TMP_FILE" ]]; then
    rm -f -- "$ACTIVE_TMP_FILE"
  fi
  if [[ "${#STAGED_TMP_PATHS[@]}" -gt 0 ]]; then
    rm -rf -- "${STAGED_TMP_PATHS[@]}"
  fi
  if [[ -n "$PASS_FILE" && -f "$PASS_FILE" ]]; then
    rm -f -- "$PASS_FILE"
  fi
  if [[ -n "$GPG_TMP" && -d "$GPG_TMP" ]]; then
    GNUPGHOME="$GPG_TMP" gpgconf --kill gpg-agent >/dev/null 2>&1 || true
    rm -rf -- "$GPG_TMP"
  fi
  if [[ -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then
    rm -rf -- "$WORK_DIR"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

require_build_inputs() {
  local req_var
  for req_var in VERSION TARBALL PKGBUILD_PATH INSTALL_PATH; do
    if [[ -z "${!req_var}" ]]; then
      echo "ERROR: missing required argument for ${req_var} in mode ${MODE}" >&2
      usage >&2
      exit 2
    fi
  done

  local req_file
  for req_file in "$TARBALL" "$PKGBUILD_PATH" "$INSTALL_PATH"; do
    if [[ ! -f "$req_file" ]]; then
      echo "ERROR: input file not found: $req_file" >&2
      exit 1
    fi
  done

  TARBALL="$(readlink -f -- "$TARBALL")"
  PKGBUILD_PATH="$(readlink -f -- "$PKGBUILD_PATH")"
  INSTALL_PATH="$(readlink -f -- "$INSTALL_PATH")"
}

require_gpg_key() {
  if [[ -z "${ARCH_REPO_GPG_KEY:-}" ]]; then
    echo "ERROR: ARCH_REPO_GPG_KEY secret is required (unsigned fallback is disabled)" >&2
    exit 1
  fi
}

setup_gpg_home() {
  require_gpg_key
  if [[ -n "$GPG_TMP" && -d "$GPG_TMP" ]]; then
    return 0
  fi

  GPG_TMP="$(mktemp -d)"
  chmod 700 -- "$GPG_TMP"
  cat > "${GPG_TMP}/gpg.conf" <<'EOF'
batch
yes
pinentry-mode loopback
EOF
  cat > "${GPG_TMP}/gpg-agent.conf" <<'EOF'
allow-loopback-pinentry
default-cache-ttl 3600
max-cache-ttl 3600
EOF
  export GNUPGHOME="$GPG_TMP"
  gpgconf --launch gpg-agent

  if [[ -n "${ARCH_REPO_GPG_PASSPHRASE:-}" ]]; then
    PASS_FILE="${GPG_TMP}/passphrase"
    (umask 077 && printf '%s' "$ARCH_REPO_GPG_PASSPHRASE" > "$PASS_FILE")
    chmod 600 -- "$PASS_FILE"
  fi

  local import_args=(--batch --pinentry-mode loopback)
  if [[ -n "$PASS_FILE" ]]; then
    import_args+=(--passphrase-file "$PASS_FILE")
  fi
  printf '%s\n' "$ARCH_REPO_GPG_KEY" | gpg "${import_args[@]}" --import
  GPG_FPR="$(gpg --list-secret-keys --with-colons | awk -F: '!found && $1=="fpr"{print $10; found=1}')"
  if [[ -z "$GPG_FPR" ]]; then
    echo "ERROR: ARCH_REPO_GPG_KEY was provided, but no secret key fingerprint could be read" >&2
    exit 1
  fi
}

gpg_detach_sign() {
  local target_file="$1"
  local gpg_args=(
    --batch
    --yes
    --no-armor
    --pinentry-mode loopback
    --detach-sign
    --local-user "$GPG_FPR"
  )
  if [[ -n "$PASS_FILE" ]]; then
    gpg_args+=(--passphrase-file "$PASS_FILE")
  fi
  local dir tmp_file
  dir="$(dirname -- "$target_file")"
  tmp_file="$(mktemp "${dir}/.tmp.XXXXXX")"
  ACTIVE_TMP_FILE="$tmp_file"
  if ! gpg "${gpg_args[@]}" --output "$tmp_file" "$target_file"; then
    rm -f -- "$tmp_file"
    ACTIVE_TMP_FILE=""
    return 1
  fi
  if ! chmod 0644 -- "$tmp_file" || ! mv -f -- "$tmp_file" "${target_file}.sig"; then
    rm -f -- "$tmp_file"
    ACTIVE_TMP_FILE=""
    return 1
  fi
  ACTIVE_TMP_FILE=""
}

atomic_write_cmd() {
  local dest="$1"
  shift
  local dir tmp_file
  dir="$(dirname -- "$dest")"
  mkdir -p -- "$dir"
  tmp_file="$(mktemp "${dir}/.tmp.XXXXXX")"
  ACTIVE_TMP_FILE="$tmp_file"
  if ! "$@" > "$tmp_file"; then
    rm -f -- "$tmp_file"
    ACTIVE_TMP_FILE=""
    return 1
  fi
  if ! chmod 0644 -- "$tmp_file" || ! mv -f -- "$tmp_file" "$dest"; then
    rm -f -- "$tmp_file"
    ACTIVE_TMP_FILE=""
    return 1
  fi
  ACTIVE_TMP_FILE=""
}

export_public_key() {
  mkdir -p -- "$ARCH_OUT_DIR"
  atomic_write_cmd "${OUT_DIR}/ucc-rusted.gpg" gpg --armor --export "$GPG_FPR"
  atomic_write_cmd "${ARCH_OUT_DIR}/ucc-rusted.gpg" cat "${OUT_DIR}/ucc-rusted.gpg"
  atomic_write_cmd "${ARCH_OUT_DIR}/KEY_FINGERPRINT.txt" printf '%s\n' "$GPG_FPR"
}

run_build_only() {
  require_build_inputs

  if ! id -u builder >/dev/null 2>&1; then
    useradd -m -s /bin/bash builder
  fi

  WORK_DIR="$(mktemp -d /tmp/ucc-arch-build.XXXXXX)"
  WORK_DIR="$(readlink -f -- "$WORK_DIR")"
  mkdir -p \
    "${WORK_DIR}/ucc-rusted" \
    "${WORK_DIR}/pkgs/ucc-rusted" \
    "${WORK_DIR}/pkgs/uwcc-dkms"

  cp -- "$PKGBUILD_PATH" "${WORK_DIR}/ucc-rusted/PKGBUILD"
  cp -- "$INSTALL_PATH" "${WORK_DIR}/ucc-rusted/ucc.install"
  cp -- "$TARBALL" "${WORK_DIR}/ucc-rusted/ucc-${VERSION}.tar.gz"

  local pkgbuild_distver
  pkgbuild_distver="$(
    sed -nE "/^[[:space:]]*_distver=['\"]?([^'\"[:space:]#]+)['\"]?[[:space:]]*(#.*)?$/{s//\1/p;q;}" -- "${WORK_DIR}/ucc-rusted/PKGBUILD"
  )"
  if [[ -z "$pkgbuild_distver" || "$pkgbuild_distver" != "$VERSION" ]]; then
    echo "ERROR: PKGBUILD _distver ('${pkgbuild_distver:-<missing>}') does not match expected VERSION ('${VERSION}')" >&2
    exit 1
  fi

  chown root:root "$WORK_DIR" "${WORK_DIR}/pkgs"
  chmod 0755 -- "$WORK_DIR" "${WORK_DIR}/pkgs"
  chown -R builder: \
    "${WORK_DIR}/ucc-rusted" \
    "${WORK_DIR}/pkgs/ucc-rusted" \
    "${WORK_DIR}/pkgs/uwcc-dkms"

  echo "==> Building ucc-rusted ${VERSION} inside clean Arch builder environment"
  local makepkg_flags=(--noconfirm)
  if [[ "$SKIP_MAKEPKG_CHECK" -eq 1 ]]; then
    makepkg_flags+=(--nocheck)
  fi
  local q_ucc_dir q_ucc_pkgdest q_makepkg_flags
  printf -v q_ucc_dir '%q' "${WORK_DIR}/ucc-rusted"
  printf -v q_ucc_pkgdest '%q' "${WORK_DIR}/pkgs/ucc-rusted"
  printf -v q_makepkg_flags '%q ' "${makepkg_flags[@]}"
  env -u ARCH_REPO_GPG_KEY -u ARCH_REPO_GPG_PASSPHRASE -u UCC_LDD_OUTPUT -u UCC_LDD_OUTPUT_FILE -u UCC_LDD_BIN su -s /bin/bash builder -c \
    "cd ${q_ucc_dir} && unset PKGDEST DESTDIR BUILDDIR SRCDEST UCC_SOURCE_DIR && PKGDEST=${q_ucc_pkgdest} BUILDDIR=${q_ucc_dir} SRCDEST=${q_ucc_dir} PKGEXT='.pkg.tar.zst' makepkg ${q_makepkg_flags}"

  if [[ "$SKIP_MAKEPKG_CHECK" -eq 1 ]]; then
    local built_gui="${WORK_DIR}/ucc-rusted/src/rust-ui/release/ucc-ui"
    local ldd_script="${WORK_DIR}/ucc-rusted/src/ucc-${VERSION}/scripts/check_gui_ldd.sh"
    if [[ ! -x "$built_gui" ]]; then
      echo "ERROR: built ucc-ui binary not found at ${built_gui}" >&2
      exit 1
    fi
    local q_ldd_script q_built_gui
    printf -v q_ldd_script '%q' "$ldd_script"
    printf -v q_built_gui '%q' "$built_gui"
    env -u ARCH_REPO_GPG_KEY -u ARCH_REPO_GPG_PASSPHRASE -u UCC_LDD_OUTPUT -u UCC_LDD_OUTPUT_FILE -u UCC_LDD_BIN su -s /bin/bash builder -c "bash ${q_ldd_script} ${q_built_gui}"
  fi

  local dkms_dir="${WORK_DIR}/ucc-rusted/src/ucc-${VERSION}/kernel/uwcc-rs/packaging/arch"
  if [[ ! -f "${dkms_dir}/PKGBUILD" ]]; then
    echo "ERROR: uwcc-dkms PKGBUILD not found in unpacked tarball at ${dkms_dir}" >&2
    exit 1
  fi

  echo "==> Building uwcc-dkms ${VERSION} from unpacked tarball"
  local q_dkms_dir q_dkms_pkgdest
  printf -v q_dkms_dir '%q' "$dkms_dir"
  printf -v q_dkms_pkgdest '%q' "${WORK_DIR}/pkgs/uwcc-dkms"
  env -u ARCH_REPO_GPG_KEY -u ARCH_REPO_GPG_PASSPHRASE -u UCC_LDD_OUTPUT -u UCC_LDD_OUTPUT_FILE -u UCC_LDD_BIN su -s /bin/bash builder -c \
    "cd ${q_dkms_dir} && unset PKGDEST DESTDIR BUILDDIR SRCDEST UCC_SOURCE_DIR && PKGDEST=${q_dkms_pkgdest} BUILDDIR=${q_dkms_dir} PKGEXT='.pkg.tar.zst' makepkg --noconfirm --nodeps"

  mkdir -p -- "$ARCH_OUT_DIR"

  if ! [[ ! -L "${WORK_DIR}/pkgs" && ! -L "${WORK_DIR}/pkgs/ucc-rusted" && ! -L "${WORK_DIR}/pkgs/uwcc-dkms" ]]; then
    echo "ERROR: package output directory is a symlink under ${WORK_DIR}/pkgs" >&2
    exit 1
  fi
  if command -v pkill >/dev/null 2>&1; then
    pkill -KILL -u builder 2>/dev/null || true
  fi
  chown -R --no-dereference root:root "${WORK_DIR}/pkgs/ucc-rusted" "${WORK_DIR}/pkgs/uwcc-dkms"
  chmod 0755 -- "${WORK_DIR}/pkgs/ucc-rusted" "${WORK_DIR}/pkgs/uwcc-dkms"

  local -a staged_tmps=()
  local -a staged_names=()
  shopt -s nullglob
  local copied_main=0
  local pkg base_name safe_name tmp_pkg
  for pkg in "${WORK_DIR}/pkgs/ucc-rusted"/ucc-rusted-*.pkg.tar.zst; do
    if [[ "$pkg" == *-debug-*.pkg.tar.zst ]]; then
      continue
    fi
    if ! [[ ! -L "$pkg" && -f "$pkg" ]] || [[ "$(readlink -f -- "$pkg")" != "${WORK_DIR}/pkgs/"* ]]; then
      rm -f -- "${staged_tmps[@]}"
      echo "ERROR: built package entry is not a regular file inside ${WORK_DIR}/pkgs: ${pkg}" >&2
      exit 1
    fi
    base_name="$(basename -- "$pkg")"
    safe_name="${base_name//:/_}"
    tmp_pkg="$(mktemp "${ARCH_OUT_DIR}/.tmp.pkg.XXXXXX")"
    STAGED_TMP_PATHS+=("$tmp_pkg")
    ACTIVE_TMP_FILE="$tmp_pkg"
    if ! cp --no-dereference -- "$pkg" "$tmp_pkg" || ! chmod 0644 -- "$tmp_pkg"; then
      rm -f -- "$tmp_pkg" "${staged_tmps[@]}"
      ACTIVE_TMP_FILE=""
      exit 1
    fi
    ACTIVE_TMP_FILE=""
    staged_tmps+=("$tmp_pkg")
    staged_names+=("$safe_name")
    copied_main=$((copied_main + 1))
  done

  local copied_dkms=0
  for pkg in "${WORK_DIR}/pkgs/uwcc-dkms"/uwcc-dkms-*.pkg.tar.zst; do
    if [[ "$pkg" == *-debug-*.pkg.tar.zst ]]; then
      continue
    fi
    if ! [[ ! -L "$pkg" && -f "$pkg" ]] || [[ "$(readlink -f -- "$pkg")" != "${WORK_DIR}/pkgs/"* ]]; then
      rm -f -- "${staged_tmps[@]}"
      echo "ERROR: built package entry is not a regular file inside ${WORK_DIR}/pkgs: ${pkg}" >&2
      exit 1
    fi
    base_name="$(basename -- "$pkg")"
    safe_name="${base_name//:/_}"
    tmp_pkg="$(mktemp "${ARCH_OUT_DIR}/.tmp.pkg.XXXXXX")"
    STAGED_TMP_PATHS+=("$tmp_pkg")
    ACTIVE_TMP_FILE="$tmp_pkg"
    if ! cp --no-dereference -- "$pkg" "$tmp_pkg" || ! chmod 0644 -- "$tmp_pkg"; then
      rm -f -- "$tmp_pkg" "${staged_tmps[@]}"
      ACTIVE_TMP_FILE=""
      exit 1
    fi
    ACTIVE_TMP_FILE=""
    staged_tmps+=("$tmp_pkg")
    staged_names+=("$safe_name")
    copied_dkms=$((copied_dkms + 1))
  done
  shopt -u nullglob

  if [[ "$copied_main" -eq 0 || "$copied_dkms" -eq 0 ]]; then
    rm -f -- "${staged_tmps[@]}"
    echo "ERROR: expected both ucc-rusted (${copied_main}) and uwcc-dkms (${copied_dkms}) packages" >&2
    exit 1
  fi

  rm -f -- "${ARCH_OUT_DIR}"/*.pkg.tar.zst "${ARCH_OUT_DIR}"/*.pkg.tar.zst.sig \
    "${ARCH_OUT_DIR}/ucc-rusted.db"* "${ARCH_OUT_DIR}/ucc-rusted.files"* \
    "${ARCH_OUT_DIR}/SHA256SUMS" "${ARCH_OUT_DIR}/arch-packages-manifest.sha256" "${ARCH_OUT_DIR}/VERSION.txt" \
    "${ARCH_OUT_DIR}/KEY_FINGERPRINT.txt" "${ARCH_OUT_DIR}/ucc-rusted.gpg" \
    "${OUT_DIR}/ucc-rusted.gpg" "${OUT_DIR}/index.html" "${OUT_DIR}/.nojekyll"

  local idx
  for idx in "${!staged_tmps[@]}"; do
    mv -f -- "${staged_tmps[$idx]}" "${ARCH_OUT_DIR}/${staged_names[$idx]}"
  done
  STAGED_TMP_PATHS=()

  atomic_write_cmd "${ARCH_OUT_DIR}/VERSION.txt" printf '%s\n' "$VERSION"
  pushd "$ARCH_OUT_DIR" >/dev/null
  atomic_write_cmd "./SHA256SUMS" sha256sum ./*.pkg.tar.zst
  atomic_write_cmd "./arch-packages-manifest.sha256" sha256sum ./*.pkg.tar.zst
  sha256sum -c "./arch-packages-manifest.sha256"
  popd >/dev/null
  verify_expected_packages
  chmod -R a+rX -- "$OUT_DIR"
  ls -la "$ARCH_OUT_DIR"
}

_validate_sha256sums_format() {
  local sums_file="$1"
  local re='^[0-9a-fA-F]{64} [ *](\./)?[^[:space:]\]+$'
  local line
  while IFS= read -r line || [[ -n "$line" ]]; do
    if ! [[ "$line" =~ $re ]]; then
      echo "ERROR: malformed or unsafe entry in ${sums_file}: '${line}'" >&2
      return 1
    fi
  done < "$sums_file"
}

verify_expected_packages() {
  if [[ -z "$VERSION" ]]; then
    echo "ERROR: missing required argument --version for package verification in mode ${MODE}" >&2
    usage >&2
    exit 2
  fi
  if [[ -L "${ARCH_OUT_DIR}/SHA256SUMS" || ! -f "${ARCH_OUT_DIR}/SHA256SUMS" || ! -s "${ARCH_OUT_DIR}/SHA256SUMS" ]]; then
    echo "ERROR: missing SHA256SUMS in ${ARCH_OUT_DIR}" >&2
    exit 1
  fi

  local expected_pkgver="$VERSION"
  if [[ "$VERSION" == *-* ]]; then
    local base_ver="${VERSION%%-*}"
    local pre_ver="${VERSION#*-}"
    pre_ver="${pre_ver//[-.]/}"
    expected_pkgver="${base_ver}${pre_ver}"
  fi
  local ver_regex="${expected_pkgver//./\\.}"
  local pkgver_regex="^([0-9]+:)?${ver_regex}-[0-9]+$"

  (
    cd "$ARCH_OUT_DIR"

    shopt -s nullglob
    local pkgs=(./*.pkg.tar.zst)
    shopt -u nullglob
    if [[ "${#pkgs[@]}" -ne 2 ]]; then
      echo "ERROR: expected exactly 2 Arch packages (ucc-rusted and uwcc-dkms), found ${#pkgs[@]}" >&2
      exit 1
    fi
    local pkg
    for pkg in "${pkgs[@]}"; do
      if [[ -L "$pkg" || ! -f "$pkg" ]]; then
        echo "ERROR: package entry is not a regular file: ${pkg}" >&2
        exit 1
      fi
    done
    _validate_sha256sums_format SHA256SUMS
    local expected_sums actual_sums
    expected_sums="$(printf '%s\n' "${pkgs[@]#./}" | LC_ALL=C sort)"
    actual_sums="$(awk '{f=$2; sub(/^\*/, "", f); sub(/^\.\//, "", f); print f}' SHA256SUMS | LC_ALL=C sort)"
    if [[ "$(wc -l < SHA256SUMS)" -ne 2 || "$actual_sums" != "$expected_sums" ]]; then
      echo "ERROR: SHA256SUMS entries do not exactly match the 2 expected Arch packages" >&2
      exit 1
    fi
    sha256sum -c SHA256SUMS

    local seen_main=0
    local seen_dkms=0
    local pkginfo pkgname pkgver base_name
    for pkg in "${pkgs[@]}"; do
      if command -v bsdtar >/dev/null 2>&1; then
        pkginfo="$(bsdtar -q -xOf "$pkg" .PKGINFO)"
      else
        pkginfo="$(tar --use-compress-program=zstd -xOf "$pkg" .PKGINFO)"
      fi
      pkgname="$(awk -F' = ' '$1=="pkgname"{print $2; exit}' <<<"$pkginfo")"
      pkgver="$(awk -F' = ' '$1=="pkgver"{print $2; exit}' <<<"$pkginfo")"
      base_name="${pkg#./}"

      if [[ "$base_name" == *:* ]]; then
        echo "ERROR: package filename '${base_name}' contains ':' (unsupported by artifacts/NTFS); sanitize ':' to '_'" >&2
        exit 1
      fi

      if ! [[ "$pkgver" =~ $pkgver_regex ]]; then
        echo "ERROR: package '${base_name}' (.PKGINFO pkgname='${pkgname}') has unexpected pkgver '${pkgver}' for release version '${VERSION}'" >&2
        exit 1
      fi

      case "$pkgname" in
        ucc-rusted)
          if [[ "$base_name" != ucc-rusted-*.pkg.tar.zst ]]; then
            echo "ERROR: unexpected filename '${base_name}' for pkgname '${pkgname}'" >&2
            exit 1
          fi
          seen_main=$((seen_main + 1))
          ;;
        uwcc-dkms)
          if [[ "$base_name" != uwcc-dkms-*.pkg.tar.zst ]]; then
            echo "ERROR: unexpected filename '${base_name}' for pkgname '${pkgname}'" >&2
            exit 1
          fi
          seen_dkms=$((seen_dkms + 1))
          ;;
        *)
          echo "ERROR: unexpected Arch pkgname '${pkgname}' in '${base_name}'" >&2
          exit 1
          ;;
      esac
    done

    if [[ "$seen_main" -ne 1 || "$seen_dkms" -ne 1 ]]; then
      echo "ERROR: expected exactly 1 ucc-rusted (${seen_main}) and 1 uwcc-dkms (${seen_dkms}) package" >&2
      exit 1
    fi
  )
}

run_sign_packages() {
  if [[ -z "$VERSION" ]]; then
    echo "ERROR: missing required argument --version for mode sign-packages" >&2
    usage >&2
    exit 2
  fi
  if [[ ! -d "$ARCH_OUT_DIR" ]]; then
    echo "ERROR: Arch package output directory not found: $ARCH_OUT_DIR" >&2
    exit 1
  fi

  verify_expected_packages
  setup_gpg_home

  shopt -s nullglob
  local pkgs=("${ARCH_OUT_DIR}"/*.pkg.tar.zst)
  shopt -u nullglob

  echo "==> Signing Arch binary packages (${#pkgs[@]}) with key ${GPG_FPR}"
  pushd "$ARCH_OUT_DIR" >/dev/null
  local pkg sig_file
  for pkg in ./*.pkg.tar.zst; do
    gpg_detach_sign "$pkg"
    gpg --batch --verify "${pkg}.sig" "$pkg"
  done
  shopt -s nullglob
  for sig_file in ./*.pkg.tar.zst.sig; do
    if [[ ! -f "${sig_file%.sig}" ]]; then
      rm -f -- "$sig_file"
    fi
  done
  shopt -u nullglob
  popd >/dev/null

  export_public_key
  chmod -R a+rX -- "$OUT_DIR"
  ls -la "$ARCH_OUT_DIR"
}

run_index_db() {
  if [[ ! -d "$ARCH_OUT_DIR" ]]; then
    echo "ERROR: Arch package output directory not found: $ARCH_OUT_DIR" >&2
    exit 1
  fi

  if [[ -n "$VERSION" ]]; then
    verify_expected_packages
  fi

  pushd "$ARCH_OUT_DIR" >/dev/null
  shopt -s nullglob
  local pkgs=(./*.pkg.tar.zst)
  shopt -u nullglob
  if [[ "${#pkgs[@]}" -eq 0 ]]; then
    echo "ERROR: no .pkg.tar.zst packages found in ${ARCH_OUT_DIR}" >&2
    exit 1
  fi

  local pkg base_name
  for pkg in "${pkgs[@]}"; do
    if [[ -L "$pkg" || ! -f "$pkg" ]]; then
      echo "ERROR: package entry is not a regular file: ${pkg}" >&2
      exit 1
    fi
    base_name="${pkg#./}"
    if [[ "$base_name" == *:* ]]; then
      echo "ERROR: package filename '${base_name}' contains ':' (unsupported by artifacts/NTFS)" >&2
      exit 1
    fi
    if [[ -e "${pkg}.sig" || -L "${pkg}.sig" ]]; then
      if [[ -L "${pkg}.sig" || ! -f "${pkg}.sig" || ! -s "${pkg}.sig" ]]; then
        echo "ERROR: package signature is not a non-empty regular file: ${pkg}.sig" >&2
        exit 1
      fi
    fi
  done

  if [[ -L SHA256SUMS || ! -f SHA256SUMS || ! -s SHA256SUMS ]]; then
    echo "ERROR: missing or empty SHA256SUMS in ${ARCH_OUT_DIR}; run build-only first" >&2
    exit 1
  fi
  _validate_sha256sums_format SHA256SUMS
  local expected_pkgs_list actual_pkgs_list
  expected_pkgs_list="$(awk '{ f=$2; sub(/^\*/, "", f); sub(/^\.\//, "", f); print f }' SHA256SUMS | LC_ALL=C sort)"
  actual_pkgs_list="$(printf '%s\n' "${pkgs[@]#./}" | LC_ALL=C sort)"
  if [[ "$expected_pkgs_list" != "$actual_pkgs_list" ]]; then
    echo "ERROR: .pkg.tar.zst files in ${ARCH_OUT_DIR} do not exactly match SHA256SUMS" >&2
    exit 1
  fi
  sha256sum -c SHA256SUMS

  local db_stage_dir
  db_stage_dir="$(mktemp -d "${ARCH_OUT_DIR}/.tmp.db.XXXXXX")"
  STAGED_TMP_PATHS+=("$db_stage_dir")
  local repo_add_help
  repo_add_help="$(repo-add --help 2>&1 || true)"
  if [[ "$repo_add_help" == *"--include-sigs"* ]]; then
    if ! repo-add --include-sigs "${db_stage_dir}/ucc-rusted.db.tar.gz" "${pkgs[@]}"; then
      rm -rf -- "$db_stage_dir"
      exit 1
    fi
  else
    if ! repo-add "${db_stage_dir}/ucc-rusted.db.tar.gz" "${pkgs[@]}"; then
      rm -rf -- "$db_stage_dir"
      exit 1
    fi
  fi

  # Atomically publish staged DB archives and materialized regular files (GitHub Pages does not serve symlinks reliably).
  chmod 0644 -- "${db_stage_dir}/ucc-rusted.db.tar.gz" "${db_stage_dir}/ucc-rusted.files.tar.gz"
  atomic_write_cmd "./ucc-rusted.db" cat "${db_stage_dir}/ucc-rusted.db.tar.gz"
  atomic_write_cmd "./ucc-rusted.files" cat "${db_stage_dir}/ucc-rusted.files.tar.gz"
  mv -f -- "${db_stage_dir}/ucc-rusted.db.tar.gz" "./ucc-rusted.db.tar.gz"
  mv -f -- "${db_stage_dir}/ucc-rusted.files.tar.gz" "./ucc-rusted.files.tar.gz"
  rm -rf -- "$db_stage_dir"
  STAGED_TMP_PATHS=()
  rm -f ucc-rusted.db*.old ucc-rusted.files*.old ucc-rusted.db*.sig ucc-rusted.files*.sig
  popd >/dev/null
  chmod -R a+rX -- "$OUT_DIR"
  ls -la "$ARCH_OUT_DIR"
}

html_escape() {
  printf '%s' "$1" | sed \
    -e 's/&/\&amp;/g' \
    -e 's/</\&lt;/g' \
    -e 's/>/\&gt;/g' \
    -e 's/"/\&quot;/g' \
    -e "s/'/\&#39;/g"
}

render_site_html() {
  local signed_flag="$1"
  local sig_section=""
  local sha_pre=""
  local resolved_key_base="${KEY_BASE_URL:-${REPO_URL}/releases/download/v${VERSION}}"
  local release_page="${REPO_URL}/releases/tag/v${VERSION}"

  if [[ ! -L "${ARCH_OUT_DIR}/SHA256SUMS" && -f "${ARCH_OUT_DIR}/SHA256SUMS" ]]; then
    sha_pre="$(cat "${ARCH_OUT_DIR}/SHA256SUMS")"
  fi

  local repo_url_html pages_url_html key_base_html version_html release_page_html sha_pre_html gpg_fpr_html
  repo_url_html="$(html_escape "$REPO_URL")"
  pages_url_html="$(html_escape "$PAGES_URL")"
  key_base_html="$(html_escape "$resolved_key_base")"
  version_html="$(html_escape "$VERSION")"
  release_page_html="$(html_escape "$release_page")"
  sha_pre_html="$(html_escape "$sha_pre")"
  gpg_fpr_html="$(html_escape "$GPG_FPR")"

  if [[ "$signed_flag" -eq 1 ]]; then
    if [[ "$resolved_key_base" == "$PAGES_URL" ]]; then
      sig_section="$(cat <<EOF
<h3>1. Download public key and verify its fingerprint out-of-band</h3>
<p>This snapshot was staged from <code>main</code>. Download <code>ucc-rusted.gpg</code> and <code>KEY_FINGERPRINT.txt</code> and cross-check the fingerprint against <a href="${repo_url_html}/releases">${repo_url_html}/releases</a> before trusting it in <code>pacman</code>:</p>
<pre><code>curl -fsSLO ${pages_url_html}/ucc-rusted.gpg
curl -fsSLO ${pages_url_html}/arch/x86_64/KEY_FINGERPRINT.txt
gpg --show-keys --with-fingerprint ucc-rusted.gpg
cat KEY_FINGERPRINT.txt
sudo pacman-key --add ucc-rusted.gpg
sudo pacman-key --lsign-key ${gpg_fpr_html}</code></pre>
<h3>2. Add repository to <code>/etc/pacman.conf</code></h3>
<pre><code>[ucc-rusted]
SigLevel = Required
Server = ${pages_url_html}/arch/\$arch</code></pre>
EOF
)"
    else
      sig_section="$(cat <<EOF
<h3>1. Download public key and verify its fingerprint out-of-band</h3>
<p>Obtain <code>ucc-rusted.gpg</code> and <code>KEY_FINGERPRINT.txt</code> from <a href="${release_page_html}">GitHub Release v${version_html}</a> before trusting the key in <code>pacman</code>:</p>
<pre><code>curl -fsSLO ${key_base_html}/ucc-rusted.gpg
curl -fsSLO ${key_base_html}/KEY_FINGERPRINT.txt
gpg --show-keys --with-fingerprint ucc-rusted.gpg
cat KEY_FINGERPRINT.txt
sudo pacman-key --add ucc-rusted.gpg
sudo pacman-key --lsign-key ${gpg_fpr_html}</code></pre>
<h3>2. Add repository to <code>/etc/pacman.conf</code></h3>
<pre><code>[ucc-rusted]
SigLevel = Required
Server = ${pages_url_html}/arch/\$arch</code></pre>
EOF
)"
    fi
  else
    sig_section="$(cat <<EOF
<h3>1. Add repository to <code>/etc/pacman.conf</code></h3>
<p>Local unsigned staging repository (<code>--allow-unsigned</code>):</p>
<pre><code>[ucc-rusted]
SigLevel = Optional TrustAll
Server = ${pages_url_html}/arch/\$arch</code></pre>
EOF
)"
  fi

  atomic_write_cmd "${OUT_DIR}/.nojekyll" true
  atomic_write_cmd "${OUT_DIR}/index.html" cat <<EOF
<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>ucc-rusted Arch Linux Repository</title>
  <style>
    body { font-family: system-ui, -apple-system, sans-serif; max-width: 820px; margin: 2.5rem auto; padding: 0 1rem; line-height: 1.5; color: #1f2328; }
    code, pre { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; background: #f6f8fa; border-radius: 6px; }
    pre { padding: 0.9rem 1rem; overflow-x: auto; }
    h1, h2, h3 { margin-top: 1.6rem; }
  </style>
</head>
<body>
  <h1>ucc-rusted Arch Linux / CachyOS Repository</h1>
  <p>Automated binary repository for <a href="${repo_url_html}">${repo_url_html}</a> (release <code>v${version_html}</code>).</p>
  ${sig_section}
  <h3>Install &amp; update via pacman / yay</h3>
  <pre><code>sudo pacman -Syu ucc-rusted uwcc-dkms
# subsequent updates:
yay -Syu</code></pre>
  <h3>SHA-256 Checksums (<code>arch/x86_64/SHA256SUMS</code>)</h3>
  <pre><code>${sha_pre_html}</code></pre>
</body>
</html>
EOF
}

verify_pacman_db_contents() {
  local require_pgpsig="${1:-0}"
  local db_tar_listing desc_list_raw files_tar_listing files_desc_raw files_list_raw
  local -a desc_entries=()
  local -a files_desc_entries=()
  local -a files_list_entries=()
  local entry desc_content db_file db_sha expected_sha db_pgpsig expected_pgpsig
  local files_desc_content files_db_file files_db_sha files_entry files_entry_content
  local -A seen_files=()

  if ! cmp -s ucc-rusted.db ucc-rusted.db.tar.gz; then
    echo "ERROR: ucc-rusted.db does not match ucc-rusted.db.tar.gz" >&2
    exit 1
  fi
  if ! cmp -s ucc-rusted.files ucc-rusted.files.tar.gz; then
    echo "ERROR: ucc-rusted.files does not match ucc-rusted.files.tar.gz" >&2
    exit 1
  fi

  if [[ "$(wc -l < SHA256SUMS)" -ne 2 ]]; then
    echo "ERROR: expected exactly 2 entries in SHA256SUMS" >&2
    exit 1
  fi

  if ! db_tar_listing="$(tar -tzf ucc-rusted.db.tar.gz)"; then
    echo "ERROR: ucc-rusted.db.tar.gz is not a valid gzip tar archive" >&2
    exit 1
  fi
  desc_list_raw="$(grep -E '/desc$' <<<"$db_tar_listing" || true)"
  if [[ -n "$desc_list_raw" ]]; then
    mapfile -t desc_entries <<<"$desc_list_raw"
  fi
  if [[ "${#desc_entries[@]}" -ne 2 ]]; then
    echo "ERROR: expected exactly 2 package entries in ucc-rusted.db.tar.gz, found ${#desc_entries[@]}" >&2
    exit 1
  fi
  for entry in "${desc_entries[@]}"; do
    if [[ ! "$entry" =~ ^[A-Za-z0-9@_+][A-Za-z0-9@._+:-]*/desc$ ]]; then
      echo "ERROR: unexpected desc entry path '${entry}' in ucc-rusted.db.tar.gz" >&2
      exit 1
    fi
  done

  if ! files_tar_listing="$(tar -tzf ucc-rusted.files.tar.gz)"; then
    echo "ERROR: ucc-rusted.files.tar.gz is not a valid gzip tar archive" >&2
    exit 1
  fi
  files_desc_raw="$(grep -E '/desc$' <<<"$files_tar_listing" || true)"
  if [[ -n "$files_desc_raw" ]]; then
    mapfile -t files_desc_entries <<<"$files_desc_raw"
  fi
  if [[ "${#files_desc_entries[@]}" -ne 2 ]]; then
    echo "ERROR: expected exactly 2 package desc entries in ucc-rusted.files.tar.gz, found ${#files_desc_entries[@]}" >&2
    exit 1
  fi
  if [[ "$(printf '%s\n' "${desc_entries[@]}" | LC_ALL=C sort)" != "$(printf '%s\n' "${files_desc_entries[@]}" | LC_ALL=C sort)" ]]; then
    echo "ERROR: ucc-rusted.files.tar.gz desc entries do not match ucc-rusted.db.tar.gz" >&2
    exit 1
  fi
  files_list_raw="$(grep -E '/files$' <<<"$files_tar_listing" || true)"
  if [[ -n "$files_list_raw" ]]; then
    mapfile -t files_list_entries <<<"$files_list_raw"
  fi
  if [[ "${#files_list_entries[@]}" -ne 2 ]]; then
    echo "ERROR: expected exactly 2 package files entries in ucc-rusted.files.tar.gz, found ${#files_list_entries[@]}" >&2
    exit 1
  fi

  _extract_unique_desc_field() {
    local content="$1"
    local field="$2"
    awk -v target="%${field}%" '
      /^%[A-Z0-9_]+%$/ {
        in_target = 0
        seen[$0]++
        if (seen[$0] > 1) { err = 1; exit 3 }
        if ($0 == target) {
          if (getline val <= 0 || val == "" || val ~ /^%[A-Z0-9_]+%$/) { err = 1; exit 4 }
          out = val
          in_target = 1
        }
        next
      }
      in_target {
        if ($0 != "") { err = 1; exit 5 }
        in_target = 0
      }
      END {
        if (!err && out != "") { print out }
      }
    ' <<<"$content"
  }

  for entry in "${desc_entries[@]}"; do
    desc_content="$(tar --no-wildcards -xOzf ucc-rusted.db.tar.gz -- "$entry")"
    if ! db_file="$(_extract_unique_desc_field "$desc_content" "FILENAME")"; then
      echo "ERROR: malformed or duplicate section header in db entry '${entry}'" >&2
      exit 1
    fi
    if ! db_sha="$(_extract_unique_desc_field "$desc_content" "SHA256SUM")"; then
      echo "ERROR: malformed or duplicate section header in db entry '${entry}'" >&2
      exit 1
    fi
    if [[ -z "$db_file" || -z "$db_sha" ]]; then
      echo "ERROR: missing %FILENAME% or %SHA256SUM% in db entry '${entry}'" >&2
      exit 1
    fi
    if [[ ! "$db_file" =~ ^[A-Za-z0-9@_+][A-Za-z0-9@._+-]*\.pkg\.tar\.zst$ ]]; then
      echo "ERROR: unsafe %FILENAME% '${db_file}' in db entry '${entry}'" >&2
      exit 1
    fi
    _validate_sha256sums_format SHA256SUMS
    expected_sha="$(TARGET_FILE="$db_file" awk '{f=$2; sub(/^\*/, "", f); sub(/^\.\//, "", f); if (f==ENVIRON["TARGET_FILE"]) {print $1; exit}}' SHA256SUMS)"
    if [[ -z "$expected_sha" || "$db_sha" != "$expected_sha" ]]; then
      echo "ERROR: db entry '${entry}' (${db_file}) SHA256 '${db_sha}' does not match verified SHA256SUMS ('${expected_sha}')" >&2
      exit 1
    fi
    if [[ -n "${seen_files["$db_file"]:-}" ]]; then
      echo "ERROR: duplicate %FILENAME% '${db_file}' in ucc-rusted.db.tar.gz" >&2
      exit 1
    fi
    if ! db_pgpsig="$(_extract_unique_desc_field "$desc_content" "PGPSIG")"; then
      echo "ERROR: malformed or duplicate %PGPSIG% section in db entry '${entry}'" >&2
      exit 1
    fi
    if [[ -n "$db_pgpsig" ]]; then
      if [[ -L "${db_file}.sig" || ! -f "${db_file}.sig" || ! -s "${db_file}.sig" ]]; then
        echo "ERROR: db entry '${entry}' (${db_file}) contains %PGPSIG% but '${db_file}.sig' is missing or not a non-empty regular file" >&2
        exit 1
      fi
      expected_pgpsig="$(base64 -w0 -- "${db_file}.sig")"
      if [[ "$db_pgpsig" != "$expected_pgpsig" ]]; then
        echo "ERROR: db entry '${entry}' (${db_file}) %PGPSIG% does not match '${db_file}.sig'" >&2
        exit 1
      fi
    elif [[ "$require_pgpsig" -eq 1 ]]; then
      echo "ERROR: db entry '${entry}' (${db_file}) is missing required %PGPSIG% in signed mode" >&2
      exit 1
    fi

    files_desc_content="$(tar --no-wildcards -xOzf ucc-rusted.files.tar.gz -- "$entry")"
    if ! files_db_file="$(_extract_unique_desc_field "$files_desc_content" "FILENAME")"; then
      echo "ERROR: malformed or duplicate section header in files db entry '${entry}'" >&2
      exit 1
    fi
    if ! files_db_sha="$(_extract_unique_desc_field "$files_desc_content" "SHA256SUM")"; then
      echo "ERROR: malformed or duplicate section header in files db entry '${entry}'" >&2
      exit 1
    fi
    local files_db_pgpsig
    if ! files_db_pgpsig="$(_extract_unique_desc_field "$files_desc_content" "PGPSIG")"; then
      echo "ERROR: malformed or duplicate %PGPSIG% section in files db entry '${entry}'" >&2
      exit 1
    fi
    if [[ "$files_db_file" != "$db_file" || "$files_db_sha" != "$db_sha" || "$files_db_pgpsig" != "$db_pgpsig" ]]; then
      echo "ERROR: files db entry '${entry}' (%FILENAME%='${files_db_file}', %SHA256SUM%='${files_db_sha}', %PGPSIG% parity) does not match ucc-rusted.db.tar.gz ('${db_file}', '${db_sha}')" >&2
      exit 1
    fi

    files_entry="${entry%/desc}/files"
    if ! grep -Fxq -- "$files_entry" <<<"$files_tar_listing"; then
      echo "ERROR: missing '${files_entry}' in ucc-rusted.files.tar.gz" >&2
      exit 1
    fi
    files_entry_content="$(tar --no-wildcards -xOzf ucc-rusted.files.tar.gz -- "$files_entry")"
    if [[ -z "$files_entry_content" ]]; then
      echo "ERROR: empty '${files_entry}' in ucc-rusted.files.tar.gz" >&2
      exit 1
    fi

    seen_files["$db_file"]=1
  done

  if [[ "${#seen_files[@]}" -ne 2 ]]; then
    echo "ERROR: expected 2 distinct package entries in ucc-rusted.db.tar.gz, got ${#seen_files[@]}" >&2
    exit 1
  fi
}

run_finalize_signed() {
  if [[ -z "$VERSION" ]]; then
    echo "ERROR: missing required argument --version for mode finalize-signed" >&2
    usage >&2
    exit 2
  fi
  if [[ ! -d "$ARCH_OUT_DIR" ]]; then
    echo "ERROR: Arch package output directory not found: $ARCH_OUT_DIR" >&2
    exit 1
  fi

  verify_expected_packages
  setup_gpg_home

  pushd "$ARCH_OUT_DIR" >/dev/null
  local req
  for req in ucc-rusted.db.tar.gz ucc-rusted.db ucc-rusted.files.tar.gz ucc-rusted.files; do
    if [[ -L "$req" || ! -f "$req" || ! -s "$req" ]]; then
      echo "ERROR: missing or invalid pacman database file '${req}' in ${ARCH_OUT_DIR}" >&2
      exit 1
    fi
  done

  verify_pacman_db_contents 1

  shopt -s nullglob
  local pkgs=(./*.pkg.tar.zst)
  shopt -u nullglob
  if [[ "${#pkgs[@]}" -eq 0 ]]; then
    echo "ERROR: no .pkg.tar.zst packages found in ${ARCH_OUT_DIR}" >&2
    exit 1
  fi

  local pkg
  for pkg in "${pkgs[@]}"; do
    if [[ -L "${pkg}.sig" || ! -f "${pkg}.sig" || ! -s "${pkg}.sig" ]]; then
      echo "ERROR: missing package signature '${pkg}.sig'" >&2
      exit 1
    fi
    gpg --batch --verify "${pkg}.sig" "$pkg"
  done

  gpg_detach_sign "ucc-rusted.db.tar.gz"
  gpg_detach_sign "ucc-rusted.files.tar.gz"
  atomic_write_cmd "ucc-rusted.db.sig" cat "ucc-rusted.db.tar.gz.sig"
  atomic_write_cmd "ucc-rusted.files.sig" cat "ucc-rusted.files.tar.gz.sig"

  gpg --batch --verify "ucc-rusted.db.tar.gz.sig" "ucc-rusted.db.tar.gz"
  gpg --batch --verify "ucc-rusted.db.sig" "ucc-rusted.db"
  gpg --batch --verify "ucc-rusted.files.tar.gz.sig" "ucc-rusted.files.tar.gz"
  gpg --batch --verify "ucc-rusted.files.sig" "ucc-rusted.files"
  popd >/dev/null

  export_public_key
  atomic_write_cmd "${ARCH_OUT_DIR}/VERSION.txt" printf '%s\n' "$VERSION"
  render_site_html 1
  chmod -R a+rX -- "$OUT_DIR"
  ls -la "$ARCH_OUT_DIR"
}

case "$MODE" in
  build-only)
    run_build_only
    ;;
  sign-packages)
    run_sign_packages
    ;;
  index-db)
    run_index_db
    ;;
  finalize-signed)
    run_finalize_signed
    ;;
  all)
    if [[ -z "${ARCH_REPO_GPG_KEY:-}" && "$ALLOW_UNSIGNED" -ne 1 ]]; then
      echo "ERROR: ARCH_REPO_GPG_KEY secret is required (pass --allow-unsigned only for local unsigned testing)" >&2
      exit 1
    fi
    run_build_only
    if [[ -n "${ARCH_REPO_GPG_KEY:-}" ]]; then
      run_sign_packages
      run_index_db
      run_finalize_signed
    else
      echo "::warning::Assembling unsigned pacman repository (--allow-unsigned)"
      run_index_db
      pushd "$ARCH_OUT_DIR" >/dev/null
      verify_pacman_db_contents 0
      popd >/dev/null
      render_site_html 0
      chmod -R a+rX -- "$OUT_DIR"
    fi
    ;;
esac
