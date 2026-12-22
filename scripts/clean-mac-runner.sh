#!/bin/sh
# For the dedicated Mac CI runner only. Run while no build or suite is active.
set -eu

temp=${TMPDIR:-$(getconf DARWIN_USER_TEMP_DIR)}
cache="$temp/pinfold-e2e-cache"
# The binary recreates its embedded init cheaply. The host helper stays cached.
# Also drop any stale runner-owned lock/build state left by a cancelled run.
rm -rf "$cache/pinfold/artifacts/init" "$cache/pinfold/build" "/private/tmp/pinfold-$(id -u)" \
  "$(getconf DARWIN_USER_DIR)pinfold"
if [ -d "$cache" ]; then
  cache_kb=$(du -sk "$cache" | awk '{print $1}')
  echo "Test artifact cache: $((cache_kb / 1024)) MiB."
  if [ "$cache_kb" -gt 16777216 ]; then
    echo 'Test artifact cache exceeds 16 GiB; resetting it.'
    rm -rf "$cache"
  fi
fi
