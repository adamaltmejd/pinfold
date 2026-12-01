#!/bin/bash
# One #525 arm. Usage: balloon-trial.sh NAME RETRY_SECS
# A fresh 8 GiB box in proj3 on the scratch-patched binary; RETRY_SECS
# after the controller's shrink it restores the balloon to full once and
# reshrinks to the same target on the next sample (a huge value disables
# that, which is the shipped controller). Workload: 3000 MiB of random data
# in /dev/shm (guest use, then freed) and 4000 MiB written to /tmp (page
# cache, as a build into /tmp leaves it), then idle.
# `memory_pressure -l warn` then runs for 90 s, killed by the script.
S=$(cd "$(dirname "$0")" && pwd); . "$S/env.sh"
NAME=$1; RETRY=$2; L=$S/logs/balloon-$NAME; rm -rf "$L"; mkdir -p "$L"
BIN=$S/retrig-bin/pinfold
P=$S/proj3; mkdir -p "$P"; cd "$P" || exit 1
VISUAL=true EDITOR=true "$BIN" config edit >/dev/null 2>&1
ts() { perl -MTime::HiRes=time -e 'printf "%.3f",time'; }
before=$(pgrep -f Virtualization.VirtualMachine | sort)
echo "$RETRY" > "$S/retry.conf"; echo "$L/targets.log" > "$S/targets-path.conf"
PINFOLD_MEMORY=8G "$BIN" start </dev/null || exit 1
XPC=$(comm -13 <(echo "$before") <(pgrep -f Virtualization.VirtualMachine | sort) | head -1)
echo "xpc=$XPC retry=$RETRY start=$(ts)" > "$L/meta.log"
MP=""
cleanup() {
  [ -n "$MP" ] && kill "$MP" 2>/dev/null
  pkill -P $$ 2>/dev/null
  "$BIN" stop </dev/null
}
trap cleanup EXIT
( while :; do
    f=$(footprint -p "$XPC" 2>/dev/null)
    echo "$(ts) level=$(sysctl -n kern.memorystatus_vm_pressure_level) fp=$(echo "$f" | sed -n 's/.*Footprint: \([0-9]*\) MB.*/\1/p') tag1=$(echo "$f" | awk '/App-Specific Tag 1/{print $1 $2}')"
    sleep 1
  done ) > "$L/host.log" &
GIT_OPTIONAL_LOCKS=0 "$BIN" -- sh -c 'while :; do
  a=$(awk "/MemAvailable/{print int(\$2/1024)}" /proc/meminfo)
  b=$(awk "/balloon_inflate/{i=\$2} /balloon_deflate/{d=\$2} END{print int((i-d)*4/1024)}" /proc/vmstat)
  p=$(awk "/^some/{print \$2}" /proc/pressure/memory)
  echo "avail=$a balloon=$b psi_$p"; sleep 1; done' </dev/null 2>/dev/null |
  while IFS= read -r line; do echo "$(ts) $line"; done > "$L/guest.log" &
sleep 5
echo "write-start $(ts)" >> "$L/meta.log"
GIT_OPTIONAL_LOCKS=0 "$BIN" -- sh -c 'dd if=/dev/urandom of=/dev/shm/hog bs=1M count=3000 2>&1 | tail -1; dd if=/dev/urandom of=/tmp/big bs=1M count=4000 2>&1 | tail -1; sync; rm /dev/shm/hog; grep -E "MemAvailable|Shmem:" /proc/meminfo' </dev/null >> "$L/meta.log" 2>&1
echo "write-end $(ts) level=$(sysctl -n kern.memorystatus_vm_pressure_level)" >> "$L/meta.log"
# Hold warn for 90 s from the end of the write, so the shrink and any
# re-shrink happen under pressure.
memory_pressure -l warn > "$L/memory_pressure.log" 2>&1 & MP=$!
echo "mp-start $(ts)" >> "$L/meta.log"
sleep 90; kill $MP 2>/dev/null; wait $MP 2>/dev/null; MP=""
echo "mp-end $(ts)" >> "$L/meta.log"
sleep 30
echo "end $(ts) level=$(sysctl -n kern.memorystatus_vm_pressure_level)" >> "$L/meta.log"
