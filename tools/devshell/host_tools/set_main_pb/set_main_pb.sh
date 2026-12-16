#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

#### CATEGORY=Build
### set which product bundle to build in a multi-product environment

## usage: fx set-main-pb [--dry-run] <product-bundle-name>
##
## Sets the main product bundle in `args.gn` and runs `fx gen`.
##
## Options:
##   --dry-run   Print planned changes without modifying args.gn or running fx gen.
##   -h, --help  Print this help message.
##
## fx set-main-pb with `ffx.ui.mode = tui` set will prompt you to choose a product bundle.
## ffx.ui.mode can be set using `ffx config set ffx.ui.mode tui`
## The UI mode for just fx use can be set with e.g.
## `ffx config set ffx.ui.overrides.fx-set-main-pb text`

set -euo pipefail

print_help() {
  sed -n -e 's/^## //p' -e 's/^##$//p' "$0"
}

fx_error() {
  echo >&2 "ERROR: $*"
}

fx_warn() {
  echo >&2 "WARNING: $*"
}

locate_fx_bin() {
  local purpose="$1"
  if [[ -n "${FUCHSIA_DIR:-}" && -x "${FUCHSIA_DIR}/scripts/fx" ]]; then
    echo "${FUCHSIA_DIR}/scripts/fx"
    return 0
  fi
  if command -v fx >/dev/null 2>&1; then
    command -v fx
    return 0
  fi
  fx_error "Cannot locate fx executable to ${purpose}."
  return 1
}

check_has_product_bundles() {
  if [[ $# -eq 0 ]]; then
    echo "product_bundles.json does not contain ANY products"
    echo "Try adding some to 'product_bundle_labels'"
    exit 1
  fi
}

print_available() {
  check_has_product_bundles "$@"
  echo "Available product bundles:"
  printf '  %s\n' "$@" | sort

  echo ""
  echo "Tip: Try zsh-completion with //scripts/zsh-completion/README.md"

  exit 1
}

get_ui_mode() {
  local command="$1"
  local mode="text"
  local ffx_binary="${FUCHSIA_BUILD_DIR}/host-tools/ffx"
  if [[ ! -x "${ffx_binary}" ]]; then
    fx_warn "ffx not found in build directory. It is needed to check \`ffx.ui.mode\`. Defaulting to 'text'"
    echo "text"
    return 0
  fi

  local tui_setting_raw
  if ! tui_setting_raw="$("${ffx_binary}" config get ffx.ui.mode 2>/dev/null)"; then
    fx_warn "error running ffx config get ffx.ui.mode, defaulting to 'text'"
    echo "text"
    return 0
  fi
  if [[ -n "${tui_setting_raw}" ]]; then
    local tui_setting="${tui_setting_raw#\"}"
    tui_setting="${tui_setting%\"}"
    mode="${tui_setting}"
  fi

  local override_mode_raw
  if override_mode_raw="$("${ffx_binary}" config get "ffx.ui.overrides.${command}" 2>/dev/null)"; then
    if [[ -n "${override_mode_raw}" ]]; then
      local override_mode="${override_mode_raw#\"}"
      override_mode="${override_mode%\"}"
      mode="${override_mode}"
    fi
  fi

  echo "${mode}"
}

# Inspects args.gn for an active (uncommented) `main_pb_label` assignment,
# supporting both single-line (`main_pb_label = "..."`) and GN-formatted
# two-line (`main_pb_label =\n  "..."`) quoted string forms (with optional
# trailing `#` comments).
# Outputs one of: "missing", "match", "different", or "unsupported".
inspect_main_pb_label() {
  local args_gn="$1"
  local target_label="$2"
  awk -v target="${target_label}" '
    BEGIN { state = "missing"; expect_val = 0 }
    expect_val {
      if (/^[[:space:]]*"[^"]*"[[:space:]]*(#.*)?$/) {
        match($0, /^[[:space:]]*"[^"]*"/)
        val = substr($0, RSTART, RLENGTH)
        sub(/^[[:space:]]*"/, "", val)
        sub(/"$/, "", val)
        if (val == target) {
          if (state == "missing") {
            state = "match"
          }
        } else if (state != "unsupported") {
          state = "different"
        }
        expect_val = 0
        next
      }
      state = "unsupported"
      expect_val = 0
      next
    }
    /^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*"[^"]*"[[:space:]]*(#.*)?$/ {
      line = $0
      sub(/^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      if (line == target) {
        if (state == "missing") {
          state = "match"
        }
      } else if (state != "unsupported") {
        state = "different"
      }
      next
    }
    /^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*$/ {
      expect_val = 1
      next
    }
    /^[[:space:]]*main_pb_label([^[:alnum:]_]|$)/ {
      state = "unsupported"
      next
    }
    END {
      if (expect_val) {
        state = "unsupported"
      }
      print state
    }
  ' "${args_gn}"
}

# Rewrites active `main_pb_label` quoted string assignment(s) in args.gn to
# `entry`, preserving commented lines, leading indentation, and trailing inline
# `#` comments, and handling two-line GN-wrapped assignments.
# Exits non-zero if an unreplaceable `main_pb_label` assignment is encountered
# or if no assignment is replaced.
replace_main_pb_label() {
  local args_gn="$1"
  local entry="$2"
  awk -v entry="${entry}" '
    BEGIN { expect_val = 0; indent = ""; replaced = 0; unsupported = 0 }
    expect_val {
      if (/^[[:space:]]*"[^"]*"[[:space:]]*(#.*)?$/) {
        match($0, /^[[:space:]]*"[^"]*"/)
        suffix = substr($0, RLENGTH + 1)
        if (suffix !~ /#/) {
          suffix = ""
        }
        print indent entry suffix
        replaced++
        expect_val = 0
        next
      }
      unsupported = 1
      exit 1
    }
    /^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*"[^"]*"[[:space:]]*(#.*)?$/ {
      match($0, /^[[:space:]]*/)
      indent = substr($0, RSTART, RLENGTH)
      match($0, /^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*"[^"]*"/)
      suffix = substr($0, RLENGTH + 1)
      if (suffix !~ /#/) {
        suffix = ""
      }
      print indent entry suffix
      replaced++
      next
    }
    /^[[:space:]]*main_pb_label[[:space:]]*=[[:space:]]*$/ {
      match($0, /^[[:space:]]*/)
      indent = substr($0, RSTART, RLENGTH)
      expect_val = 1
      next
    }
    /^[[:space:]]*main_pb_label([^[:alnum:]_]|$)/ {
      unsupported = 1
      exit 1
    }
    { print }
    END {
      if (unsupported || expect_val || replaced == 0) {
        exit 1
      }
    }
  ' "${args_gn}"
}

