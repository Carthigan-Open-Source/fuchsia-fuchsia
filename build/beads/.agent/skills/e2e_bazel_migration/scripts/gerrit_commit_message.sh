#!/usr/bin/env bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Reads and edits the commit message of a Planter CL on Gerrit, body only.
#
# The message is read and written with the public Gerrit REST API and plain
# `curl -b ~/.gitcookies`:
#   GET changes/<CL>/revisions/current/commit   (the current message)
#   PUT changes/<CL>/message                    (a new patchset, message only)
#
# Body-only rule: the subject (line 1) and the trailer block (the last
# paragraph of git trailers: Test:, TAG:, Change-Id:, Bug:/Fixed: and the
# others) must stay byte-identical; only the lines in between may change.
# Planter's later uploads revert a changed subject and regenerate the Test:
# lines, so an edit to either would not survive.
#
# Before the PUT, the new message is checked like Planter checks commit
# messages (subject at most 65 characters, body lines at most 72, a real
# Test: footer, one Change-Id:, the Planter tag right before Change-Id:, all
# footers in the final trailer paragraph), because an invalid message would
# break Planter's later uploads. No new TAG: line may be added (Rule 1).
#
# `set` edits only when it is safe (the guards):
#   - the Planter task is not waiting for an acknowledgment (`planter
#     inspect`); an edit would make `planter ack` refuse;
#   - no Commit-Queue vote is set on the CL (`fx gh pr view --json labels`);
#     an unknown CQ state counts as a vote;
#   - the task is in MONITORING_REVIEW with no local work and not WIP.
# After the PUT, the message is read again and checked again.
#
# Exit status:
#   0  OK (or nothing to change)
#   1  Gerrit could not be read or written (e.g. the cookie authentication
#      failed); skip the edit and note it
#   2  usage error
#   3  body-only rule violated (the subject or the trailer block changed)
#   4  the new message is invalid
#   5  the edit was skipped by a guard (the line "SKIP <reason>" says why)
#   6  the message read back after the PUT is not the message that was set

set -euo pipefail

