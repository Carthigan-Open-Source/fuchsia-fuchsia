#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Hermetic verification runner for `fx_host_tool` and `fx_script_host_tool`.
#
# Verifies that a packaged `fx` host tool:
#   1. Handles `--help` with exit code 0 under a scrubbed PATH.
#   2. Executes its configured `verify_args` (default `--dry-run`) against a
#      minimal temp `FUCHSIA_DIR` / `FUCHSIA_BUILD_DIR` fixture with poisoned
#      stubs on PATH for every bundled `runtime_tools` executable.

set -euo pipefail

launcher_relpath=""
launcher_path=""
expected_exit_code=0
expect_runtime_tools=0
verify_args=()
verify_env=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --launcher-relpath=*)
      launcher_relpath="${1#*=}"
      ;;
    --launcher-path=*)
      launcher_path="${1#*=}"
      ;;
    --verify-arg=*)
      verify_args+=("${1#*=}")
      ;;
    --expected-exit-code=*)
      expected_exit_code="${1#*=}"
      ;;
    --expect-runtime-tools)
      expect_runtime_tools=1
      ;;
    --verify-env=*)
      kv="${1#*=}"
      if [[ "${kv}" != *=* ]]; then
        echo "ERROR: Invalid --verify-env entry '${kv}'; expected K=V" >&2
        exit 2
      fi
      verify_env+=("${kv}")
      ;;
    *)
      echo "ERROR: Unknown argument: $1" >&2
      exit 2
      ;;
  esac
  shift
done

resolve_launcher() {
  if [[ -n "${launcher_path}" ]]; then
    if [[ -f "${launcher_path}" ]]; then
      if [[ "${launcher_path}" == /* ]]; then
        printf '%s\n' "${launcher_path}"
      else
        printf '%s/%s\n' "$(pwd)" "${launcher_path}"
      fi
      return 0
    fi
    echo "ERROR: Launcher not found at --launcher-path=${launcher_path}" >&2
    return 1
  fi
  if [[ -z "${launcher_relpath}" ]]; then
    echo "ERROR: --launcher-relpath or --launcher-path is required" >&2
    return 2
  fi
  local candidates=()
  if [[ -n "${RUNFILES_DIR:-}" ]]; then
    candidates+=("${RUNFILES_DIR}/_main/${launcher_relpath}")
  fi
  if [[ -n "${TEST_SRCDIR:-}" ]]; then
    candidates+=("${TEST_SRCDIR}/_main/${launcher_relpath}")
  fi
  candidates+=("_main/${launcher_relpath}" "${launcher_relpath}")

  local cand
  for cand in "${candidates[@]}"; do
    if [[ -f "${cand}" ]]; then
      if [[ "${cand}" == /* ]]; then
        printf '%s\n' "${cand}"
      else
        printf '%s/%s\n' "$(pwd)" "${cand}"
      fi
      return 0
    fi
  done
  echo "ERROR: Could not find fx host tool launcher '${launcher_relpath}' in: ${candidates[*]}" >&2
  return 1
}

launcher="$(resolve_launcher)"

work_root="$(mktemp -d "${TEST_TMPDIR:-/tmp}/fx_host_tool_verify.XXXXXX")"
trap 'rm -rf "${work_root}"' EXIT

fuchsia_dir="${work_root}/fuchsia"
build_dir="${fuchsia_dir}/out/default"
poison_dir="${work_root}/poison_bin"
poison_sentinel="${work_root}/poison_invoked"
home_dir="${work_root}/home"
tmp_dir="${work_root}/tmp"

mkdir -p "${fuchsia_dir}/tools/devshell" "${build_dir}" "${poison_dir}" "${home_dir}" "${tmp_dir}"

: > "${fuchsia_dir}/.fx-root"
printf 'out/default\n' > "${fuchsia_dir}/.fx-build-dir"
printf '{}\n' > "${fuchsia_dir}/tools/devshell/fx_host_tools.json"
cat > "${build_dir}/fx.config" <<'EOF'
FUCHSIA_BUILD_DIR='out/default'
FUCHSIA_ARCH='x64'
FUCHSIA_BOARD_NAME='x64'
FUCHSIA_PRODUCT_NAME='minimal'
EOF
: > "${build_dir}/args.gn"
cat > "${build_dir}/args.json" <<'EOF'
{"build_info_product": "minimal", "build_info_board": "x64", "main_pb_label": "//products/minimal:product_bundle.x64"}
EOF
cat > "${build_dir}/product_bundles.json" <<'EOF'
[{"label": "//products/minimal:product_bundle.x64", "name": "minimal.x64", "path": "obj/products/minimal/product_bundle.x64"}]
EOF

launcher_dir="$(dirname "${launcher}")"
launcher_name="$(basename "${launcher}")"
runtime_bin_dir="${launcher_dir}/${launcher_name}.runtime_dir/.bin"
poison_count=0
if [[ -d "${runtime_bin_dir}" ]]; then
  shopt -s nullglob
  for entry in "${runtime_bin_dir}"/*; do
    if [[ -f "${entry}" || -L "${entry}" ]]; then
      tool_base="$(basename "${entry}")"
      cat > "${poison_dir}/${tool_base}" <<EOF
#!/bin/sh
printf '%s\n' "${tool_base}" >> "${poison_sentinel}"
echo "ERROR: poisoned host binary '${tool_base}' was invoked instead of bundled FX_RUNTIME_TOOLS_DIR binary" >&2
exit 99
EOF
      chmod +x "${poison_dir}/${tool_base}"
      poison_count=$((poison_count + 1))
    fi
  done
  shopt -u nullglob
fi
if [[ "${expect_runtime_tools}" -eq 1 && "${poison_count}" -eq 0 ]]; then
  echo "FAIL [runtime_tools]: expected bundled executables under ${runtime_bin_dir}, found none" >&2
  exit 1
fi

run_step() {
  local label="$1"
  local want_rc="$2"
  shift 2

  local stdout_file="${work_root}/step.stdout"
  local stderr_file="${work_root}/step.stderr"
  local rc=0
  (
    cd "${fuchsia_dir}"
    env -i \
      "PATH=${poison_dir}:/usr/bin:/bin" \
      "HOME=${home_dir}" \
      "TMPDIR=${tmp_dir}" \
      "USER=fx-verify" \
      "FUCHSIA_DIR=${fuchsia_dir}" \
      "FUCHSIA_BUILD_DIR=${build_dir}" \
      "FX_INJECT_PREBUILT_PATHS=0" \
      "${verify_env[@]}" \
      "$@"
  ) >"${stdout_file}" 2>"${stderr_file}" || rc=$?

  if [[ "${rc}" -ne "${want_rc}" ]]; then
    echo "FAIL [${label}]: expected exit code ${want_rc}, got ${rc}" >&2
    echo "  cmd: $*" >&2
    echo "  stdout:" >&2
    cat "${stdout_file}" >&2
    echo "  stderr:" >&2
    cat "${stderr_file}" >&2
    return 1
  fi
  return 0
}

ok=0
if ! run_step "--help" 0 "${launcher}" --help; then
  ok=1
fi
if ! run_step "verify_args=(${verify_args[*]})" "${expected_exit_code}" "${launcher}" "${verify_args[@]}"; then
  ok=1
fi
if [[ -f "${poison_sentinel}" ]]; then
  invoked="$(sort -u "${poison_sentinel}" | tr '\n' ' ')"
  echo "FAIL [poisoned PATH]: tool invoked host binary on PATH instead of bundled FX_RUNTIME_TOOLS_DIR binary: ${invoked}" >&2
  ok=1
fi
exit "${ok}"
