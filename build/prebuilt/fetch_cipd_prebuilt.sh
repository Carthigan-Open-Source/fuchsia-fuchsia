#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Helper script for the `cipd_prebuilt()` GN template.
#
# Fetches one or more on-demand CIPD prebuilt paths via `jiri fetch-package`
# and stages them into `${cipd_prebuilt_root}/prebuilt/...`.
#
# Usage:
#   fetch_cipd_prebuilt.sh <jiri_bin> <checkout_root> <gen_root> <jiri_package_path>...

set -euo pipefail

if [[ $# -lt 4 ]]; then
  echo "Usage: $0 <jiri_bin> <checkout_root> <gen_root> <jiri_package_path>..." >&2
  exit 1
fi

readonly jiri_bin="$1"
readonly checkout_root="$2"
readonly gen_root="$3"
shift 3

mkdir -p "$gen_root"
unset CDPATH
jiri_dir="$(cd -- "$(dirname -- "$jiri_bin")" && pwd)"
jiri_bin_abs="${jiri_dir}/$(basename -- "$jiri_bin")"
gen_root_abs="$(cd -- "$gen_root" && pwd)"
stage_dir="$(mktemp -d "${gen_root_abs}/.cipd_stage.XXXXXX")"
readonly jiri_bin_abs gen_root_abs stage_dir

make_dirs_writable() {
  # Only chmod real directories (`-exec ... \;` updates each parent before
  # descending so 0000/0400/0555 directories can be traversed and unlinked)
  # without mutating hardlinked regular file modes or following symlinks.
  find "$1" -type d ! -perm -0700 -exec chmod u+rwx {} \; 2>/dev/null || true
}

cleanup() {
  trap '' INT TERM
  if [[ -d "$stage_dir" ]]; then
    make_dirs_writable "$stage_dir"
    rm -rf "$stage_dir"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

has_in_source_prebuilt() {
  local path="$1"
  if [[ ! -e "$path" ]]; then
    return 1
  fi
  if [[ -d "$path" ]]; then
    # Treat empty or `.jiri_cache_hash`-only leftover directories (e.g. from
    # uninstalled or optional packages) as missing so we fall back to `jiri`.
    local first_entry
    first_entry="$(find -H "$path" -mindepth 1 -maxdepth 1 ! -name '.jiri_cache_hash' -print -quit 2>/dev/null || true)"
    if [[ -n "$first_entry" ]]; then
      return 0
    fi
    return 1
  fi
  return 0
}

# 1. Stage paths already present under `${checkout_root}/prebuilt/` directly
#    without invoking `jiri`; fetch only missing paths into `${stage_dir}`.
paths_to_fetch=()
for rel_path in "$@"; do
  if ! has_in_source_prebuilt "${checkout_root}/${rel_path}"; then
    paths_to_fetch+=("$rel_path")
  fi
done

if [[ ${#paths_to_fetch[@]} -gt 0 ]]; then
  (
    cd -- "$checkout_root"
    "$jiri_bin_abs" fetch-package -output-dir "$stage_dir" "${paths_to_fetch[@]}"
  )
fi

# 2. Materialize each path under `gen_root` as a copy with a fresh mtime.
#
# Note: We intentionally copy (`cp -RfL`, without `-p`/`-a`) rather than
# creating a symlink or hardlink into the source tree:
# - Ninja uses `stat()` (which follows symlinks) to verify that an action's
#   outputs are newer than its inputs (`.jiri_root/update_history/latest`,
#   `prebuilt/tools/jiri/jiri`, and this script). Because un-rolled CIPD files
#   can carry older timestamps than the latest Jiri snapshot or script checkout,
#   a symlink or hardlink would appear stale to Ninja on every build.
# - Removing the read-only staging copy after `cp` preserves fresh file mtimes
#   without mutating any shared directory mid-build (see
#   //docs/development/build/ninja_no_op.md).
for rel_path in "$@"; do
  if has_in_source_prebuilt "${checkout_root}/${rel_path}"; then
    src_path="${checkout_root}/${rel_path}"
  else
    src_path="${stage_dir}/${rel_path}"
    if [[ ! -e "$src_path" ]]; then
      echo "Error: '$src_path' does not exist after running '$jiri_bin fetch-package -output-dir $stage_dir $rel_path'" >&2
      exit 1
    fi
  fi
  output_path="${gen_root}/${rel_path}"

  mkdir -p "$(dirname -- "$output_path")"
  copy_path="${stage_dir}/.materialized"
  cp -RfL "$src_path" "$copy_path"
  if [[ -d "$copy_path" ]]; then
    make_dirs_writable "$copy_path"
    find "$copy_path" -name '.jiri_cache_hash' -delete
  fi
  if [[ -d "$output_path" && ! -L "$output_path" ]]; then
    make_dirs_writable "$output_path"
  fi
  rm -rf "$output_path"
  mv "$copy_path" "$output_path"
done
