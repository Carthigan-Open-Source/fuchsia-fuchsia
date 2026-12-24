#!/bin/sh
#
# Copyright 2026 The Fuchsia Authors
#
# Use of this source code is governed by a MIT-style
# license that can be found in the LICENSE file or at
# https://opensource.org/licenses/MIT

# This script runs within the chroot of the created Debian distribution.
# It downloads, cryptographically verifies (Debian archive GPG signature and
# SHA-256), and installs a pinned kernel image .deb from snapshot.debian.org.

set -eu
export LC_ALL=C

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  echo "Usage: $0 <snapshot-deb-url> <sha256> [suite]" >&2
  exit 1
fi

# Reject embedded or trailing newlines on raw arguments before command
# substitution (which strips trailing newlines) and regex validation.
nl='
'
cr="$(printf '\r')"
for val in "$@"; do
  case "${val}" in
    *"${nl}"*|*"${cr}"*)
      echo "Error: Arguments must not contain newline characters." >&2
      exit 1
      ;;
  esac
done

url="$1"
expected_sha256="$(printf '%s' "$2" | tr '[:upper:]' '[:lower:]')"
suite="${3-bookworm}"

case "${url}" in
  *..*)
    echo "Error: Kernel URL must not contain '..': ${url}" >&2
    exit 1
    ;;
esac

url_regex='^https://snapshot\.debian\.org/archive/debian/[0-9]{8}T[0-9]{6}Z/pool/main/l/linux(-signed-(amd64|arm64))?/linux-image-[A-Za-z0-9.+~_-]+_(amd64|arm64)\.deb$'
if ! printf '%s\n' "${url}" | grep -Eq "${url_regex}"; then
  echo "Error: Kernel URL must be a pinned snapshot.debian.org linux-image .deb URL: ${url}" >&2
  exit 1
fi

if ! printf '%s\n' "${expected_sha256}" | grep -Eq '^[0-9a-f]{64}$'; then
  echo "Error: SHA-256 must be a 64-character hex digest." >&2
  exit 1
fi

if ! printf '%s\n' "${suite}" | grep -Eq '^[a-z0-9-]+$'; then
  echo "Error: Invalid Debian suite name: ${suite}" >&2
  exit 1
fi

keyring="/usr/share/keyrings/debian-archive-keyring.gpg"
if [ ! -r "${keyring}" ]; then
  echo "Error: Debian archive keyring not found at ${keyring}." >&2
  exit 1
fi

for cmd in apt-get awk chmod dpkg gpgv mktemp sed sha256sum wget xz; do
  if ! command -v "${cmd}" >/dev/null 2>&1; then
    echo "Error: Required tool '${cmd}' is not installed in the chroot." >&2
    exit 1
  fi
done

arch="$(dpkg --print-architecture)"
case "${url}" in
  *"_${arch}.deb") ;;
  *)
    echo "Error: Kernel URL architecture does not match chroot architecture (${arch}): ${url}" >&2
    exit 1
    ;;
esac

snapshot_base="$(printf '%s\n' "${url}" | sed -E 's|^(https://snapshot\.debian\.org/archive/debian/[0-9]{8}T[0-9]{6}Z)/.*$|\1|')"
pool_relpath="${url#"${snapshot_base}/"}"
packages_relpath="main/binary-${arch}/Packages.xz"

tmp_dir="$(mktemp -d)"
tmp_sources="/etc/apt/sources.list.d/sideload-kernel-snapshot.sources"
cleanup() {
  rm -f -- "${tmp_sources}"
  rm -rf -- "${tmp_dir}"
}
trap cleanup EXIT

