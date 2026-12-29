#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)"
COMMON_SCRIPT="${SCRIPT_DIR}/../../lib/zero_function/run_zero_test_common.sh"
BASE_PKG="//src/tests/end_to_end/usb/stress/zero_function"

declare -A TEST_TARGETS=(
    ["zero_function_stress_test"]="${BASE_PKG}:zero_function_stress_test"
    ["zero_function_interrupt_stress_test"]="${BASE_PKG}:zero_function_interrupt_stress_test"
)

TEST_NAME="zero_function_stress_test"
PASSTHROUGH_ARGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --test-target)
            TEST_NAME="${2:-}"
            shift $(($# >= 2 ? 2 : 1))
            ;;
        --test-target=*)
            TEST_NAME="${1#*=}"
            shift
            ;;
        -h|--help)
            "${COMMON_SCRIPT}" --caller "$0" --is-stress --help
            cat <<WRAPPER_USAGE_EOF

Stress Target Options:
  --test-target <name>         Stress target to run (default: zero_function_stress_test).
                               Available: zero_function_stress_test,
                                          zero_function_interrupt_stress_test

Interrupt Stress Example:
  $0 --test-target zero_function_interrupt_stress_test -s /tmp/fuchsia_serial.sock -d 30
WRAPPER_USAGE_EOF
            exit 0
            ;;
        --)
            PASSTHROUGH_ARGS+=("$@")
            break
            ;;
        *)
            PASSTHROUGH_ARGS+=("$1")
            shift
            ;;
    esac
done

if [[ -z "${TEST_NAME}" || -z "${TEST_TARGETS[${TEST_NAME}]+_}" ]]; then
    echo "[!] ERROR: Unknown --test-target '${TEST_NAME}'. Available tests: ${!TEST_TARGETS[*]}" >&2
    exit 1
fi

EXTRA_COMMON_ARGS=()
if [[ "${TEST_NAME}" == "zero_function_interrupt_stress_test" ]]; then
    EXTRA_COMMON_ARGS+=(--no-usbtest)
fi

exec "${COMMON_SCRIPT}" \
    --caller "$0" \
    --test-name "${TEST_NAME}" \
    --test-target "${TEST_TARGETS[${TEST_NAME}]}" \
    --is-stress \
    "${EXTRA_COMMON_ARGS[@]}" \
    "${PASSTHROUGH_ARGS[@]}"
