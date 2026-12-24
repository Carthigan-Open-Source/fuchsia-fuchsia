#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Runs the USB/ADB end-to-end test suites against a device on your desk, or
# remotely on infra hardware via `fx test-remote` (--test-remote / -b BUILDER).
#
# See //src/tests/end_to_end/usb/ for the tests themselves.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=src/tests/end_to_end/usb/lib/desk_test_common.sh
source "${SCRIPT_DIR}/lib/desk_test_common.sh"

cd "${FUCHSIA_DIR}"

# ---------------------------------------------------------------------------
# Test inventory.
#
# Device-facing end-to-end targets (python_mobly_test and python_perf_test)
# under //src/tests/end_to_end/usb. Keep them in sync with the BUILD.gn files
# there.
#
# Deliberately excluded: lib/testusb:testusb_test and
# lib/zero_function:zero_function_lib_test. Those are python_host_test
# library unit tests that need no device; run them with `fx test --host`.
#
# In --test-remote mode, preset arrays are filtered against the selected
# builder's tests.json because infra splits tests across stable, postsubmit,
# and staging builders. Long-running soak suites (usb_soak_test*) are opt-in
# via --test.
# ---------------------------------------------------------------------------

# //src/tests/end_to_end/usb/functional/...
FUNCTIONAL_TESTS=(
  usb_enumeration_test
  usb_fastboot_e2e_test
  usb_config_switch_test
  zero_function_test
  scatter_gather_test
)

# //src/tests/end_to_end/usb/stress/...
# Excludes PHYSICAL_TESTS below (need a hardware USB power hub at desk) and
# ADB_RESTART_STRESS_TESTS (included under --adb).
USB_STRESS_TESTS=(
  usb_virtual_disconnect_test
  usb_reset_test
  cdc_stress_test
  usb_fastboot_loop_test
  zero_function_stress_test
  zero_function_interrupt_stress_test
)

ADB_STRESS_TESTS=(
  adb_root_unroot_stress_test
  adb_fastboot_stress_test
  adb_random_stress_test
)

ADB_RESTART_STRESS_TESTS=(
  adb_server_restart_stress_test
  adbd_restart_stress_test
)

STRESS_TESTS=(
  "${USB_STRESS_TESTS[@]:0:4}"
  "${ADB_STRESS_TESTS[@]}"
  "${USB_STRESS_TESTS[@]:4}"
)

# Requires a hardware USB power hub at desk (no extra setup on infra).
PHYSICAL_TESTS=(
  usb_disconnect_test
  usb_mdns_hotplug_test
  usb_disconnect_traffic_test
)

# Use the host-side virtual USB hub, which needs host udev rules at desk.
VIRTUAL_HUB_TESTS=(
  usb_virtual_disconnect_test
  usb_virtual_disconnect_stress_test
  usb_reset_test
  usb_reset_stress_test
)

# //src/tests/end_to_end/usb/performance/...
USB_PERFORMANCE_TESTS=(
  zero_function_throughput_test
  zero_function_throughput_large_test
)

ADB_PERFORMANCE_TESTS=(
  adb_throughput_test
  adb_throughput_large_test
)

PERFORMANCE_TESTS=(
  "${ADB_PERFORMANCE_TESTS[@]}"
  "${USB_PERFORMANCE_TESTS[@]}"
)

# Additional Honeydew functional suites used by --test-remote.
# Honeydew entries are Bazel python_mobly_test() labels, qualified with
# `functional_tests:` so that `fx test-remote`'s substring matching does not
# pull in unit tests. Substring matching still pulls in variants whose names
# extend these ones: `usb_test` and `usb_power_hub_test` also select their
# `_using_cable_breaker` variants.
REMOTE_USB_TESTS=(
  "${FUNCTIONAL_TESTS[@]}"
  "${USB_STRESS_TESTS[@]}"
  "${PHYSICAL_TESTS[@]}"
  # Requires `core/battery_manager`; filtered by builder tests.json in
  # --test-remote (kept out of local PHYSICAL_TESTS so batteryless and
  # minimal.* desk runs are unaffected; opt-in at desk via
  # --test usb_disconnect_battery_test).
  usb_disconnect_battery_test
  functional_tests:fastboot_test
  functional_tests:fastboot_using_serial_test
  functional_tests:usb_test
  functional_tests:usb_power_hub_test
)

