#!/usr/bin/env bash
# Public identity check, independent of passwords or the private keystore.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APK="${1:?usage: verify_release_cert.sh <apk>}"
: "${ANDROID_HOME:?ANDROID_HOME is not set}"
BT="$ANDROID_HOME/build-tools/${BUILD_TOOLS_VERSION:-35.0.0}"
EXPECTED="$(tr -d '\r\n' < "$ROOT/android/release-cert.sha256")"
[[ "$EXPECTED" =~ ^[0-9a-f]{64}$ ]] || { echo "FAIL: invalid pinned fingerprint" >&2; exit 1; }
REPORT="$("$BT/apksigner" verify --print-certs "$APK")"
mapfile -t SIGNERS < <(sed -nE 's/^Signer #[0-9]+ certificate SHA-256 digest: ([0-9a-fA-F]+)$/\1/p' <<<"$REPORT")
if [ "${#SIGNERS[@]}" -ne 1 ] || [ "${SIGNERS[0],,}" != "$EXPECTED" ]; then
  echo "FAIL: APK is not signed by the pinned BLACK WOOF release certificate" >&2
  exit 1
fi
echo "OK:   official BLACK WOOF certificate SHA-256=$EXPECTED"
