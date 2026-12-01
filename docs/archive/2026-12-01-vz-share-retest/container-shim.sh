#!/bin/bash
# Stands in for Apple's `container exec NAME ARGV…` in the 2026-11 probe
# scripts: runs ARGV as a `pinfold -- ARGV` session in the kept project box,
# with every `/work` in ARGV rewritten to the project path, where a pinfold
# share appears. GIT_OPTIONAL_LOCKS=0 only silences pinfold's warning on the
# client's stderr; the box does not inherit it. Needs PF_BIN and PF_ROOT.
[ "$1" = exec ] || { echo "shim: only exec is supported" >&2; exit 2; }
shift 2
args=()
for a in "$@"; do args+=("${a//\/work/$PF_ROOT}"); done
cd "$PF_ROOT" || exit 125
GIT_OPTIONAL_LOCKS=0 exec "$PF_BIN" -- "${args[@]}" </dev/null