REMOTE_ADB_TESTS=(
  functional_tests:adb_test
  "${ADB_STRESS_TESTS[@]}"
  "${ADB_RESTART_STRESS_TESTS[@]}"
  functional_tests:android_device_test
)

function show_help() {
  cat <<'EOF'
Usage:
  run_all_usb_tests_at_desk.sh [options] [-- <extra fx test args>]
  run_all_usb_tests_at_desk.sh --test-remote -b BUILDER [options] [-- <extra fx test-remote args>]

Test selection:
      --usb                  USB suite (functional + USB stress; in --test-remote
                             mode also includes physical disconnect, infra variants,
                             and Honeydew USB/fastboot/power-hub functional suites)
      --adb                  ADB suite (ADB stress + restart stress; in
                             --test-remote mode also includes Honeydew ADB and
                             AndroidDevice functional suites)
  -f, --functional           Functional tests
  -s, --stress               Stress tests (excluding physical disconnect)
      --physical-disconnect  Physical USB disconnect tests (need power hub at desk)
  -p, --performance          Performance/throughput tests (scoped to --usb / --adb
                             when combined with a single domain)
  -a, --all                  Everything above, including physical disconnect and
                             performance
      --test NAME            Run a specific test by name (repeatable; forwarded
                             verbatim in --test-remote mode)

Single-test shorthands:
      --virtual-disconnect   Same as --test usb_virtual_disconnect_test
      --adb-perf             Same as --test adb_throughput_test
      --zero-perf            Same as --test zero_function_throughput_test

At-desk options:
  -t, --device NAME          Target device nodename (runs `fx -t NAME test`)

Remote options (`fx test-remote`):
      --test-remote          Run selected suites on infra via `fx test-remote`
  -b, --builder NAME         LUCI builder (implies --test-remote; defaults to
                             $FUCHSIA_USB_REMOTE_BUILDER; see
                             `fx test-remote --list-builders`)
  -d, --device-type TYPE     Optional Swarming device type filter for
                             `fx test-remote --device TYPE`
                             (defaults to $FUCHSIA_USB_REMOTE_DEVICE)
  -m, --multiply N           Multiply factor for --test-remote (default: 1; use
                             5+ for flaky-prone paths, 10+ when editing E2E tests)
  -B, --build-dir DIR        Build directory for --test-remote (default: out/test_remote)
      --skip-set             Reuse existing <build-dir>/tests.json instead of
                             running `fx test-remote --only-set`
  -y, --yes                  Non-interactive; forward --auto-confirm to `fx test-remote`

Other options:
  -l, --list                 List known tests (combine with --test-remote for
                             remote presets)
  -n, --dry-run              Resolve and check tests, but do not run them
  -h, --help                 Show this message

Anything after `--` is forwarded verbatim to `fx test` (desk) or
`fx test-remote` (remote), for example:
  run_all_usb_tests_at_desk.sh -f -- --test-filter SomeCase
  run_all_usb_tests_at_desk.sh --test-remote -b <builder> --test functional_tests:adb_test -- --bot-id <bot>

Default when no selection flag is given:
  At desk:       Functional + stress tests (excluding physical disconnect and
                 performance).
  --test-remote: USB + ADB suites (excluding performance).

Note on --physical-disconnect (at desk):
  Requires a hardware USB power hub. The default setup uses 'dmc' (a
  Fuchsia infra tool) which abstracts the power hub hardware, typically a
  Cambrionix in infra labs. For local runs with different hardware you must
  configure 'auxiliary_devices.usb_power_hub' ('hardware' and 'implementation') in Mobly.

Note on --test-remote:
  * Availability: needs `fx test-remote`, which not every checkout provides
    (check with `fx test-remote --help`).
  * Results: `fx test-remote` prints the LUCI build URL and exits immediately
    after scheduling. Check the build URL to confirm tests pass before recording
    it on the commit message's `Test:` line.
  * Builder tiers: preset flags automatically filter against the selected
    builder's tests.json and report any tests skipped because they live on a
    different builder tier.
EOF
}

