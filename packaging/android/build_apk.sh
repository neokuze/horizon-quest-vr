#!/usr/bin/env bash
# Builds target/android/horizon.apk (arm64-v8a and armeabi-v7a; HORIZON_ABIS picks). Signed with $HORIZON_KEYSTORE if set, else the debug key. See ANDROID.md.
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}"
NDK="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -n1)}"
export ANDROID_NDK_HOME="$NDK"
BT="$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -n1)"
PLATFORM="$ANDROID_HOME/platforms/android-35/android.jar"
PROFILE="${PROFILE:-fast}"
# The release the APK is (the manifest's versionName), so the game names it in its log and
# reports (horizon-core release.rs) instead of the crate's version.
export HORIZON_VERSION="${HORIZON_VERSION:-$(sed -n 's/.*android:versionName="\([^"]*\)".*/\1/p' packaging/android/AndroidManifest.xml)}"
OUT=target/android
rm -rf "$OUT/stage" && mkdir -p "$OUT/stage/lib"
# 32-bit ARM too, for the phones that run a 32-bit Android (Redmi 9A and the like).
ABIS="${HORIZON_ABIS:-arm64-v8a armeabi-v7a}"
if [[ " $ABIS " == *" arm64-v8a "* ]]; then
  # The exporters compile on the host against local pinned jars. Package only Horizon's
  # classes, their manifest and the sources used to verify the bundle key.
  cargo build --release --locked -p horizon-prepare --bin horizon-prepare
  BUNDLE=$("${CARGO_TARGET_DIR:-target}/release/horizon-prepare" compile-exporters --root "$PWD" | tail -1)
  python3 - "$BUNDLE" "$OUT/horizon-exporters.zip" <<'PYZIP'
import json, pathlib, sys, zipfile
bundle = pathlib.Path(sys.argv[1])
manifest = bundle / "manifest.json"
sources = pathlib.Path("mods/horizon/src/test/java/dev/horizonlab/parity")
with zipfile.ZipFile(sys.argv[2], "w", zipfile.ZIP_DEFLATED) as archive:
    archive.write(manifest, "exporters/manifest.json")
    for name in json.loads(manifest.read_text())["classes"]:
        parts = pathlib.PurePosixPath(name).parts
        if (parts[0] not in ("client", "server") or parts[1:4] != ("dev", "horizonlab", "parity")
                or ".." in parts or not name.endswith(".class")):
            raise SystemExit(f"Unexpected exporter class {name!r}")
        archive.write(bundle / name, f"exporters/{name}")
    archive.write("research-lock.json")
    for source in sorted(sources.rglob("*.java")):
        archive.write(source)
PYZIP
fi
RUST_PROFILE_DIR="$PROFILE"
[ "$PROFILE" != dev ] || RUST_PROFILE_DIR=debug
for ABI in $ABIS; do
  cargo ndk -t "$ABI" -P 26 -o "$OUT/jni" build -p horizon-android --profile "$PROFILE" ${CARGO_FLAGS:-}
  mkdir -p "$OUT/stage/lib/$ABI"
  "$NDK"/toolchains/llvm/prebuilt/*/bin/llvm-strip -o "$OUT/stage/lib/$ABI/libhorizon.so" "$OUT/jni/$ABI/libhorizon.so"
  if [ "$ABI" = arm64-v8a ]; then
    cargo ndk -t "$ABI" -P 26 build --locked -p horizon-prepare --bins --profile "$PROFILE"
    for bin in horizon-java horizon-prepare; do
      "$NDK"/toolchains/llvm/prebuilt/*/bin/llvm-strip \
        -o "$OUT/jni/$ABI/lib${bin/-/}.so" \
        "${CARGO_TARGET_DIR:-target}/aarch64-linux-android/$RUST_PROFILE_DIR/$bin"
      cp "$OUT/jni/$ABI/lib${bin/-/}.so" "$OUT/stage/lib/$ABI/"
    done
  fi
done
# HorizonActivity (the soft keyboard bridge) -> classes.dex.
rm -rf "$OUT/java" && mkdir -p "$OUT/java/classes"
"${JAVAC:-javac}" --release 8 -nowarn -classpath "$PLATFORM" -d "$OUT/java/classes" \
  $(find packaging/android/java -name '*.java')
"$BT/d8" --min-api 26 --lib "$PLATFORM" --output "$OUT/java" $(find "$OUT/java/classes" -name '*.class')
rm -rf "$OUT/res" && mkdir -p "$OUT/res"
"$BT/aapt2" compile --dir packaging/android/res -o "$OUT/res/res.zip"
"$BT/aapt2" link -o "$OUT/unaligned.apk" --manifest packaging/android/AndroidManifest.xml -I "$PLATFORM" \
  --min-sdk-version 26 --target-sdk-version 35 -A packaging/android/assets "$OUT/res/res.zip"
python3 - "$OUT" $ABIS <<'PY'
import pathlib, sys, zipfile
out = sys.argv[1]
with zipfile.ZipFile(f"{out}/unaligned.apk", "a", zipfile.ZIP_DEFLATED) as z:
    z.write(f"{out}/java/classes.dex", "classes.dex")
    if "arm64-v8a" in sys.argv[2:]:
        z.write(f"{out}/horizon-exporters.zip", "assets/horizon-exporters.zip", zipfile.ZIP_STORED)
    for abi in sys.argv[2:]:
        for lib in sorted(pathlib.Path(f"{out}/stage/lib/{abi}").glob("*.so")):
            z.write(lib, f"lib/{abi}/{lib.name}")
PY
"$BT/zipalign" -f -p 4 "$OUT/unaligned.apk" "$OUT/aligned.apk"
if [ -n "${HORIZON_KEYSTORE:-}" ] && [ -f "$HORIZON_KEYSTORE" ]; then
  : "${HORIZON_KEYSTORE_PASS:?set HORIZON_KEYSTORE_PASS for $HORIZON_KEYSTORE}"
  SIGN=(--ks "$HORIZON_KEYSTORE" --ks-pass env:HORIZON_KEYSTORE_PASS --key-pass env:HORIZON_KEYSTORE_PASS)
  [ -n "${HORIZON_KEY_ALIAS:-}" ] && SIGN+=(--ks-key-alias "$HORIZON_KEY_ALIAS")
else
  echo "HORIZON_KEYSTORE not set: signing with the debug key" >&2
  KS="$HOME/.android/debug.keystore"
  if [ ! -f "$KS" ]; then
    mkdir -p "$(dirname "$KS")"
    keytool -genkeypair -keystore "$KS" -storepass android -keypass android -alias androiddebugkey \
      -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug,O=Android,C=US"
  fi
  SIGN=(--ks "$KS" --ks-pass pass:android --key-pass pass:android)
fi
"$BT/apksigner" sign "${SIGN[@]}" --v1-signing-enabled true --v2-signing-enabled true --v3-signing-enabled true \
  --out "$OUT/horizon.apk" "$OUT/aligned.apk"
rm -f "$OUT/unaligned.apk" "$OUT/aligned.apk" "$OUT/horizon.apk.idsig"
ls -l "$OUT/horizon.apk"