usage() {
  cat <<EOF
Usage: $(basename "$0") <mode> [args]

Modes:
  get <CL> [<file>]
      Writes the current commit message of <CL> to <file> (or stdout).
      With <file>, also prints BODY_SHA256=<sha>.
  check <old_file> <new_file>
      Local only: checks the body-only rule and validates <new_file>.
      Prints OK, "BODY_ONLY_VIOLATION <what>" (exit 3) or
      "INVALID <reason>" (exit 4).
  guard <CL> --task=<ID>
      Runs the guards only. Prints "GUARD OK", or "SKIP <reason>" (exit 5).
  set <CL> <new_file> --task=<ID>
      Runs the guards, reads the current message, checks the body-only rule
      and validates <new_file>, sets it, then reads it back and checks it
      again. Prints EDITED CL=<CL>, BODY_SHA256=<sha> (of the new body) and
      PATCHSET=<current patchset after the edit, or ->. Prints UNCHANGED if
      <new_file> equals the current message.
  body-sha256 <file>
      Prints the sha256 of the body of the message in <file> (the lines
      between the subject and the trailer block).

Environment:
  FUCHSIA_DIR   Fuchsia checkout to run \`fx gh\` in (default: \$HOME/fuchsia).
  GERRIT_URL    Gerrit host (default: https://fuchsia-review.googlesource.com).
  DRY_RUN       If set, \`set\` prints the PUT request instead of sending it.
EOF
}

die() { echo "error: $*" >&2; exit 1; }
usage_error() { usage >&2; echo "error: $*" >&2; exit 2; }

export LC_ALL=C.UTF-8 2>/dev/null || true

GERRIT_URL="${GERRIT_URL:-https://fuchsia-review.googlesource.com}"
GERRIT_URL="${GERRIT_URL%/}"
COOKIES="$HOME/.gitcookies"
FUCHSIA_DIR="${FUCHSIA_DIR:-$HOME/fuchsia}"
MAX_SUBJECT=65
MAX_BODY_LINE=72
# The line Planter adds while a CL waits for the uploader's acknowledgment;
# it is exempt from the body line limit. Split so that this file does not
# contain the marker itself.
ACK_LINE="[DO NOT ""SUBMIT/REVIEW] waiting on uploader acknowledgement of planter findings"

# Planter's known footer keys (case-insensitive) and generic git trailers.
FOOTER_RE='^(Bug|Fixed|Test|Change-Id|TAG|Reviewed-on|Reviewed-by|Commit-Queue|Multiply|Cq-Include-Trybots|Run-All-Tests|Original-[A-Za-z-]+):[[:space:]]*(.*)$'
TRAILER_RE='^([A-Za-z][A-Za-z0-9-]*):[[:space:]]+([^[:space:]].*)$'
TAG_RE='^TAG:[[:space:]]*planter[[:space:]]+planter-[^[:space:]]+[[:space:]]*$'
CHANGE_ID_RE='^Change-Id:[[:space:]]*I[0-9a-fA-F]+[[:space:]]*$'

trim() {
  local s="$1"
  s="${s#"${s%%[![:space:]]*}"}"
  s="${s%"${s##*[![:space:]]}"}"
  printf '%s' "$s"
}

# Case-insensitive regex match: imatch <string> <regex>.
imatch() {
  local rc=0
  shopt -s nocasematch
  [[ "$1" =~ $2 ]] || rc=1
  shopt -u nocasematch
  return "$rc"
}

# Loads the message in file "$1" into the global array MSG (one entry per
# line, CRs removed), with leading and trailing blank lines removed, and sets
# TS to the index of the first line of the trailer block (as Planter's
# trailerBlockStart: the last paragraph after the subject, if every line is a
# footer or a git trailer and at least one is a known footer), or to
# ${#MSG[@]} if there is none.
MSG=()
TS=0
load_msg() {
  local f="$1" i
  [[ -f "$f" && -r "$f" ]] || die "cannot read $f"
  mapfile -t MSG < <(tr -d '\r' <"$f")
  while (( ${#MSG[@]} > 0 )) && [[ -z "$(trim "${MSG[0]}")" ]]; do
    MSG=("${MSG[@]:1}")
  done
  while (( ${#MSG[@]} > 0 )) && [[ -z "$(trim "${MSG[-1]}")" ]]; do
    unset 'MSG[-1]'
  done
  local n=${#MSG[@]} start=${#MSG[@]}
  TS=$n
  for (( i = n - 1; i > 0; i-- )); do
    [[ -n "$(trim "${MSG[i]}")" ]] || break
    start=$i
  done
  (( start < n )) || return 0
  local known="" t
  for (( i = start; i < n; i++ )); do
    t="$(trim "${MSG[i]}")"
    if imatch "$t" "$FOOTER_RE"; then
      known=1
    elif ! [[ "$t" =~ $TRAILER_RE ]]; then
      return 0
    fi
  done
  [[ -z "$known" ]] || TS=$start
}

# The parts of the loaded message.
subject() { printf '%s' "${MSG[0]:-}"; }
trailer() { (( TS < ${#MSG[@]} )) && printf '%s\n' "${MSG[@]:TS}" || true; }
body() { (( TS > 1 )) && printf '%s\n' "${MSG[@]:1:TS-1}" || true; }
body_sha256() { load_msg "$1"; body | sha256sum | awk '{print $1}'; }
count_tag_lines() {
  local l c=0
  for l in "${MSG[@]}"; do
    ! imatch "$l" '^TAG:' || c=$(( c + 1 ))
  done
  echo "$c"
}

# Validates the loaded message like Planter's ValidateCommitMessage, plus the
# Planter tag right before Change-Id:. Prints the first problem and returns 1.
validate_loaded() {
  local subj n i line t has_test="" trailer_test="" tok long toks
  subj="$(trim "${MSG[0]:-}")"
  [[ -n "$subj" ]] || { echo "subject line is empty"; return 1; }
  (( ${#subj} <= MAX_SUBJECT )) \
    || { echo "subject is ${#subj} characters; at most $MAX_SUBJECT are allowed"; return 1; }
  n=${#MSG[@]}
  for (( i = 1; i < n; i++ )); do
    line="${MSG[i]}"
    t="$(trim "$line")"
    [[ -n "$t" ]] || continue
    if imatch "$t" "$FOOTER_RE"; then
      if imatch "$t" '^Test:'; then
        local val
        val="$(trim "${t#*:}")"
        if [[ -z "$val" ]] || imatch "$val" '^none($|[ ,])'; then
          echo "invalid Test: footer '$line'; it must name a real verification command"
          return 1
        fi
        has_test=1
        (( i < TS )) || trailer_test=1
      fi
      continue
    fi
    (( i < TS )) || continue
    if (( ${#line} > MAX_BODY_LINE )) && [[ "$line" != "  "* ]] \
         && [[ "$line" != $'\t'* ]] && [[ "$t" != "$ACK_LINE" ]]; then
      long=""
      read -r -a toks <<<"$line"
      for tok in "${toks[@]}"; do
        (( ${#tok} < 70 )) || { long=1; break; }
      done
      if [[ -z "$long" ]]; then
        echo "body line $(( i + 1 )) is ${#line} characters; at most $MAX_BODY_LINE are allowed"
        return 1
      fi
    fi
  done
  [[ -n "$has_test" ]] || { echo "missing a Test: footer"; return 1; }
  local tag_idx=-1 cid_idx=-1 cid_count=0
  for (( i = 0; i < n; i++ )); do
    if imatch "${MSG[i]}" "$TAG_RE"; then tag_idx=$i; fi
    if [[ "${MSG[i]}" =~ $CHANGE_ID_RE ]]; then
      cid_idx=$i
      cid_count=$(( cid_count + 1 ))
    fi
  done
  (( tag_idx >= 0 )) \
    || { echo "missing the Planter tag (TAG: planter planter-<freshness>)"; return 1; }
  (( cid_count > 0 )) || { echo "missing a Change-Id: footer"; return 1; }
  (( cid_count == 1 )) || { echo "more than one Change-Id: footer"; return 1; }
  if [[ -z "$trailer_test" ]] || (( tag_idx < TS || cid_idx < TS )); then
    echo "Test:, TAG: and Change-Id: must be in the final trailer paragraph"
    return 1
  fi
  (( tag_idx == cid_idx - 1 )) \
    || { echo "the Planter tag must be the line right before Change-Id:"; return 1; }
  return 0
}

# check_files <old> <new>: the body-only rule (return 3) and validation
# (return 4). Prints the outcome.
check_files() {
  local old="$1" new="$2" o_subj o_trailer o_tags reason
  load_msg "$old"
  o_subj="$(subject)"
  o_trailer="$(trailer)"
  o_tags="$(count_tag_lines)"
  load_msg "$new"
  if [[ "$(subject)" != "$o_subj" ]]; then
    echo "BODY_ONLY_VIOLATION subject changed (Planter regenerates it; do not edit it)"
    return 3
  fi
  if [[ "$(trailer)" != "$o_trailer" ]]; then
    echo "BODY_ONLY_VIOLATION trailer block changed (Test:, TAG:, Change-Id: and the other footers must stay byte-identical)"
    return 3
  fi
  if (( $(count_tag_lines) > o_tags )); then
    echo "INVALID a TAG: line was added; never add one"
    return 4
  fi
  if ! reason="$(validate_loaded)"; then
    echo "INVALID $reason"
    return 4
  fi
  echo "OK"
}

check_cl() { [[ "$1" =~ ^[0-9]+$ ]] || usage_error "<CL> must be a CL number: $1"; }

# GETs "$GERRIT_URL/a/$1" and prints the JSON without the XSSI prefix line.
gerrit_get() {
  local out
  out="$(curl -sS --fail -b "$COOKIES" "$GERRIT_URL/a/$1")" || return 1
  printf '%s\n' "$out" | sed '1{/^)]}/d}'
}

# Writes the current commit message of CL $1 to file $2, byte for byte.
get_message() {
  [[ -f "$COOKIES" ]] || die "$COOKIES not found; cannot authenticate to Gerrit"
  local json
  json="$(gerrit_get "changes/$1/revisions/current/commit")" \
    || die "failed to read the commit message of CL $1 from Gerrit"
  jq -e -j '.message | strings' <<<"$json" >"$2" \
    || die "Gerrit returned no commit message for CL $1"
}

current_patchset() {
  local json ps=""
  if json="$(gerrit_get "changes/$1?o=CURRENT_REVISION" 2>/dev/null)"; then
    ps="$(jq -r '.revisions[.current_revision]._number // empty' \
      2>/dev/null <<<"$json")" || ps=""
  fi
  echo "${ps:--}"
}

# guards <CL> <task>: prints "SKIP <reason>" and returns 5 if the edit is not
# safe now.
guards() {
  local cl="$1" task="$2" planter json labels
  planter="$(command -v planter || echo "$HOME/.local/bin/planter")"
  if ! json="$("$planter" inspect --task="$task" 2>/dev/null)" \
       || ! jq -e '.task | type == "object"' >/dev/null 2>&1 <<<"$json"; then
    echo "SKIP cannot read Planter task $task (planter inspect failed)"
    return 5
  fi
  local change
  change="$(jq -r '.task.change_id // ""' <<<"$json")"
  if [[ "$change" =~ ^[0-9]+$ && "$change" != "$cl" ]]; then
    echo "SKIP Planter task $task is for CL $change, not CL $cl"
    return 5
  fi
  if jq -e '(.task.pending_ack // {}) as $p
            | ($p.needs_ack // false)
              and (($p.record.acknowledgment.patchset // -1)
                   != $p.record.patchset)' >/dev/null <<<"$json"; then
    echo "SKIP Planter task $task is waiting for an acknowledgment"
    return 5
  fi
  if ! jq -e '.task.phase == "MONITORING_REVIEW"
              and ((.task.local_work // false) | not)
              and ((.task.wip // false) | not)' >/dev/null <<<"$json"; then
    echo "SKIP Planter task $task is busy ($(jq -r '"phase=\(.task.phase // "-") local_work=\(.task.local_work // false) wip=\(.task.wip // false)"' <<<"$json"))"
    return 5
  fi
  if ! labels="$(cd "$FUCHSIA_DIR" && fx gh pr view "$cl" --json labels 2>/dev/null)" \
       || ! jq -e '.labels | type == "object"' >/dev/null 2>&1 <<<"$labels"; then
    echo "SKIP the Commit-Queue state of CL $cl is unknown"
    return 5
  fi
  if jq -e '([.labels["Commit-Queue"].all[]?.value // 0] | max // 0) > 0' \
       >/dev/null <<<"$labels"; then
    echo "SKIP CL $cl has a Commit-Queue vote (CQ in flight)"
    return 5
  fi
  return 0
}

# Prints file $1 without CRs; used inside $(...), which also drops trailing
# newlines.
normalized() { tr -d '\r' <"$1"; }

cmd_get() {
  (( $# >= 1 && $# <= 2 )) || usage_error "get takes <CL> [<file>]"
  check_cl "$1"
  if (( $# == 2 )); then
    get_message "$1" "$2"
    echo "BODY_SHA256=$(body_sha256 "$2")"
  else
    WORK_DIR="$(mktemp -d)"
    trap 'rm -rf "$WORK_DIR"' EXIT
    get_message "$1" "$WORK_DIR/msg.txt"
    cat "$WORK_DIR/msg.txt"
  fi
}

cmd_check() {
  (( $# == 2 )) || usage_error "check takes <old_file> <new_file>"
  check_files "$1" "$2"
}

parse_task() {  # sets TASK and the positional arguments POS from "$@"
  TASK=""
  POS=()
  while (( $# > 0 )); do
    case "$1" in
      --task=*) TASK="${1#*=}" ;;
      --task) (( $# >= 2 )) || usage_error "--task requires a value"; TASK="$2"; shift ;;
      -*) usage_error "unknown argument: $1" ;;
      *) POS+=("$1") ;;
    esac
    shift
  done
  [[ -n "$TASK" ]] || usage_error "--task is required"
}

cmd_guard() {
  parse_task "$@"
  (( ${#POS[@]} == 1 )) || usage_error "guard takes <CL> --task=<ID>"
  check_cl "${POS[0]}"
  guards "${POS[0]}" "$TASK"
  echo "GUARD OK"
}

cmd_set() {
  parse_task "$@"
  (( ${#POS[@]} == 2 )) || usage_error "set takes <CL> <new_file> --task=<ID>"
  local cl="${POS[0]}" new="${POS[1]}"
  check_cl "$cl"
  [[ -f "$new" && -r "$new" ]] || usage_error "cannot read $new"
  [[ -f "$COOKIES" ]] || die "$COOKIES not found; cannot authenticate to Gerrit"

  guards "$cl" "$TASK"

  WORK_DIR="$(mktemp -d)"
  trap 'rm -rf "$WORK_DIR"' EXIT
  local w="$WORK_DIR"
  get_message "$cl" "$w/old.txt"
  if [[ "$(normalized "$w/old.txt")" == "$(normalized "$new")" ]]; then
    echo "UNCHANGED CL=$cl"
    echo "BODY_SHA256=$(body_sha256 "$new")"
    return 0
  fi
  check_files "$w/old.txt" "$new"

  local payload
  payload="$(jq -n --rawfile m "$new" '{message: $m}')"
  if [[ -n "${DRY_RUN:-}" ]]; then
    echo "DRY_RUN set; would run:"
    printf '%q ' curl -sS --fail -b "$COOKIES" -X PUT \
      -H 'Content-Type: application/json' -d "$payload" \
      "$GERRIT_URL/a/changes/$cl/message"
    echo
    echo "BODY_SHA256=$(body_sha256 "$new")"
    return 0
  fi
  curl -sS --fail -b "$COOKIES" -X PUT -H 'Content-Type: application/json' \
    -d "$payload" "$GERRIT_URL/a/changes/$cl/message" >/dev/null \
    || die "failed to set the commit message of CL $cl on Gerrit"

  # Read it back: the subject and the trailer block must still be the old
  # ones, and the message must be the one that was set.
  get_message "$cl" "$w/after.txt"
  local out rc=0
  out="$(check_files "$w/old.txt" "$w/after.txt")" || rc=$?
  if (( rc != 0 )) \
       || [[ "$(normalized "$w/after.txt")" != "$(normalized "$new")" ]]; then
    echo "RECHECK_FAILED CL=$cl ${out#OK}"
    return 6
  fi
  echo "EDITED CL=$cl"
  echo "BODY_SHA256=$(body_sha256 "$new")"
  echo "PATCHSET=$(current_patchset "$cl")"
}

cmd_body_sha256() {
  (( $# == 1 )) || usage_error "body-sha256 takes <file>"
  body_sha256 "$1"
}

command -v jq >/dev/null || die "jq not found"
(( $# > 0 )) || usage_error "missing mode"
mode="$1"
shift
case "$mode" in
  -h|--help|help) usage ;;
  get) cmd_get "$@" ;;
  check) cmd_check "$@" ;;
  guard) cmd_guard "$@" ;;
  set) cmd_set "$@" ;;
  body-sha256) cmd_body_sha256 "$@" ;;
  *) usage_error "unknown mode: $mode" ;;
esac
