#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build binary Arch Linux packages (ucc-rusted, uwcc-dkms) and assemble a static
# pacman repository layout suitable for GitHub Pages deployment.

set -euo pipefail

VERSION=""
TARBALL=""
PKGBUILD_PATH=""
INSTALL_PATH=""
OUT_DIR=""
REPO_URL="https://github.com/Frixlt/UCC"
PAGES_URL="https://frixlt.github.io/UCC"

usage() {
  cat <<'EOF'
Usage: build_arch_repo.sh --version <ver> --tarball <tar.gz> --pkgbuild <PKGBUILD> \
                          --install <ucc.install> --out-dir <dir> \
                          [--repo-url <url>] [--pages-url <url>]
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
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

for req_var in VERSION TARBALL PKGBUILD_PATH INSTALL_PATH OUT_DIR; do
  if [[ -z "${!req_var}" ]]; then
    echo "ERROR: missing required argument for ${req_var}" >&2
    usage >&2
    exit 2
  fi
done

for req_file in "$TARBALL" "$PKGBUILD_PATH" "$INSTALL_PATH"; do
  if [[ ! -f "$req_file" ]]; then
    echo "ERROR: input file not found: $req_file" >&2
    exit 1
  fi
done

TARBALL="$(readlink -f "$TARBALL")"
PKGBUILD_PATH="$(readlink -f "$PKGBUILD_PATH")"
INSTALL_PATH="$(readlink -f "$INSTALL_PATH")"
mkdir -p "$OUT_DIR"
OUT_DIR="$(readlink -f "$OUT_DIR")"

REPO_URL="${REPO_URL%/}"
PAGES_URL="${PAGES_URL%/}"

WORK_DIR="/tmp/ucc-arch-build"
GPG_TMP=""
cleanup() {
  if [[ -n "$GPG_TMP" && -d "$GPG_TMP" ]]; then
    GNUPGHOME="$GPG_TMP" gpgconf --kill gpg-agent >/dev/null 2>&1 || true
    rm -rf "$GPG_TMP"
  fi
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

if ! id -u builder >/dev/null 2>&1; then
  useradd -m -s /bin/bash builder
fi

rm -rf "$WORK_DIR"
mkdir -p \
  "${WORK_DIR}/ucc-rusted" \
  "${WORK_DIR}/src" \
  "${WORK_DIR}/pkgs/ucc-rusted" \
  "${WORK_DIR}/pkgs/uwcc-dkms"

cp "$PKGBUILD_PATH" "${WORK_DIR}/ucc-rusted/PKGBUILD"
cp "$INSTALL_PATH" "${WORK_DIR}/ucc-rusted/ucc.install"
cp "$TARBALL" "${WORK_DIR}/ucc-rusted/ucc-${VERSION}.tar.gz"
tar -xzf "$TARBALL" -C "${WORK_DIR}/src"

chown -R builder:builder "$WORK_DIR"

echo "==> Building ucc-rusted ${VERSION} inside clean Arch builder environment"
su -s /bin/bash builder -c \
  "cd '${WORK_DIR}/ucc-rusted' && unset PKGDEST DESTDIR && PKGDEST='${WORK_DIR}/pkgs/ucc-rusted' makepkg --noconfirm"

DKMS_DIR="${WORK_DIR}/src/ucc-${VERSION}/kernel/uwcc-rs/packaging/arch"
if [[ ! -f "${DKMS_DIR}/PKGBUILD" ]]; then
  echo "ERROR: uwcc-dkms PKGBUILD not found in unpacked tarball at ${DKMS_DIR}" >&2
  exit 1
fi

echo "==> Building uwcc-dkms ${VERSION} from unpacked tarball"
su -s /bin/bash builder -c \
  "cd '${DKMS_DIR}' && unset PKGDEST DESTDIR && PKGDEST='${WORK_DIR}/pkgs/uwcc-dkms' makepkg --noconfirm --nodeps"

ARCH_OUT_DIR="${OUT_DIR}/arch/x86_64"
mkdir -p "$ARCH_OUT_DIR"
rm -f "${ARCH_OUT_DIR}"/*.pkg.tar.zst "${ARCH_OUT_DIR}"/*.pkg.tar.zst.sig \
  "${ARCH_OUT_DIR}/ucc-rusted.db"* "${ARCH_OUT_DIR}/ucc-rusted.files"*

shopt -s nullglob
copied_main=0
for pkg in "${WORK_DIR}/pkgs/ucc-rusted"/ucc-rusted-*.pkg.tar.zst; do
  if [[ "$pkg" == *-debug-*.pkg.tar.zst ]]; then
    continue
  fi
  cp "$pkg" "$ARCH_OUT_DIR/"
  copied_main=$((copied_main + 1))
done

copied_dkms=0
for pkg in "${WORK_DIR}/pkgs/uwcc-dkms"/uwcc-dkms-*.pkg.tar.zst; do
  if [[ "$pkg" == *-debug-*.pkg.tar.zst ]]; then
    continue
  fi
  cp "$pkg" "$ARCH_OUT_DIR/"
  copied_dkms=$((copied_dkms + 1))
done
shopt -u nullglob

if [[ "$copied_main" -eq 0 || "$copied_dkms" -eq 0 ]]; then
  echo "ERROR: expected both ucc-rusted (${copied_main}) and uwcc-dkms (${copied_dkms}) packages" >&2
  exit 1
fi

SIGNED=0
GPG_FPR=""
if [[ -n "${ARCH_REPO_GPG_KEY:-}" ]]; then
  echo "==> Signing Arch packages and pacman database"
  GPG_TMP="$(mktemp -d)"
  chmod 700 "$GPG_TMP"
  cat > "${GPG_TMP}/gpg.conf" <<'EOF'
batch
yes
pinentry-mode loopback
EOF
  cat > "${GPG_TMP}/gpg-agent.conf" <<'EOF'
allow-loopback-pinentry
allow-preset-passphrase
default-cache-ttl 3600
max-cache-ttl 3600
EOF
  export GNUPGHOME="$GPG_TMP"
  gpgconf --launch gpg-agent

  printf '%s\n' "$ARCH_REPO_GPG_KEY" | gpg --batch --import
  GPG_FPR="$(gpg --list-secret-keys --with-colons | awk -F: '$1=="fpr"{print $10; exit}')"
  if [[ -z "$GPG_FPR" ]]; then
    echo "ERROR: ARCH_REPO_GPG_KEY was provided, but no secret key fingerprint could be read" >&2
    exit 1
  fi

  if [[ -n "${ARCH_REPO_GPG_PASSPHRASE:-}" ]]; then
    if [[ ! -x /usr/lib/gnupg/gpg-preset-passphrase ]]; then
      echo "ERROR: /usr/lib/gnupg/gpg-preset-passphrase not found" >&2
      exit 1
    fi
    while IFS= read -r grip; do
      [[ -n "$grip" ]] || continue
      printf '%s\n' "$ARCH_REPO_GPG_PASSPHRASE" | /usr/lib/gnupg/gpg-preset-passphrase --preset "$grip"
    done < <(gpg --list-secret-keys --with-colons | awk -F: '$1=="grp"{print $10}')
  fi

  (
    cd "$ARCH_OUT_DIR"
    shopt -s nullglob
    for pkg in ./*.pkg.tar.zst; do
      gpg --batch --yes --pinentry-mode loopback --detach-sign --use-agent --local-user "$GPG_FPR" "$pkg"
    done
    repo-add --sign --key "$GPG_FPR" ucc-rusted.db.tar.gz ./*.pkg.tar.zst
  )

  gpg --armor --export "$GPG_FPR" > "${OUT_DIR}/ucc-rusted.gpg"
  cp "${OUT_DIR}/ucc-rusted.gpg" "${ARCH_OUT_DIR}/ucc-rusted.gpg"
  printf '%s\n' "$GPG_FPR" > "${ARCH_OUT_DIR}/KEY_FINGERPRINT.txt"
  SIGNED=1
else
  echo "==> Assembling unsigned pacman database (ARCH_REPO_GPG_KEY not set)"
  (
    cd "$ARCH_OUT_DIR"
    repo-add ucc-rusted.db.tar.gz ./*.pkg.tar.zst
  )
fi

# GitHub Pages does not serve pacman symlinks reliably; materialize .db/.files as regular files.
(
  cd "$ARCH_OUT_DIR"
  for link_name in ucc-rusted.db ucc-rusted.files ucc-rusted.db.sig ucc-rusted.files.sig; do
    if [[ -L "$link_name" ]]; then
      target_file="$(readlink -f "$link_name")"
      rm -f "$link_name"
      cp "$target_file" "$link_name"
    fi
  done
  sha256sum ./*.pkg.tar.zst > SHA256SUMS
)

touch "${OUT_DIR}/.nojekyll"

if [[ "$SIGNED" -eq 1 ]]; then
  SIG_SECTION="$(cat <<EOF
<h3>1. Import repository GPG key</h3>
<pre><code>curl -fsSL ${PAGES_URL}/ucc-rusted.gpg | sudo pacman-key --add -
sudo pacman-key --lsign-key ${GPG_FPR}</code></pre>
<h3>2. Add repository to <code>/etc/pacman.conf</code></h3>
<pre><code>[ucc-rusted]
Server = ${PAGES_URL}/arch/\$arch</code></pre>
EOF
)"
else
  SIG_SECTION="$(cat <<EOF
<h3>1. Add repository to <code>/etc/pacman.conf</code></h3>
<p>Repository database is currently unsigned (<code>ARCH_REPO_GPG_KEY</code> secret not configured):</p>
<pre><code>[ucc-rusted]
SigLevel = Optional TrustAll
Server = ${PAGES_URL}/arch/\$arch</code></pre>
EOF
)"
fi

SHA_PRE="$(cat "${ARCH_OUT_DIR}/SHA256SUMS")"

cat > "${OUT_DIR}/index.html" <<EOF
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
  <p>Automated binary repository for <a href="${REPO_URL}">${REPO_URL}</a> (release <code>v${VERSION}</code>).</p>
  ${SIG_SECTION}
  <h3>Install &amp; update via pacman / yay</h3>
  <pre><code>sudo pacman -Syu ucc-rusted uwcc-dkms
# subsequent updates:
yay -Syu</code></pre>
  <h3>SHA-256 Checksums (<code>arch/x86_64/SHA256SUMS</code>)</h3>
  <pre><code>${SHA_PRE}</code></pre>
</body>
</html>
EOF

chmod -R a+rX "$OUT_DIR"
ls -la "$ARCH_OUT_DIR"
