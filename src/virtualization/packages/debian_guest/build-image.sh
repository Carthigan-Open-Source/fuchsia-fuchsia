#!/usr/bin/env bash

# Copyright 2018 The Fuchsia Authors
#
# Use of this source code is governed by a MIT-style
# license that can be found in the LICENSE file or at
# https://opensource.org/licenses/MIT

set -euo pipefail
export LC_ALL=C

readonly SNAPSHOT_KERNEL_URL_REGEX='^https://snapshot\.debian\.org/archive/debian/[0-9]{8}T[0-9]{6}Z/pool/main/l/linux(-signed-(amd64|arm64))?/linux-image-[A-Za-z0-9.+~_-]+_(amd64|arm64)\.deb$'
readonly SHA256_REGEX='^[0-9a-fA-F]{64}$'
readonly SUITE_REGEX='^[a-z0-9-]+$'

usage() {
  cat >&2 << EOF
usage: ${0} <output dir> (arm64|x64) [options]

Builds a Debian-based image, initrd, and kernel suitable for Machina inside an
isolated debos fakemachine VM.

Options:
  --sideload-kernel <deb-url>     Override the kernel with a pinned
                                  snapshot.debian.org linux-image .deb URL.
                                  Requires --sideload-kernel-sha256.
  --sideload-kernel-sha256 <hex>  Expected 64-char SHA-256 hex digest for the
                                  sideloaded kernel .deb (verified against both
                                  the downloaded file and signed Debian archive
                                  metadata).
  --sideload-kernel-suite <suite> Debian suite in the snapshot containing the
                                  sideloaded kernel (default: bookworm).
EOF
  exit 1
}

check_dep() {
  local bin="${1}"
  local package="${2:-${bin}}"
  type -P "${bin}" &>/dev/null && return 0

  echo "Required package ${package} is not installed. (sudo apt install ${package})" >&2
  exit 1
}

validate_single_line() {
  local label="${1}"
  local value="${2}"
  if [[ "${value}" == *$'\n'* || "${value}" == *$'\r'* ]]; then
    echo "Error: ${label} must not contain newline characters." >&2
    exit 1
  fi
}

