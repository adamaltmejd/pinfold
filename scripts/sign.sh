#!/bin/sh
# Ad-hoc sign a macOS pinfold build with the virtualization entitlement, in
# place. The release workflow and the e2e harness both use it. Cargo relinks
# its output on every build, even one that compiles nothing, so sign after
# each build.
set -eu

entitlements="$(dirname "$0")/../crates/pinfold/pinfold.entitlements"
# Sign a copy and rename it over the binary: macOS caches a binary's code
# signature per inode and SIGKILLs an exec of changed contents under it.
cp "$1" "$1.$$"
codesign --sign - --force --identifier pinfold --entitlements "$entitlements" "$1.$$"
mv -f "$1.$$" "$1"
