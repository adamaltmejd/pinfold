#!/bin/sh
# For the dedicated CI runtime only. Run while no build or suite is active.
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
temp=${TMPDIR:-$(getconf DARWIN_USER_TEMP_DIR)}
cache="$temp/pinfold-e2e-cache"
# The binary recreates its embedded init cheaply. The host helper stays cached.
rm -rf "$cache/pinfold/artifacts/init"
if [ -d "$cache" ]; then
  cache_kb=$(du -sk "$cache" | awk '{print $1}')
  if [ "$cache_kb" -gt 2097152 ]; then
    echo 'Test artifact cache exceeds 2 GiB; resetting it.'
    rm -rf "$cache"
  fi
fi

df -h "$root"