# Ensure tmp_dir is an absolute path even if TMPDIR is relative, so apt-get
# treats ${deb_path} as a local .deb file rather than a package name.
case "${tmp_dir}" in
  /*) ;;
  *) tmp_dir="$(cd -- "${tmp_dir}" && pwd)" ;;
esac

# Allow the unprivileged _apt user to read the downloaded .deb during install.
chmod 755 "${tmp_dir}"

# 1. Fetch Release and detached Release.gpg from the pinned snapshot and verify
#    the cryptographic signature against the Debian archive keyring.
wget -nv --https-only --tries=3 -O "${tmp_dir}/Release" \
  "${snapshot_base}/dists/${suite}/Release"
wget -nv --https-only --tries=3 -O "${tmp_dir}/Release.gpg" \
  "${snapshot_base}/dists/${suite}/Release.gpg"

gpgv --keyring "${keyring}" "${tmp_dir}/Release.gpg" "${tmp_dir}/Release"

if ! grep -Eq "^(Codename|Suite): ${suite}$" "${tmp_dir}/Release"; then
  echo "Error: Release metadata does not match expected suite '${suite}'." >&2
  exit 1
fi

# 2. Extract and verify the SHA-256 of main/binary-<arch>/Packages.xz.
expected_packages_sha256="$(awk -v target="${packages_relpath}" '
  /^SHA256:/ { in_sha256 = 1; next }
  /^[^ \t]/ { in_sha256 = 0 }
  in_sha256 && $3 == target { print $1; exit }
' "${tmp_dir}/Release" | tr '[:upper:]' '[:lower:]')"

if ! printf '%s\n' "${expected_packages_sha256}" | grep -Eq '^[0-9a-f]{64}$'; then
  echo "Error: Could not find valid SHA-256 for ${packages_relpath} in Release." >&2
  exit 1
fi

wget -nv --https-only --tries=3 -O "${tmp_dir}/Packages.xz" \
  "${snapshot_base}/dists/${suite}/${packages_relpath}"
printf '%s  %s\n' "${expected_packages_sha256}" "${tmp_dir}/Packages.xz" | sha256sum -c - >/dev/null

# 3. Verify that the caller-supplied SHA-256 matches the signed archive index
#    entry for the exact requested .deb path.
archive_sha256="$(xz -dc "${tmp_dir}/Packages.xz" | awk -v target="${pool_relpath}" '
  /^$/ {
    if (filename == target) {
      print sha256
      found = 1
      exit
    }
    filename = ""
    sha256 = ""
    next
  }
  /^Filename: / { filename = substr($0, 11) }
  /^SHA256: / { sha256 = substr($0, 9) }
  END {
    if (!found && filename == target && sha256 != "") {
      print sha256
    }
  }
' | tr '[:upper:]' '[:lower:]')"

if [ -z "${archive_sha256}" ]; then
  echo "Error: ${pool_relpath} not found in signed ${suite} ${packages_relpath}." >&2
  exit 1
fi

if [ "${archive_sha256}" != "${expected_sha256}" ]; then
  echo "Error: Caller SHA-256 does not match signed Debian archive metadata." >&2
  echo "  expected (caller):  ${expected_sha256}" >&2
  echo "  expected (archive): ${archive_sha256}" >&2
  exit 1
fi

# 4. Download the .deb over HTTPS and verify its SHA-256 before installing.
deb_path="${tmp_dir}/sideloaded-kernel.deb"
wget -nv --https-only --tries=3 -O "${deb_path}" "${url}"
printf '%s  %s\n' "${expected_sha256}" "${deb_path}" | sha256sum -c - >/dev/null
chmod 644 "${deb_path}"

# 5. Install via apt-get using the pinned snapshot as a temporary signed source
#    with -t "${suite}" so matching dependencies (including newer versions from
#    NotAutomatic backports suites) are resolved and verified by apt without
#    using dpkg --force-depends.
cat > "${tmp_sources}" << EOF
Types: deb
URIs: ${snapshot_base}
Suites: ${suite}
Components: main
Signed-By: ${keyring}
Check-Valid-Until: no
EOF

export DEBIAN_FRONTEND=noninteractive
apt-get update -o Acquire::Retries=3
apt-get install -y --no-install-recommends -t "${suite}" -o Acquire::Retries=3 "${deb_path}"