main() {
  local dry_run=false
  local product_bundle=""

  while [[ $# -gt 0 ]]; do
    case "$1" in
    -h | --help)
      print_help
      return 0
      ;;
    --dry-run)
      dry_run=true
      ;;
    --)
      shift
      if [[ $# -gt 1 ]] || [[ -n "${product_bundle}" && $# -gt 0 ]]; then
        fx_error "Too many arguments."
        print_help
        return 1
      fi
      if [[ $# -eq 1 ]]; then
        product_bundle="$1"
      fi
      break
      ;;
    -*)
      fx_error "Unknown argument: $1"
      print_help
      return 1
      ;;
    *)
      if [[ -n "${product_bundle}" ]]; then
        fx_error "Too many arguments."
        print_help
        return 1
      fi
      product_bundle="$1"
      ;;
    esac
    shift
  done

  if [[ -z "${FUCHSIA_DIR:-}" ]]; then
    local _dir
    _dir="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" >/dev/null 2>&1 && pwd || pwd)"
    while [[ "${_dir}" != "/" ]]; do
      if [[ -f "${_dir}/.fx-root" || -d "${_dir}/.jiri_root" || -f "${_dir}/tools/devshell/lib/vars.sh" ]]; then
        FUCHSIA_DIR="${_dir}"
        break
      fi
      _dir="$(dirname "${_dir}")"
    done
  fi

  local rel_build_dir="${_FX_BUILD_DIR:-${FUCHSIA_BUILD_DIR:-${FUCHSIA_BUILD_DIR_FROM_FX:-}}}"
  if [[ -z "${rel_build_dir}" && -n "${FUCHSIA_DIR:-}" && -f "${FUCHSIA_DIR}/.fx-build-dir" ]]; then
    rel_build_dir="$(tr -d '\r\n' < "${FUCHSIA_DIR}/.fx-build-dir")"
  fi
  rel_build_dir="${rel_build_dir#//}"
  if [[ -z "${rel_build_dir}" ]]; then
    fx_error "Cannot find build directory, run \"fx set\" first."
    return 1
  fi
  if [[ "${rel_build_dir}" == /* ]]; then
    FUCHSIA_BUILD_DIR="${rel_build_dir}"
  elif [[ -n "${FUCHSIA_DIR:-}" ]]; then
    FUCHSIA_BUILD_DIR="${FUCHSIA_DIR}/${rel_build_dir}"
  else
    fx_error "FUCHSIA_DIR is not set and build directory is relative: ${rel_build_dir}"
    return 1
  fi

  if [[ ! -d "${FUCHSIA_BUILD_DIR}" ]]; then
    fx_error "Build directory ${FUCHSIA_BUILD_DIR} does not exist, run \"fx set\" first."
    return 1
  fi

  if [[ -z "${FX_RUNTIME_TOOLS_DIR:-}" || ! -x "${FX_RUNTIME_TOOLS_DIR}/jq" ]]; then
    fx_error "Missing bundled jq runtime tool in FX_RUNTIME_TOOLS_DIR."
    return 1
  fi
  local jq_bin="${FX_RUNTIME_TOOLS_DIR}/jq"

  local product_bundles_json="${FUCHSIA_BUILD_DIR}/product_bundles.json"
  if [[ ! -f "${product_bundles_json}" ]]; then
    fx_error "product_bundles.json not found at ${product_bundles_json}"
    return 1
  fi

  local -a available=()
  mapfile -t available < <("${jq_bin}" -r '.[].name' "${product_bundles_json}")

  if [[ -z "${product_bundle}" ]]; then
    local use_tui="text"
    if [[ "${dry_run}" == false ]]; then
      use_tui="$(get_ui_mode "fx-set-main-pb")"
    fi
    if [[ "${use_tui}" == "tui" ]]; then
      check_has_product_bundles "${available[@]}"

      local fx_bin
      fx_bin="$(locate_fx_bin "run TUI picker")" || return 1

      local chosen_pb
      chosen_pb="$("${fx_bin}" gum filter "${available[@]}" --select-if-one --header="Select a product bundle:" || true)"
      local suffix=" (current)"
      if [[ "${chosen_pb}" == *"${suffix}" ]]; then
        product_bundle="${chosen_pb%"${suffix}"}"
      else
        product_bundle="${chosen_pb}"
      fi

      if [[ -z "${product_bundle}" ]]; then
        fx_error "No product bundle picked. If you still want to change product bundles,
run this command again and select a product bundle."
        return 1
      fi
    else
      print_help
      echo ""
      print_available "${available[@]}"
    fi
  fi

  local label
  label="$("${jq_bin}" -r --arg pb "${product_bundle}" \
    'first(.[] | select(((.label | split("("))[0] == $pb) or .name == $pb) | .label)' \
    "${product_bundles_json}")"
  label="${label%\(*}"

  if [[ -z "${label}" ]]; then
    echo "product_bundles.json does not contain product: ${product_bundle}"
    echo ""

    print_available "${available[@]}"
  fi

  local gn_args_entry="main_pb_label = \"${label}\""
  local out="${FUCHSIA_BUILD_DIR}/args.gn"
  if [[ ! -f "${out}" ]]; then
    fx_error "args.gn not found at ${out}"
    return 1
  fi

  local pretty_out="${out}"
  if [[ -n "${FUCHSIA_DIR:-}" ]]; then
    pretty_out="${out#"${FUCHSIA_DIR}"/}"
  fi

  local label_state
  label_state="$(inspect_main_pb_label "${out}" "${label}")"

  case "${label_state}" in
  match)
    echo "main_pb_label already set to ${label}."
    echo "args.gn not changed."
    return 0
    ;;
  different)
    if [[ "${dry_run}" == true ]]; then
      echo "[dry-run] Would update ${pretty_out}:"
      echo "  ${gn_args_entry}"
      echo "[dry-run] Would run: fx gen"
      return 0
    fi

    local tmp="${out}.tmp"
    rm -f "${tmp}"
    if ! replace_main_pb_label "${out}" "${gn_args_entry}" > "${tmp}"; then
      rm -f "${tmp}"
      fx_error "Failed to update main_pb_label in ${pretty_out}."
      return 1
    fi
    mv "${tmp}" "${out}"

    echo "Adding to ${pretty_out}:"
    echo "  ${gn_args_entry}"
    ;;
  unsupported)
    fx_error "Cannot automatically update main_pb_label in ${pretty_out}: expected a quoted string assignment. Please update ${pretty_out} manually."
    return 1
    ;;
  missing)
    if [[ "${dry_run}" == true ]]; then
      echo "[dry-run] Would add to ${pretty_out}:"
      echo "  ${gn_args_entry}"
      echo "[dry-run] Would run: fx gen"
      return 0
    fi

    echo "Adding to ${pretty_out}:"
    echo "  ${gn_args_entry}"
    echo "${gn_args_entry}" >> "${out}"
    ;;
  esac

  echo ""
  echo "Running 'fx gen'"
  echo "..."

  local fx_bin
  fx_bin="$(locate_fx_bin "run 'fx gen'")" || return 1
  "${fx_bin}" --dir="${FUCHSIA_BUILD_DIR}" gen
}

main "$@"