function list_tests() {
  if [[ "${TEST_REMOTE}" == true ]]; then
    echo "Remote USB (--test-remote --usb):"
    printf '  %s\n' "${REMOTE_USB_TESTS[@]}"
    echo "Remote ADB (--test-remote --adb):"
    printf '  %s\n' "${REMOTE_ADB_TESTS[@]}"
    echo "Functional (--test-remote -f):"
    printf '  %s\n' "${FUNCTIONAL_TESTS[@]}"
    echo "Stress (--test-remote -s):"
    printf '  %s\n' "${STRESS_TESTS[@]}"
    echo "Physical disconnect (--test-remote --physical-disconnect):"
    printf '  %s\n' "${PHYSICAL_TESTS[@]}"
    echo "USB Performance (--test-remote --usb -p):"
    printf '  %s\n' "${USB_PERFORMANCE_TESTS[@]}"
    echo "ADB Performance (--test-remote --adb -p):"
    printf '  %s\n' "${ADB_PERFORMANCE_TESTS[@]}"
  else
    echo "Functional (-f):"
    printf '  %s\n' "${FUNCTIONAL_TESTS[@]}"
    echo "Stress (-s):"
    printf '  %s\n' "${STRESS_TESTS[@]}"
    echo "USB (--usb):"
    printf '  %s\n' "${FUNCTIONAL_TESTS[@]}" "${USB_STRESS_TESTS[@]}"
    echo "ADB (--adb, includes restart stress):"
    printf '  %s\n' "${ADB_STRESS_TESTS[@]}" "${ADB_RESTART_STRESS_TESTS[@]}"
    echo "Physical disconnect (--physical-disconnect, needs USB power hub):"
    printf '  %s\n' "${PHYSICAL_TESTS[@]}"
    echo "Performance (-p):"
    printf '  %s\n' "${PERFORMANCE_TESTS[@]}"
  fi
}

# Appends a value to an array variable by name only if not already present.
function append_unique() {
  local array_name="$1"
  local value="$2"
  local -n target_array="${array_name}"
  local existing
  for existing in "${target_array[@]+"${target_array[@]}"}"; do
    if [[ "${existing}" == "${value}" ]]; then
      return 0
    fi
  done
  target_array+=("${value}")
}

function select_python_bin() {
  local candidate
  for candidate in \
    "${FUCHSIA_DIR}/scripts/fuchsia-vendored-python" \
    fuchsia-vendored-python \
    python3; do
    if command -v "${candidate}" >/dev/null 2>&1 && \
       "${candidate}" -c '' >/dev/null 2>&1; then
      printf '%s\n' "${candidate}"
      return 0
    fi
  done
  echo "ERROR: could not find a working python3 interpreter." >&2
  return 1
}

