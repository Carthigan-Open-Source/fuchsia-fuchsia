#!/bin/bash
# Copyright 2020 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

## usage: fx binutils [tool name]
##
##    -h|--help     Shows this help and lists all available llvm tools

set -euo pipefail

fx-error() {
  echo >&2 "ERROR: $*"
}

print-help() {
  sed -n -e 's/^## //p' -e 's/^##$//p' "$0"
}

if [[ -z "${FX_RUNTIME_TOOLS_DIR:-}" || ! -d "${FX_RUNTIME_TOOLS_DIR}" ]]; then
  fx-error "Missing bundled LLVM binutils runtime tools in FX_RUNTIME_TOOLS_DIR."
  exit 1
fi

readonly clang_prefix="${FX_RUNTIME_TOOLS_DIR}/llvm-"

if [[ $# -lt 1 ]]; then
  print-help
  exit 1
fi

if [[ "$1" == "-h" || "$1" == "--help" ]]; then
  print-help
  echo -e "\nThe list of LLVM tools accessible is:"

  shopt -s nullglob
  for f in "${clang_prefix}"*; do
    if [[ -x "$f" ]]; then
      t="$(basename "$f")"
      echo "   ${t#llvm-}"
    fi
  done
  shopt -u nullglob
  exit 0
fi

readonly tool="${1}"
shift

if [[ -z "${tool}" || "${tool}" == */* ]]; then
  fx-error "Prebuilt binutils tool doesn't exist or is not executable: '${clang_prefix}${tool}'"
  exit 1
fi

readonly tool_path="${clang_prefix}${tool}"

if [[ ! -x "${tool_path}" ]]; then
  fx-error "Prebuilt binutils tool doesn't exist or is not executable: '${tool_path}'"
  exit 1
fi

exec "${tool_path}" "$@"
