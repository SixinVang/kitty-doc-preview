#!/usr/bin/env bash
# docp-pane.sh — open/close/list docp preview panes inside Rex, idempotently,
# plus native control (goto/highlight/state) over the pane's control socket.
#
#   docp-pane.sh open  FILE [--page N] [--line N] [--highlight TEXT]
#                           [--ratio R] [--theme NAME] [--reopen] [--no-control]
#   docp-pane.sh goto  FILE (--page N [--pos FRAC] | --line N)
#   docp-pane.sh highlight FILE TEXT [--color HEX] [--alpha FRAC]
#                           [--case smart|sensitive|insensitive] [--no-jump]
#   docp-pane.sh highlight FILE --mark TEXT=HEX [--mark ...]
#   docp-pane.sh clear FILE
#   docp-pane.sh state FILE
#   docp-pane.sh reload FILE
#   docp-pane.sh raw   FILE JSON
#   docp-pane.sh close FILE
#   docp-pane.sh close-block BLOCK_ID
#   docp-pane.sh list
#
# Exit codes: 0 ok, 2 not inside Rex, 3 bad input, 4 rex/docp failure.
set -uo pipefail

DOCP_BIN=${DOCP_BIN:-$(command -v docp || echo "$HOME/.local/bin/docp")}
SESSION=${REX_SESSION:-}
BLOCK=${REX_BLOCK:-}
LABEL_PREFIX="docp: "
SOCK_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/docp/ctl"

die() { printf 'docp-pane: %s\n' "$*" >&2; exit "${2:-3}"; }

# Current Rex only exports REX_BLOCK; older ones also set REX_SESSION. Resolve
# the session from the block when the variable is missing, then use it for
# every subsequent rex call in this script.
resolve_session() {
  [ -n "$SESSION" ] && return 0
  [ -n "$BLOCK" ] || die "REX_BLOCK is unset: not running inside a Rex pane" 2
  SESSION=$(rex block inspect "$BLOCK" --json 2>/dev/null | jq -r '.session_id // empty')
  [ -n "$SESSION" ] || die "cannot resolve the Rex session for $BLOCK" 2
}

need_rex() {
  command -v rex >/dev/null 2>&1 || die "rex CLI not found on PATH" 2
  resolve_session
}

abs() { (cd "$(dirname "$1")" 2>/dev/null && printf '%s/%s' "$PWD" "$(basename "$1")"); }

label_for() { printf '%s%s' "$LABEL_PREFIX" "$(basename "$1")"; }

hash_path() {
  if command -v shasum >/dev/null 2>&1; then
    printf '%s' "$1" | shasum -a 256 | cut -c1-16
  elif command -v sha256sum >/dev/null 2>&1; then
    printf '%s' "$1" | sha256sum | cut -c1-16
  else
    printf '%s' "$1" | cksum | tr -d ' '
  fi
}

# One control socket per absolute document path; docp unlinks a stale socket
# when it binds, so a crashed pane does not poison the next one.
ctl_sock_for() { printf '%s/ctl-%s.sock' "$SOCK_DIR" "$(hash_path "$1")"; }

ensure_sock_dir() {
  [ -d "$SOCK_DIR" ] || mkdir -p "$SOCK_DIR" || die "cannot create $SOCK_DIR" 3
  chmod 700 "$SOCK_DIR" 2>/dev/null || true
}

