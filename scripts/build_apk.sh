#!/usr/bin/env bash
# BLACK WOOF Stage 2 build, no Gradle:
#   cargo -> aapt2 (resources + R.java) -> javac -> d8 -> zip -> zipalign -> apksigner
#
# Needs: ANDROID_HOME, ANDROID_NDK_HOME, Rust with the aarch64-linux-android target, JDK 17+.
# Optional:
#   AUDIT_APK=1      disposable side-by-side build with a separate package and data
#   REPEAT_CHECK=1   build the native library and the dex twice in this run and compare their
#                    SHA-256 (intra-run repeatability of those two files; the APK itself is
#                    NOT compared, so this is not a proof of full APK reproducibility)
#   KEYSTORE_B64     base64 of a .jks (stable signing key); KEYSTORE_PASS (required with it),
#                    KEY_ALIAS. Without it a throw-away key is generated, so every build has a
#                    different signature (uninstall the old build before installing a new one).
# RELEASE_SIGNING=1 embeds the official signer check. RELEASE_UNSIGNED=1 builds only
# its aligned unsigned input so the release workflow can sign in a separate secret-bearing step.
# Signing material is handled by scripts/sign_apk.sh, outside the repository.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
: "${ANDROID_HOME:?ANDROID_HOME is not set}"
: "${ANDROID_NDK_HOME:?ANDROID_NDK_HOME is not set}"

BUILD_TOOLS_VERSION="${BUILD_TOOLS_VERSION:-35.0.0}"
PLATFORM_API="${PLATFORM_API:-35}"
MIN_SDK=28
TARGET_SDK=35
VERSION_CODE=6
VERSION_NAME="1.0.0-rc2"
TARGET="aarch64-linux-android"
APK_NAME="BlackWoof-stage2"
LIB="libblackwoof.so"

BT="$ANDROID_HOME/build-tools/$BUILD_TOOLS_VERSION"
ANDROID_JAR="$ANDROID_HOME/platforms/android-$PLATFORM_API/android.jar"
TOOLCHAIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64"
OUT="$ROOT/build"

export TZ=UTC
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || echo 315532800)}"
export SOURCE_DATE_EPOCH

for tool in "$BT/aapt2" "$BT/d8" "$BT/zipalign" "$BT/apksigner" "$BT/core-lambda-stubs.jar" "$ANDROID_JAR" \
            "$TOOLCHAIN/bin/aarch64-linux-android${MIN_SDK}-clang"; do
  [ -e "$tool" ] || { echo "ERROR: missing $tool"; exit 1; }
done
command -v keytool >/dev/null || { echo "ERROR: keytool (JDK) not on PATH"; exit 1; }

if [ ! -f "$ROOT/Cargo.lock" ]; then
  echo "ERROR: Cargo.lock is required; do not build with floating dependencies." >&2
  exit 1
fi
LOCKED="--locked"

hash_of() { sha256sum "$1" | cut -d' ' -f1; }

build_native() {
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN/bin/aarch64-linux-android${MIN_SDK}-clang"
  local cargo_home="${CARGO_HOME:-$HOME/.cargo}"
  local sysroot
  sysroot="$(rustc --print sysroot)"
  # 16 KB ELF segment alignment (NDK r28+ does it by default; stated explicitly on purpose).
  # remap-path-prefix keeps build machine paths out of the binary (reproducibility).
  export RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384 \
--remap-path-prefix=$ROOT=/blackwoof \
--remap-path-prefix=$cargo_home=/cargo \
--remap-path-prefix=$sysroot=/rustc"
  ( cd "$ROOT" && cargo build --release --target "$TARGET" $LOCKED )
}

build_dex() {
  local dir="$1"
  rm -rf "$dir"
  mkdir -p "$dir/classes" "$dir/dex"
  local sources classes
  sources="$(find "$ROOT/java" "$OUT/generated" -name '*.java' | LC_ALL=C sort)"
  # javac needs the SDK's lambda bootstrap declarations. Only d8's output is packaged.
  # shellcheck disable=SC2086
  javac -source 8 -target 8 -Xlint:-options -encoding UTF-8 \
        -bootclasspath "$BT/core-lambda-stubs.jar:$ANDROID_JAR" -d "$dir/classes" $sources
  classes="$(find "$dir/classes" -name '*.class' | LC_ALL=C sort)"
  # shellcheck disable=SC2086
  "$BT/d8" --release --min-api "$MIN_SDK" --lib "$ANDROID_JAR" --output "$dir/dex" $classes
}

RELEASE_SIGNING="${RELEASE_SIGNING:-0}"
RELEASE_UNSIGNED="${RELEASE_UNSIGNED:-0}"
export RELEASE_SIGNING
if [ "${AUDIT_APK:-0}" = 1 ]; then
  if [ "$RELEASE_SIGNING:$RELEASE_UNSIGNED" != 0:0 ] || [ -n "${KEYSTORE_B64:-}" ]; then
    echo "ERROR: the isolated audit build only accepts a disposable signer." >&2
    exit 1
  fi
  APK_NAME=BlackWoof-audit