main() {
  # Disallow raw host-root execution; debos must run in a fakemachine VM.
  if [[ "${EUID}" -eq 0 ]]; then
    echo "Error: Do not run ${0} as root or under sudo; debos must run in an isolated fakemachine VM." >&2
    exit 1
  fi

  # Ensure correct number of args given.
  if [[ $# -lt 2 ]]; then
    usage
  fi

  local output_dir_arg="${1}"
  local arch_arg="${2}"
  local arch=""

  if [[ -z "${output_dir_arg}" ]]; then
    echo "Error: output directory must not be empty." >&2
    exit 1
  fi

  # Target architecture.
  case "${arch_arg}" in
    arm64)
      arch="arm64"
      ;;
    x86|x64)
      arch="amd64"
      ;;
    *)
      usage
      ;;
  esac

  local sideload_kernel=""
  local sideload_kernel_sha256=""
  local sideload_kernel_suite="bookworm"
  local kernel_set=false
  local sha256_set=false
  local suite_set=false

  shift 2
  while [[ $# -gt 0 ]]; do
    case "${1}" in
      --disable-fakemachine)
        echo "Error: --disable-fakemachine is disallowed; debos must run in an isolated fakemachine VM." >&2
        exit 1
        ;;
      --sideload-kernel)
        if [[ $# -lt 2 ]]; then
          echo "Error: --sideload-kernel requires a URL argument." >&2
          exit 1
        fi
        sideload_kernel="${2}"
        kernel_set=true
        shift 2
        ;;
      --sideload-kernel-sha256)
        if [[ $# -lt 2 ]]; then
          echo "Error: --sideload-kernel-sha256 requires a SHA-256 hex digest argument." >&2
          exit 1
        fi
        sideload_kernel_sha256="${2}"
        sha256_set=true
        shift 2
        ;;
      --sideload-kernel-suite)
        if [[ $# -lt 2 ]]; then
          echo "Error: --sideload-kernel-suite requires a suite name argument." >&2
          exit 1
        fi
        sideload_kernel_suite="${2}"
        suite_set=true
        shift 2
        ;;
      *)
        usage
        ;;
    esac
  done

  if [[ "${kernel_set}" == true && -z "${sideload_kernel}" ]]; then
    echo "Error: --sideload-kernel must not be empty." >&2
    exit 1
  fi
  if [[ "${sha256_set}" == true && -z "${sideload_kernel_sha256}" ]]; then
    echo "Error: --sideload-kernel-sha256 must not be empty." >&2
    exit 1
  fi
  if [[ "${suite_set}" == true && -z "${sideload_kernel_suite}" ]]; then
    echo "Error: --sideload-kernel-suite must not be empty." >&2
    exit 1
  fi
  if [[ "${kernel_set}" == true && "${sha256_set}" == false ]]; then
    echo "Error: --sideload-kernel requires --sideload-kernel-sha256." >&2
    exit 1
  fi
  if [[ "${kernel_set}" == false && "${sha256_set}" == true ]]; then
    echo "Error: --sideload-kernel-sha256 requires --sideload-kernel." >&2
    exit 1
  fi
  if [[ "${kernel_set}" == false && "${suite_set}" == true ]]; then
    echo "Error: --sideload-kernel-suite requires --sideload-kernel." >&2
    exit 1
  fi

  if [[ -n "${sideload_kernel}" ]]; then
    validate_single_line "--sideload-kernel" "${sideload_kernel}"
    validate_single_line "--sideload-kernel-sha256" "${sideload_kernel_sha256}"
    validate_single_line "--sideload-kernel-suite" "${sideload_kernel_suite}"

    if [[ "${sideload_kernel}" == *".."* ]]; then
      echo "Error: --sideload-kernel URL must not contain '..': ${sideload_kernel}" >&2
      exit 1
    fi
    if [[ ! "${sideload_kernel}" =~ ${SNAPSHOT_KERNEL_URL_REGEX} ]]; then
      echo "Error: --sideload-kernel must be a pinned snapshot.debian.org linux-image .deb URL." >&2
      exit 1
    fi
    if [[ "${sideload_kernel}" != *"_${arch}.deb" ]]; then
      echo "Error: --sideload-kernel URL architecture does not match target arch (${arch})." >&2
      exit 1
    fi
    if [[ ! "${sideload_kernel_sha256}" =~ ${SHA256_REGEX} ]]; then
      echo "Error: --sideload-kernel-sha256 must be a 64-character hex digest." >&2
      exit 1
    fi
    sideload_kernel_sha256="${sideload_kernel_sha256,,}"
    if [[ ! "${sideload_kernel_suite}" =~ ${SUITE_REGEX} ]]; then
      echo "Error: --sideload-kernel-suite must be a valid Debian suite name." >&2
      exit 1
    fi
  fi

  # Ensure dependencies exist.
  check_dep debos
  check_dep zerofree
  check_dep qemu-img qemu-utils
  check_dep fstrim util-linux

  # Create output directory.
  local output_dir
  output_dir="$(realpath -m -- "${output_dir_arg}")"
  mkdir -p -- "${output_dir}"

  # Create a temporary working directory.
  local working_dir
  working_dir="$(mktemp -d)"
  working_dir="$(realpath -- "${working_dir}")"
  echo "Working in ${working_dir}. Directory will be preserved on failure."

  # Get script's directory.
  local script_dir
  script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

  local debos_args=("-v" "--artifactdir=${working_dir}" "-t" "arch:${arch}")
  if [[ -n "${sideload_kernel}" ]]; then
    debos_args+=(
      "-t" "kernel:${sideload_kernel}"
      "-t" "kernel_sha256:${sideload_kernel_sha256}"
      "-t" "kernel_suite:${sideload_kernel_suite}"
    )
  fi

  # Create the image inside a fakemachine VM (never with --disable-fakemachine
  # or host sudo).
  #
  # We change the working directory to ${working_dir} because debos
  # unhelpfully writes files to its current working directory.
  echo "Starting image creation VM..."
  pushd -- "${working_dir}" > /dev/null
  debos "${debos_args[@]}" "${script_dir}/debos/debos.yaml"
  popd > /dev/null

  # Move files to the output directory.
  for file in vmlinuz initrd.img rootfs.qcow2; do
    mv --force -- "${working_dir}/${file}" "${output_dir}/${file}"
  done

  # Remove working directory.
  rm -rf -- "${working_dir}"
}

main "$@"