require_sock() {
  local file=$1 sock=$2
  [ -S "$sock" ] || die "no control socket for $file
  (the pane may have been opened before control support: reopen it with
   docp-pane.sh open \"$file\" --reopen)" 4
}

# Print the block ids whose label matches the file's preview pane.
find_panes() {
  local label=$1
  rex block ls -s "$SESSION" --json 2>/dev/null |
    jq -r --arg l "$label" '.blocks[] | select(.label == $l) | .block_id' 2>/dev/null
}

is_alive() {
  rex block inspect -s "$SESSION" "$1" --json >/dev/null 2>&1
}

cmd_open() {
  local file=${1:-}; shift || true
  [ -n "$file" ] || die "usage: docp-pane.sh open FILE [--page N] [--line N] [--highlight TEXT] [--ratio R] [--theme NAME] [--reopen] [--no-control]"
  need_rex
  [ -e "$file" ] || die "no such file: $file" 3
  local path; path=$(abs "$file")
  [ -n "$path" ] || die "cannot resolve path: $file" 3

  local ratio=40 page="" line="" highlight="" theme="" reopen=0 control=1
  while [ $# -gt 0 ]; do
    case $1 in
      --page) page=${2:-}; shift 2 ;;
      --line) line=${2:-}; shift 2 ;;
      --highlight) highlight=${2:-}; shift 2 ;;
      --ratio) ratio=${2:-}; shift 2 ;;
      --theme) theme=${2:-}; shift 2 ;;
      --reopen) reopen=1; shift ;;
      --no-control) control=0; shift ;;
      *) die "unknown option: $1" 3 ;;
    esac
  done

  # docp only needs graphics for the interactive view; PDF has no text mode yet.
  case $path in
    *.pdf|*.PDF) [ -n "$theme" ] || theme=dark ;;
  esac

  local label; label=$(label_for "$path")
  local sock=""
  if [ "$control" -eq 1 ]; then
    ensure_sock_dir
    sock=$(ctl_sock_for "$path")
  fi
  local existing; existing=$(find_panes "$label")

  if [ -n "$existing" ] && [ "$reopen" -eq 0 ]; then
    local id; id=$(printf '%s\n' "$existing" | head -1)
    if is_alive "$id"; then
      echo "$id"
      printf 'reused existing preview pane (docp reloads the file on save)\n' >&2
      if [ -n "$sock" ] && [ ! -S "$sock" ]; then
        printf 'note: this pane has no control socket; reopen with --reopen to drive it\n' >&2
      fi
      return 0
    fi
  fi
  # Stale or forced: close every pane holding this file, then reopen.
  local id
  for id in $existing; do
    rex block close -s "$SESSION" "$id" >/dev/null 2>&1
  done

  local args=()
  [ -n "$page" ] && args+=(--page "$page")
  [ -n "$line" ] && args+=(--line "$line")
  [ -n "$highlight" ] && args+=(--highlight "$highlight")
  [ -n "$theme" ] && args+=(--theme "$theme")
  [ -n "$sock" ] && args+=(--control "$sock")

  local out
  out=$(rex split -s "$SESSION" -b "$BLOCK" --split=right --ratio "$ratio" \
        --label "$label" --focus=false --json -- \
        "$DOCP_BIN" ${args[@]+"${args[@]}"} "$path" 2>&1) || {
    printf '%s\n' "$out" >&2
    die "rex split failed" 4
  }
  local newid
  newid=$(printf '%s' "$out" | jq -r '.block_ids[0] // empty')
  [ -n "$newid" ] || die "rex split returned no block id: $out" 4

  # docp prints its errors and exits when the pane cannot do graphics.
  local screen=""
  local i
  for i in 1 2 3 4 5 6; do
    sleep 0.4
    screen=$(rex capture -s "$SESSION" -b "$newid" --trim 2>/dev/null | head -20)
    case $screen in
      *"does not support the kitty graphics protocol"*|*"no such file"*|*"docp: "*)
        printf '%s\n' "$screen" >&2
        rex block close -s "$SESSION" "$newid" >/dev/null 2>&1
        die "docp failed to render; see the message above" 4 ;;
    esac
    [ -n "$screen" ] && break
  done

  echo "$newid"
  printf 'opened docp preview: %s\n' "$label" >&2
  [ -n "$sock" ] && printf 'control socket: %s\n' "$sock" >&2
}

# Resolve FILE to its socket and run `docp ctl` against it.
send_ctl() {
  local file=${1:-}; shift || true
  [ -n "$file" ] || die "missing FILE" 3
  local path; path=$(abs "$file")
  [ -n "$path" ] || die "cannot resolve path: $file" 3
  local sock; sock=$(ctl_sock_for "$path")
  require_sock "$path" "$sock"
  "$DOCP_BIN" ctl --socket "$sock" "$@"
}

cmd_goto()    { send_ctl "${1:-}" goto "${@:2}"; }
cmd_highlight() { send_ctl "${1:-}" highlight "${@:2}"; }
cmd_clear()   { send_ctl "${1:-}" clear; }
cmd_state()   { send_ctl "${1:-}" state; }
cmd_reload()  { send_ctl "${1:-}" reload; }

cmd_raw() {
  local file=${1:-} json=${2:-}
  [ -n "$file" ] && [ -n "$json" ] || die "usage: docp-pane.sh raw FILE JSON" 3
  send_ctl "$file" raw "$json"
}

cmd_close() {
  local file=${1:-}
  [ -n "$file" ] || die "usage: docp-pane.sh close FILE" 3
  need_rex
  local path; path=$(abs "$file")
  local label; label=$(label_for "$path")
  local ids; ids=$(find_panes "$label")
  [ -n "$ids" ] || { printf 'no preview pane for %s\n' "$label" >&2; return 0; }
  local id
  for id in $ids; do rex block close -s "$SESSION" "$id" >/dev/null 2>&1 && echo "$id"; done
  rm -f "$(ctl_sock_for "$path")"
}

cmd_close_block() {
  local id=${1:-}
  [ -n "$id" ] || die "usage: docp-pane.sh close-block BLOCK_ID" 3
  need_rex
  rex block close -s "$SESSION" "$id" >/dev/null 2>&1 && echo "$id"
}

cmd_list() {
  need_rex
  rex block ls -s "$SESSION" --json |
    jq -r --arg p "$LABEL_PREFIX" \
      '.blocks[] | select(.label | startswith($p)) | "\(.block_id)\t\(.label)"'
}

sub=${1:-}; shift || true
case $sub in
  open) cmd_open "$@" ;;
  goto) cmd_goto "$@" ;;
  highlight) cmd_highlight "$@" ;;
  clear) cmd_clear "$@" ;;
  state) cmd_state "$@" ;;
  reload) cmd_reload "$@" ;;
  raw) cmd_raw "$@" ;;
  close) cmd_close "$@" ;;
  close-block) cmd_close_block "$@" ;;
  list) cmd_list ;;
  *)
    die "usage: docp-pane.sh {open FILE [opts] | goto FILE --page N | --line N | highlight FILE TEXT [--color HEX] | clear FILE | state FILE | reload FILE | raw FILE JSON | close FILE | close-block ID | list}" 3 ;;
esac