# Filters preset test selectors against <build_dir>/tests.json using the same
# normalized substring and device-type matching rules as `fx test-remote`.
# Outputs one tab-separated line per selector: "MATCH\t<name>" or "SKIP\t<name>".
function filter_presets_against_tests_json() {
  local tests_json="$1"
  local device_filter="$2"
  local build_dir="$3"
  shift 3

  local python_bin
  python_bin="$(select_python_bin)"

  "${python_bin}" - "${tests_json}" "${device_filter}" "${build_dir}" "$@" <<'PYEOF'
import json
import sys

tests_json_path = sys.argv[1]
device_filter = sys.argv[2].lower()
build_dir = sys.argv[3]
selectors = sys.argv[4:]

try:
    with open(tests_json_path, encoding="utf-8") as f:
        specs = json.load(f)
except json.JSONDecodeError as exc:
    print(
        f"ERROR: failed to parse {tests_json_path} ({exc}). "
        f"Run `fx --dir {build_dir} gen` or rerun without --skip-set.",
        file=sys.stderr,
    )
    sys.exit(1)

if not isinstance(specs, list):
    print(
        f"ERROR: {tests_json_path} must contain a JSON array. "
        f"Run `fx --dir {build_dir} gen` or rerun without --skip-set.",
        file=sys.stderr,
    )
    sys.exit(1)


def norm(s: str) -> str:
    return s.replace("-", "_")


def spec_matches_device(entry: dict) -> bool:
    envs = entry.get("environments") or []
    if not envs:
        return False
    if not device_filter:
        return True
    for env in envs:
        dims = env.get("dimensions") or {}
        dev = dims.get("device_type") or ""
        if dev and device_filter in dev.lower():
            return True
    return False


eligible = []
for entry in specs:
    if not spec_matches_device(entry):
        continue
    test_obj = entry.get("test") or {}
    eligible.append(
        (norm(test_obj.get("name", "")), norm(test_obj.get("label", "")))
    )

for sel in selectors:
    nsel = norm(sel)
    if any(nsel in name or nsel in label for name, label in eligible):
        print(f"MATCH\t{sel}")
    else:
        print(f"SKIP\t{sel}")
PYEOF
}

TEST_REMOTE=false
RUN_USB=false
RUN_ADB=false
RUN_FUNCTIONAL=false
RUN_STRESS=false
RUN_PHYSICAL=false
RUN_PERFORMANCE=false
RUN_ALL=false
EXPLICIT_SELECTION=false
LIST_TESTS=false
DRY_RUN=false

DEVICE=""
BUILDER="${FUCHSIA_USB_REMOTE_BUILDER:-}"
REMOTE_DEVICE_TYPE="${FUCHSIA_USB_REMOTE_DEVICE:-}"
REMOTE_DEVICE_TYPE_SET=false
MULTIPLY=1
MULTIPLY_SET=false
BUILD_DIR="out/test_remote"
BUILD_DIR_SET=false
SKIP_SET=false
AUTO_CONFIRM=false

EXPLICIT_TESTS=()
EXTRA_FX_ARGS=()

