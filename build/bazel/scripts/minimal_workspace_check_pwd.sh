#!/bin/sh
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Checks that a recorded remote working directory matches an expected
# `remote_exec_root` pattern (a fixed POSIX path like `/b/f/w` or `/`, or a
# fixed-depth single-segment glob like `/tmp/buildbox-*`).

set -eu

if [ "$#" -ne 2 ]; then
  printf 'usage: %s <pattern_file> <actual_pwd_file>\n' "$0" >&2
  exit 2
fi

pattern_file="$1"
actual_file="$2"

pat=$(cat "$pattern_file")
actual=$(cat "$actual_file")

# Because POSIX shell `case` wildcards (`*`) also match `/`, compare slash
# counts first so pattern matching stays confined to the expected directory
# depth (e.g., preventing `/tmp/buildbox-*` from matching deeper paths or
# `/*` from matching `/b/f/w` or `/`).
actual_slashes=$(printf '%s' "$actual" | tr -cd '/' | wc -c)
pat_slashes=$(printf '%s' "$pat" | tr -cd '/' | wc -c)

if [ "$actual_slashes" -eq "$pat_slashes" ]; then
  if [ "$pat" = "/" ] || [ "$actual" != "/" ]; then
    # shellcheck disable=SC2254
    case "$actual" in
      $pat) exit 0 ;;
    esac
  fi
fi

printf 'expected pattern: %s\nactual pwd: %s\n' "$pat" "$actual" >&2
exit 1
