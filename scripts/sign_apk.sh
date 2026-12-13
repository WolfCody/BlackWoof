#!/usr/bin/env bash
# Sign an aligned APK. No Cargo/JDK compilation runs in the secret-bearing release step.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INPUT="${1:?aligned APK required}"
OUTPUT="${2:?output APK required}"
: "${ANDROID_HOME:?ANDROID_HOME is not set}"
BT="$ANDROID_HOME/build-tools/${BUILD_TOOLS_VERSION:-35.0.0}"
MIN_SDK=28
SIGN_DIR=""
cleanup() {
  if [ -n "$SIGN_DIR" ]; then rm -rf "$SIGN_DIR"; fi
}
trap cleanup EXIT
[ -f "$INPUT" ] || { echo "ERROR: missing aligned input"; exit 1; }
[ "$INPUT" != "$OUTPUT" ] || { echo "ERROR: output equals input"; exit 1; }
# Never overwrite an existing signed file with an unverified candidate.
[ ! -e "$OUTPUT" ] || { echo "ERROR: output already exists"; exit 1; }
case "${RELEASE_SIGNING:-0}" in 0|1) ;; *) exit 1 ;; esac
echo "== sign"
SIGN_DIR="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/blackwoof-sign.XXXXXX")"
chmod 700 "$SIGN_DIR"
case "$SIGN_DIR" in
  "$ROOT"|"$ROOT"/*) echo "ERROR: signing directory is inside the repository"; exit 1 ;;
esac
KS="$SIGN_DIR/signing.jks"
KEY_ALIAS="${KEY_ALIAS:-blackwoof}"
if [ "${RELEASE_SIGNING:-0}" = 1 ]; then
  : "${KEYSTORE_B64:?Release requires a permanent keystore}"
  : "${KEYSTORE_PASS:?Release requires a keystore password}"
fi
if [ -n "${KEYSTORE_B64:-}" ]; then
  [ -n "${KEYSTORE_PASS:-}" ] || { echo "ERROR: KEYSTORE_PASS is required together with KEYSTORE_B64"; exit 1; }
  ( umask 077; printf '%s' "$KEYSTORE_B64" | base64 -d > "$KS" )
  export BW_KS_PASS="$KEYSTORE_PASS"
else
  # Throw-away key with a random password. Passwords go to the tools through the environment,
  # never on a command line and never to the log.
  export BW_KS_PASS="$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  if ! keytool -genkeypair -keystore "$KS" -storepass:env BW_KS_PASS -keypass:env BW_KS_PASS \
      -alias "$KEY_ALIAS" -keyalg RSA -keysize 2048 -validity 10000 \
      -dname "CN=BLACK WOOF test build" > /dev/null 2> "$SIGN_DIR/keytool.err"; then
    echo "ERROR: keytool failed:"
    cat "$SIGN_DIR/keytool.err"
    exit 1
  fi
fi
"$BT/apksigner" sign --ks "$KS" --ks-pass env:BW_KS_PASS --key-pass env:BW_KS_PASS \
  --ks-key-alias "$KEY_ALIAS" --min-sdk-version "$MIN_SDK" \
  --v4-signing-enabled false --out "$SIGN_DIR/signed.apk" "$INPUT"
"$BT/apksigner" verify --verbose "$SIGN_DIR/signed.apk"
if [ "${RELEASE_SIGNING:-0}" = 1 ]; then
  bash "$ROOT/scripts/verify_release_cert.sh" "$SIGN_DIR/signed.apk"
fi
mv "$SIGN_DIR/signed.apk" "$OUTPUT"
# Remove the key as early as possible; the EXIT trap remains the safety net.
rm -rf "$SIGN_DIR"
SIGN_DIR=""
unset BW_KS_PASS