while [[ $# -gt 0 ]]; do
  case $1 in
    --test-remote)
      TEST_REMOTE=true
      shift
      ;;
    -b|--builder)
      usb_desk_require_value "$1" "$#" "${2-}"
      TEST_REMOTE=true
      BUILDER="$2"
      shift 2
      ;;
    -d|--device-type)
      usb_desk_require_value "$1" "$#" "${2-}"
      REMOTE_DEVICE_TYPE="$2"
      REMOTE_DEVICE_TYPE_SET=true
      shift 2
      ;;
    -m|--multiply)
      usb_desk_require_value "$1" "$#" "${2-}"
      if ! [[ "$2" =~ ^[1-9][0-9]*$ ]]; then
        echo "ERROR: --multiply needs a positive integer, got '$2'" >&2
        exit 1
      fi
      MULTIPLY="$2"
      MULTIPLY_SET=true
      shift 2
      ;;
    -B|--build-dir)
      usb_desk_require_value "$1" "$#" "${2-}"
      BUILD_DIR="$2"
      BUILD_DIR_SET=true
      shift 2
      ;;
    --skip-set)
      SKIP_SET=true
      shift
      ;;
    -y|--yes)
      AUTO_CONFIRM=true
      shift
      ;;
    -a|--all)
      RUN_ALL=true
      RUN_FUNCTIONAL=true
      RUN_STRESS=true
      RUN_PHYSICAL=true
      RUN_PERFORMANCE=true
      RUN_USB=true
      RUN_ADB=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    --usb)
      RUN_USB=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    --adb)
      RUN_ADB=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    -f|--functional)
      RUN_FUNCTIONAL=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    -s|--stress)
      RUN_STRESS=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    --virtual-disconnect)
      EXPLICIT_TESTS+=("usb_virtual_disconnect_test")
      EXPLICIT_SELECTION=true
      shift
      ;;
    --physical-disconnect)
      RUN_PHYSICAL=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    -p|--performance)
      RUN_PERFORMANCE=true
      EXPLICIT_SELECTION=true
      shift
      ;;
    --adb-perf)
      EXPLICIT_TESTS+=("adb_throughput_test")
      EXPLICIT_SELECTION=true
      shift
      ;;
    --zero-perf)
      EXPLICIT_TESTS+=("zero_function_throughput_test")
      EXPLICIT_SELECTION=true
      shift
      ;;
    --cdc-perf)
      # Guard rather than "unknown option": earlier unlanded copies of this
      # script offered --cdc-perf, so point those users somewhere useful.
      echo "ERROR: --cdc-perf is not supported." >&2
      echo "  It referred to 'cdc_ethernet_throughput_test', which does" >&2
      echo "  not exist in the tree. CDC coverage lives in cdc_stress_test" >&2
      echo "  (-s); the throughput benchmarks are adb_throughput_test and" >&2
      echo "  adb_throughput_large_test (-p)." >&2
      exit 1
      ;;
    --test)
      usb_desk_require_value "$1" "$#" "${2-}"
      EXPLICIT_TESTS+=("$2")
      EXPLICIT_SELECTION=true
      shift 2
      ;;
    -t|--device)
      usb_desk_require_value "$1" "$#" "${2-}"
      DEVICE="$2"
      shift 2
      ;;
    -l|--list)
      LIST_TESTS=true
      shift
      ;;
    -n|--dry-run)
      DRY_RUN=true
      shift
      ;;
    -h|--help)
      show_help
      exit 0
      ;;
    --)
      shift
      EXTRA_FX_ARGS=("$@")
      break
      ;;
    *)
      echo "Unknown option: $1" >&2
      show_help >&2
      exit 1
      ;;
  esac
done

if [[ "${LIST_TESTS}" == true ]]; then
  list_tests
  exit 0
fi

if [[ "${TEST_REMOTE}" == false ]]; then
  if [[ "${REMOTE_DEVICE_TYPE_SET}" == true || "${MULTIPLY_SET}" == true || \
        "${BUILD_DIR_SET}" == true || "${SKIP_SET}" == true || \
        "${AUTO_CONFIRM}" == true ]]; then
    echo "ERROR: --device-type, --multiply, --build-dir, --skip-set, and --yes require --test-remote (or -b/--builder)." >&2
    exit 1
  fi
else
  if [[ -n "${DEVICE}" ]]; then
    echo "ERROR: -t/--device selects a desk target nodename and cannot be used with --test-remote." >&2
    echo "Use -d/--device-type to filter Swarming device types in --test-remote mode." >&2
    exit 1
  fi
  # `fx test-remote` is not present in every checkout; resolve it via fx's own
  # locator so script, contrib, vendor, .fx, and registry paths are all covered.
  python_bin="$(select_python_bin)"
  locator_status=0
  "${python_bin}" "${FUCHSIA_DIR}/tools/devshell/fx_cli/locator.py" \
    --fuchsia-dir "${FUCHSIA_DIR}" resolve test-remote >/dev/null || locator_status=$?
  if [[ "${locator_status}" -eq 1 ]]; then
    echo "ERROR: --test-remote needs \`fx test-remote\`, which this checkout does not provide." >&2
    echo "Run the tests at desk instead (omit --test-remote and -b)." >&2
    exit 1
  elif [[ "${locator_status}" -ne 0 ]]; then
    echo "ERROR: failed to resolve \`fx test-remote\` (locator exited with status ${locator_status})." >&2
    exit "${locator_status}"
  fi
  if [[ -z "${BUILDER}" ]]; then
    echo "ERROR: --builder (or FUCHSIA_USB_REMOTE_BUILDER) is required with --test-remote." >&2
    echo "Run \`fx test-remote --list-builders\` to find a matching builder." >&2
    exit 1
  fi
