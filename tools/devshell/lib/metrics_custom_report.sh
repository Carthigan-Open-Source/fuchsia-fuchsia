# Copyright 2019 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Report events to the metrics collector from non-shell subcommands.
# How to use it:
#   - if the caller subcommand is Bash, use `_fx-metrics-run track-custom-event`
#     or source lib/metrics.sh
#   - if the caller subcommand is in any other language, fork a process
#     and execute:
#       bash ${FUCHSIA_DIR}/tools/devshell/lib/metrics_custom_report.sh SUBCOMMAND ACTION [LABEL]
#
#  Custom events will be reported to Google Analytics, if metrics are enabled, as:
#      event category="fx_custom_SUBCOMMAND"
#      event_action="ACTION"
#      event label="LABEL"
#
# This command respects the user's opt-in/out set by fx metrics.
#
# WARNING: This is not supposed to be directly executed by users.
set -e

source "$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"/vars.sh || exit $?
if fx-build-dir-if-present; then
  fx-config-read
fi

if [[ $# -lt 2 ]]; then
  exit 1
fi

_m_rc=0
_fx-metrics-run track-custom-event \
  --fuchsia-dir="${FUCHSIA_DIR}" \
  --subcommand="$1" \
  --action="$2" \
  -- "${@:3}" </dev/null >/dev/null 2>&1 || _m_rc=$?
if [[ ${_m_rc} -eq 127 ]]; then
  exit 0
fi
exit "${_m_rc}"
