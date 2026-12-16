#!/usr/bin/env bash
# External Stage 7 snapshots. No app logs, new permissions, files or settings.
set -euo pipefail
pkg=com.dzekiwolf.blackwoof
if [ "${AUDIT_APK:-0}" = 1 ]; then pkg="$pkg.audit"; fi
label="${1:-snapshot}"
adb get-state >/dev/null
printf 'BLACK WOOF: %s\n' "$label"
adb shell getprop ro.build.version.sdk
adb shell getprop ro.product.cpu.abi
pid="$(adb shell pidof "$pkg" | tr -d '\r' | awk '{print $1}')" || pid=""
if [[ ! "$pid" =~ ^[0-9]+$ ]]; then
    echo "App is not running; open BLACK WOOF first." >&2
    exit 1
fi
printf '\n=== CPU snapshot (not a time average) ===\n'
adb shell top -b -n 1 -p "$pid"
printf '\n=== Memory snapshot ===\n'
adb shell dumpsys meminfo "$pkg"
printf '\n=== Battery state (whole device, not app energy) ===\n'
adb shell dumpsys battery
printf '\n=== Battery statistics for %s (cumulative, no reset) ===\n' "$pkg"
adb shell dumpsys batterystats --charged "$pkg"