fi

if [[ "${EXPLICIT_SELECTION}" == false ]]; then
  if [[ "${TEST_REMOTE}" == true ]]; then
    RUN_USB=true
    RUN_ADB=true
  else
    RUN_FUNCTIONAL=true
    RUN_STRESS=true
  fi
fi

PRESET_TESTS=()
if [[ "${TEST_REMOTE}" == true ]]; then
  if [[ "${RUN_USB}" == true ]]; then
    PRESET_TESTS+=("${REMOTE_USB_TESTS[@]}")
  fi
  if [[ "${RUN_ADB}" == true ]]; then
    PRESET_TESTS+=("${REMOTE_ADB_TESTS[@]}")
  fi
  if [[ "${RUN_FUNCTIONAL}" == true && "${RUN_ALL}" == false ]]; then
    PRESET_TESTS+=("${FUNCTIONAL_TESTS[@]}")
  fi
  if [[ "${RUN_STRESS}" == true && "${RUN_ALL}" == false ]]; then
    PRESET_TESTS+=("${STRESS_TESTS[@]}")
  fi
  if [[ "${RUN_PHYSICAL}" == true && "${RUN_ALL}" == false ]]; then
    PRESET_TESTS+=("${PHYSICAL_TESTS[@]}")
  fi
else
  if [[ "${RUN_USB}" == true && "${RUN_ALL}" == false ]]; then
    PRESET_TESTS+=("${FUNCTIONAL_TESTS[@]}" "${USB_STRESS_TESTS[@]}")
  fi
  if [[ "${RUN_ADB}" == true ]]; then
    PRESET_TESTS+=("${ADB_STRESS_TESTS[@]}" "${ADB_RESTART_STRESS_TESTS[@]}")
  fi
  if [[ "${RUN_FUNCTIONAL}" == true ]]; then
    PRESET_TESTS+=("${FUNCTIONAL_TESTS[@]}")
  fi
  if [[ "${RUN_STRESS}" == true ]]; then
    PRESET_TESTS+=("${STRESS_TESTS[@]}")
  fi
  if [[ "${RUN_PHYSICAL}" == true ]]; then
    echo "WARNING: the physical disconnect tests need a USB power hub." >&2
    echo "         Uses 'dmc' by default (infra), or Mobly config locally." >&2
    PRESET_TESTS+=("${PHYSICAL_TESTS[@]}")
  fi
fi

if [[ "${RUN_PERFORMANCE}" == true ]]; then
  if [[ "${RUN_ALL}" == false && "${RUN_USB}" == true && "${RUN_ADB}" == false ]]; then
    PRESET_TESTS+=("${USB_PERFORMANCE_TESTS[@]}")
  elif [[ "${RUN_ALL}" == false && "${RUN_ADB}" == true && "${RUN_USB}" == false ]]; then
    PRESET_TESTS+=("${ADB_PERFORMANCE_TESTS[@]}")
  else
    PRESET_TESTS+=("${PERFORMANCE_TESTS[@]}")
  fi
fi

# De-duplicate preset tests while preserving order.
DEDUPED_PRESETS=()
for candidate in "${PRESET_TESTS[@]+"${PRESET_TESTS[@]}"}"; do
  append_unique DEDUPED_PRESETS "${candidate}"
done
PRESET_TESTS=("${DEDUPED_PRESETS[@]+"${DEDUPED_PRESETS[@]}"}")