fi
case "$RELEASE_SIGNING:$RELEASE_UNSIGNED" in
  0:0|1:0|1:1) ;;
  *) echo "ERROR: invalid release mode" >&2; exit 1 ;;
esac
if [ "$RELEASE_SIGNING:$RELEASE_UNSIGNED" = 1:0 ]; then
  : "${KEYSTORE_B64:?Release requires a permanent keystore}"
  : "${KEYSTORE_PASS:?Release requires a keystore password}"
fi

rm -rf "$OUT"
mkdir -p "$OUT"

echo "== native ($TARGET, release)"
build_native
SO="$ROOT/target/$TARGET/release/$LIB"
cp "$SO" "$OUT/$LIB"

echo "== resources -> R.java"
# Resources and generated Java IDs are built once, before either DEX build.
# The compiled archive contains base resources, not overlays: pass it as an input,
# not with -R (which rejects new resource names unless overlay additions are enabled).
# "-0 arsc": resources.arsc stays uncompressed (required for apps targeting Android 11+).
"$BT/aapt2" compile --dir "$ROOT/res" -o "$OUT/res.zip"
mkdir -p "$OUT/generated"
manifest="$ROOT/android/AndroidManifest.xml"
variant=()
if [ "${AUDIT_APK:-0}" = 1 ]; then
  # Preserve the Java namespace and JNI class names. Only the application ID changes.
  sed 's/android:label="BLACK WOOF"/android:label="BLACK WOOF TEST"/' "$manifest" > "$OUT/AndroidManifest.xml"
  manifest="$OUT/AndroidManifest.xml"
  variant=(--rename-manifest-package com.dzekiwolf.blackwoof.audit)
fi
"$BT/aapt2" link -o "$OUT/base.apk" --java "$OUT/generated" \
  --manifest "$manifest" "${variant[@]}" -I "$ANDROID_JAR" "$OUT/res.zip" -0 arsc \
  --min-sdk-version "$MIN_SDK" --target-sdk-version "$TARGET_SDK" \
  --version-code "$VERSION_CODE" --version-name "$VERSION_NAME"

# The same checked-in public fingerprint is used by the APK verifier and runtime.
CERT="$(tr -d '\r\n' < "$ROOT/android/release-cert.sha256")"
[[ "$CERT" =~ ^[0-9a-f]{64}$ ]] || { echo "ERROR: invalid release certificate fingerprint"; exit 1; }
ENFORCE=false
[ "$RELEASE_SIGNING" = 0 ] || ENFORCE=true
cat > "$OUT/generated/ReleaseIdentity.java" <<EOF
package com.dzekiwolf.blackwoof;
final class ReleaseIdentity {
    static final boolean ENFORCE = $ENFORCE;
    static final String CERT_SHA256 = "$CERT";
    private ReleaseIdentity() {}
}
EOF

echo "== java -> dex"
build_dex "$OUT/java1"

if [ "${REPEAT_CHECK:-0}" = "1" ]; then
  echo "== repeatability check (native library and DEX only): second clean build"
  so1="$(hash_of "$SO")"
  dex1="$(hash_of "$OUT/java1/dex/classes.dex")"
  ( cd "$ROOT" && cargo clean --release --target "$TARGET" $LOCKED )
  build_native
  build_dex "$OUT/java2"
  so2="$(hash_of "$SO")"
  dex2="$(hash_of "$OUT/java2/dex/classes.dex")"
  [ "$so1" = "$so2" ] || { echo "REPEAT FAIL: $LIB differs ($so1 vs $so2)"; exit 1; }
  [ "$dex1" = "$dex2" ] || { echo "REPEAT FAIL: classes.dex differs ($dex1 vs $dex2)"; exit 1; }
  echo "REPEAT OK: $LIB sha256=$so1 (same in both builds of this run)"
  echo "REPEAT OK: classes.dex sha256=$dex1 (same in both builds of this run)"
  echo "REPEAT NOTE: the APK is not compared; this is not full APK reproducibility"
fi

echo "== package"
STAGE="$OUT/stage"
mkdir -p "$STAGE/lib/arm64-v8a"
cp "$OUT/java1/dex/classes.dex" "$STAGE/classes.dex"
cp "$OUT/$LIB" "$STAGE/lib/arm64-v8a/$LIB"
find "$STAGE" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +


cp "$OUT/base.apk" "$OUT/unaligned.apk"
( cd "$STAGE" \
  && zip -q -X -D "$OUT/unaligned.apk" classes.dex \
  && zip -q -X -D -0 "$OUT/unaligned.apk" "lib/arm64-v8a/$LIB" )

# -P 16: page-align the stored .so files for 16 KB devices.
"$BT/zipalign" -f -P 16 4 "$OUT/unaligned.apk" "$OUT/aligned.apk"

if [ "${RELEASE_UNSIGNED:-0}" = 1 ]; then
  echo "RELEASE INPUT OK: $OUT/aligned.apk (unsigned; not for distribution)"
  exit 0
fi
bash "$ROOT/scripts/sign_apk.sh" "$OUT/aligned.apk" "$OUT/$APK_NAME.apk"
echo "BUILD OK: $OUT/$APK_NAME.apk"