if [[ "${TEST_REMOTE}" == false ]]; then
  TESTS_TO_RUN=("${PRESET_TESTS[@]+"${PRESET_TESTS[@]}"}")
  for candidate in "${EXPLICIT_TESTS[@]+"${EXPLICIT_TESTS[@]}"}"; do
    append_unique TESTS_TO_RUN "${candidate}"
  done

  if [[ ${#TESTS_TO_RUN[@]} -eq 0 ]]; then
    echo "No tests selected to run."
    exit 0
  fi

  usb_desk_verify_tests_in_build "${DEVICE}" "${TESTS_TO_RUN[@]}"

  if [[ "${DRY_RUN}" == true ]]; then
    echo "Dry run only; the following tests resolved successfully:"
    printf '  %s\n' "${TESTS_TO_RUN[@]}"
    exit 0
  fi

  # The virtual USB hub tests write the DUT's USB `authorized` attribute or its
  # usbfs device node without sudo, which needs the host udev rules installed by
  # udev.sh. It only prompts for sudo on first-time setup.
  for test_name in "${TESTS_TO_RUN[@]}"; do
    if [[ " ${VIRTUAL_HUB_TESTS[*]} " == *" ${test_name} "* ]]; then
      bash "${SCRIPT_DIR}/lib/disconnect/udev.sh"
      break
    fi
  done

  echo "Running tests: ${TESTS_TO_RUN[*]}"
  usb_desk_build_fx_test_cmd "${DEVICE}" "false" \
    "${TESTS_TO_RUN[@]}" ${EXTRA_FX_ARGS[@]+"${EXTRA_FX_ARGS[@]}"}
  exec "${USB_DESK_TEST_CMD[@]}"
fi

# ---------------------------------------------------------------------------
# Remote mode (`fx test-remote`).
# ---------------------------------------------------------------------------

if [[ "${BUILD_DIR}" == //* ]]; then
  BUILD_DIR="${BUILD_DIR#//}"
  if [[ -z "${BUILD_DIR}" || "${BUILD_DIR}" == /* ]]; then
    echo "ERROR: --build-dir must be a non-empty path (got '//${BUILD_DIR}')." >&2
    exit 1
  fi
fi
while [[ "${BUILD_DIR}" == */ && "${BUILD_DIR}" != "/" ]]; do
  BUILD_DIR="${BUILD_DIR%/}"
done
BUILD_DIR_PATH="${BUILD_DIR}"
if [[ "${BUILD_DIR_PATH}" != /* ]]; then
  BUILD_DIR_PATH="${FUCHSIA_DIR}/${BUILD_DIR_PATH}"
fi
TESTS_JSON="${BUILD_DIR_PATH}/tests.json"

SET_CMD=("${FX}" test-remote --builder "${BUILDER}" --build-dir "${BUILD_DIR}" --only-set)
if [[ "${AUTO_CONFIRM}" == true ]]; then
  SET_CMD+=(--auto-confirm)
fi

PREV_BUILD_DIR=""
restore_prev_build_dir() {
  if [[ -n "${PREV_BUILD_DIR}" && "${PREV_BUILD_DIR}" != "${BUILD_DIR_PATH}" ]]; then
    "${FX}" use "${PREV_BUILD_DIR}" >/dev/null 2>&1 || true
  fi
}

if [[ "${DRY_RUN}" == false && "${SKIP_SET}" == false ]]; then
  PREV_BUILD_DIR="$("${FX}" get-build-dir 2>/dev/null || true)"
  trap restore_prev_build_dir EXIT
fi

FINAL_SKIP_SET="${SKIP_SET}"
MATCHED_PRESETS=()
SKIPPED_PRESETS=()

if [[ ${#PRESET_TESTS[@]} -gt 0 ]]; then
  if [[ "${SKIP_SET}" == false ]]; then
    if [[ "${DRY_RUN}" == true ]]; then
      FINAL_SKIP_SET=true
      MATCHED_PRESETS=("${PRESET_TESTS[@]}")
    else
      echo "Configuring ${BUILD_DIR} for builder ${BUILDER} to discover available tests..."
      "${SET_CMD[@]}"
      FINAL_SKIP_SET=true
    fi
  fi

  if [[ "${DRY_RUN}" == false || "${SKIP_SET}" == true ]]; then
    if [[ ! -f "${TESTS_JSON}" ]]; then
      echo "ERROR: ${TESTS_JSON} not found. Rerun without --skip-set or run \`fx --dir ${BUILD_DIR} gen\`." >&2
      exit 1
    fi
    filtered_presets="$(filter_presets_against_tests_json "${TESTS_JSON}" "${REMOTE_DEVICE_TYPE}" "${BUILD_DIR}" "${PRESET_TESTS[@]}")"
    while IFS=$'\t' read -r status name; do
      [[ -n "${status}" ]] || continue
      if [[ "${status}" == "MATCH" ]]; then
        MATCHED_PRESETS+=("${name}")
      else
        SKIPPED_PRESETS+=("${name}")
      fi
    done <<< "${filtered_presets}"
  fi
fi

TESTS_TO_RUN=("${MATCHED_PRESETS[@]+"${MATCHED_PRESETS[@]}"}")
for candidate in "${EXPLICIT_TESTS[@]+"${EXPLICIT_TESTS[@]}"}"; do
  append_unique TESTS_TO_RUN "${candidate}"
done

if [[ ${#TESTS_TO_RUN[@]} -eq 0 ]]; then
  echo "ERROR: none of the selected preset tests exist in ${TESTS_JSON} for builder '${BUILDER}'${REMOTE_DEVICE_TYPE:+ (device: ${REMOTE_DEVICE_TYPE})}." >&2
  echo "Try another builder tier (see \`fx test-remote --list-builders\`) or pass --test explicitly." >&2
  exit 1
fi

CMD=("${FX}" test-remote --builder "${BUILDER}" --build-dir "${BUILD_DIR}")
if [[ -n "${REMOTE_DEVICE_TYPE}" ]]; then
  CMD+=(--device "${REMOTE_DEVICE_TYPE}")
fi
for test_name in "${TESTS_TO_RUN[@]}"; do
  CMD+=(--test "${test_name}")
done
if [[ "${MULTIPLY}" -gt 1 ]]; then
  CMD+=(--multiply "${MULTIPLY}")
fi
if [[ "${FINAL_SKIP_SET}" == true ]]; then
  CMD+=(--skip-set)
fi
if [[ "${AUTO_CONFIRM}" == true ]]; then
  CMD+=(--auto-confirm)
fi
CMD+=(${EXTRA_FX_ARGS[@]+"${EXTRA_FX_ARGS[@]}"})

echo "Builder:  ${BUILDER}${REMOTE_DEVICE_TYPE:+ (device: ${REMOTE_DEVICE_TYPE})}"
echo "BuildDir: ${BUILD_DIR}"
echo "Tests:    ${TESTS_TO_RUN[*]}"
if [[ ${#SKIPPED_PRESETS[@]} -gt 0 ]]; then
  echo "Skipped (not in this builder's tests.json): ${SKIPPED_PRESETS[*]}"
fi
echo "Multiply: ${MULTIPLY}"
if [[ "${DRY_RUN}" == true ]]; then
  if [[ ${#PRESET_TESTS[@]} -gt 0 && "${SKIP_SET}" == false ]]; then
    echo "Dry run; step 1 (populate ${TESTS_JSON} for this builder):"
    printf '  %q' "${SET_CMD[@]}"
    echo
    echo "Dry run; step 2 (unfiltered presets shown; rerun this script with --skip-set after step 1 to filter against tests.json):"
  else
    echo "Dry run; would run:"
  fi
  printf '  %q' "${CMD[@]}"
  echo
  exit 0
fi

# Run as a child (not `exec`) so the EXIT trap restores PREV_BUILD_DIR on exit.
"${CMD[@]}"
