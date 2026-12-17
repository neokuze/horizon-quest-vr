#!/usr/bin/env bash
# Builds target/android/horizon.apk (arm64-v8a and armeabi-v7a; HORIZON_ABIS picks; HORIZON_VR=1 builds Quest/OpenXR VR;
# HORIZON_PACKAGE renames the app, HORIZON_VERSION_CODE/HORIZON_VERSION_NAME set its version, HORIZON_EXPORTERS_ZIP
# packages a prebuilt exporter bundle). Signed with $HORIZON_KEYSTORE if set, else the debug key. See ANDROID.md.
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}"
NDK="${ANDROID_NDK_HOME:-$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -n1)}"
export ANDROID_NDK_HOME="$NDK"
BT="$(ls -d "$ANDROID_HOME"/build-tools/* | sort -V | tail -n1)"
PLATFORM="$ANDROID_HOME/platforms/android-35/android.jar"
PROFILE="${PROFILE:-fast}"
VR="${HORIZON_VR:-0}"
OPENXR_LOADER_VERSION="1.1.65"
OPENXR_LOADER_URL="https://repo1.maven.org/maven2/org/khronos/openxr/openxr_loader_for_android/${OPENXR_LOADER_VERSION}/openxr_loader_for_android-${OPENXR_LOADER_VERSION}.aar"
OPENXR_LOADER_SHA256="a298c326085b09181c85235fb04d37510939bd30938ed4322c093c09780e8643"
OPENXR_LOADER_SO_SHA256="49a3cb45735a23e596711ba3127e407cd34a0ce2ed09dbd4f1d1839006b96d0f"
# The release the APK is (the manifest's versionName), so the game names it in its log and
# reports (horizon-core release.rs) instead of the crate's version.
export HORIZON_VERSION="${HORIZON_VERSION:-$(sed -n 's/.*android:versionName="\([^"]*\)".*/\1/p' packaging/android/AndroidManifest.xml)}"
OUT=target/android
rm -rf "$OUT/stage" && mkdir -p "$OUT/stage/lib"
# 32-bit ARM too, for the phones that run a 32-bit Android (Redmi 9A and the like).
# Quest/OpenXR VR builds default to arm64-v8a.
if [ "$VR" = "1" ]; then
  ABIS="${HORIZON_ABIS:-arm64-v8a}"
  if [[ " $ABIS " != *" arm64-v8a "* ]]; then
    echo "HORIZON_VR=1 requires arm64-v8a in HORIZON_ABIS (got: $ABIS)" >&2
    exit 1
  fi
else
  ABIS="${HORIZON_ABIS:-arm64-v8a armeabi-v7a}"
fi
MANIFEST=packaging/android/AndroidManifest.xml
if [ "$VR" = "1" ]; then
  OPENXR_CACHE_DIR="${HORIZON_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/horizon}/openxr"
  OPENXR_AAR="$OPENXR_CACHE_DIR/openxr_loader_for_android-${OPENXR_LOADER_VERSION}.aar"
  mkdir -p "$OPENXR_CACHE_DIR"
  if [ ! -f "$OPENXR_AAR" ] || [ "$(sha256sum "$OPENXR_AAR" | awk '{print $1}')" != "$OPENXR_LOADER_SHA256" ]; then
    TMP_AAR="${OPENXR_AAR}.tmp.$$"
    trap 'rm -f "$TMP_AAR"' EXIT
    curl -fsSL -o "$TMP_AAR" "$OPENXR_LOADER_URL"
    ACTUAL_SHA="$(sha256sum "$TMP_AAR" | awk '{print $1}')"
    if [ "$ACTUAL_SHA" != "$OPENXR_LOADER_SHA256" ]; then
      echo "OpenXR loader AAR sha256 mismatch: expected $OPENXR_LOADER_SHA256, got $ACTUAL_SHA" >&2
      exit 1
    fi
    mv "$TMP_AAR" "$OPENXR_AAR"
    trap - EXIT
  fi
  mkdir -p "$OUT/stage/lib/arm64-v8a"
  python3 - "$OPENXR_AAR" "$OUT/stage/lib/arm64-v8a/libopenxr_loader.so" "$OUT/stage/OPENXR-LOADER-LICENSE.txt" "$OPENXR_LOADER_SO_SHA256" <<'PYXR'
import hashlib, pathlib, sys, zipfile
aar, out_so, out_lic, expected_so_sha = sys.argv[1:5]
with zipfile.ZipFile(aar, "r") as z:
    so_bytes = z.read("jni/arm64-v8a/libopenxr_loader.so")
    actual = hashlib.sha256(so_bytes).hexdigest()
    if actual != expected_so_sha:
        raise SystemExit(f"libopenxr_loader.so sha256 mismatch: expected {expected_so_sha}, got {actual}")
    pathlib.Path(out_so).write_bytes(so_bytes)
    pathlib.Path(out_lic).write_bytes(z.read("META-INF/LICENSE"))
PYXR
  MANIFEST="$OUT/AndroidManifest.vr.xml"
  python3 - packaging/android/AndroidManifest.xml "$MANIFEST" <<'PYMANIFEST'
import sys, xml.etree.ElementTree as ET

ANDROID = "http://schemas.android.com/apk/res/android"
def attr(name):
    return f"{{{ANDROID}}}{name}"

ET.register_namespace("android", ANDROID)
tree = ET.parse(sys.argv[1])
root = tree.getroot()
app = root.find("application")
if app is None:
    raise SystemExit("AndroidManifest.xml: missing <application>")

app_idx = list(root).index(app)

for perm in (
    "org.khronos.openxr.permission.OPENXR",
    "org.khronos.openxr.permission.OPENXR_SYSTEM",
):
    root.insert(app_idx, ET.Element("uses-permission", {attr("name"): perm}))
    app_idx += 1

root.insert(app_idx, ET.Element("uses-feature", {
    attr("name"): "android.hardware.vr.headtracking",
    attr("required"): "false",
    attr("version"): "1",
}))
app_idx += 1
# Meta's system keyboard over the immersive game (chat, signs, commands).
root.insert(app_idx, ET.Element("uses-feature", {
    attr("name"): "oculus.software.overlay_keyboard",
    attr("required"): "false",
}))
app_idx += 1

queries = ET.Element("queries")
ET.SubElement(queries, "provider", {
    attr("authorities"): "org.khronos.openxr.runtime_broker;org.khronos.openxr.system_runtime_broker",
})
for action in (
    "org.khronos.openxr.OpenXRRuntimeService",
    "org.khronos.openxr.OpenXRApiLayerService",
):
    intent = ET.SubElement(queries, "intent")
    ET.SubElement(intent, "action", {attr("name"): action})
root.insert(app_idx, queries)

app.insert(0, ET.Element("meta-data", {
    attr("name"): "com.oculus.supportedDevices",
    attr("value"): "quest2|questpro|quest3|quest3s",
}))

horizon = None
for act in app.findall("activity"):
    if act.get(attr("name")) == ".HorizonActivity":
        horizon = act
        break
if horizon is None:
    raise SystemExit("AndroidManifest.xml: missing .HorizonActivity")

horizon.set(attr("exported"), "true")
horizon.set(attr("screenOrientation"), "landscape")
horizon.set(attr("resizeableActivity"), "false")

ET.SubElement(horizon, "meta-data", {
    attr("name"): "com.oculus.vr.focusaware",
    attr("value"): "true",
})
flt = ET.SubElement(horizon, "intent-filter")
ET.SubElement(flt, "action", {attr("name"): "android.intent.action.MAIN"})
ET.SubElement(flt, "category", {attr("name"): "com.oculus.intent.category.VR"})
ET.SubElement(flt, "category", {attr("name"): "org.khronos.openxr.intent.category.IMMERSIVE_HMD"})

ET.indent(tree, space="    ")
tree.write(sys.argv[2], encoding="utf-8", xml_declaration=True)
PYMANIFEST
fi
if [[ " $ABIS " == *" arm64-v8a "* ]] && [ -n "${HORIZON_EXPORTERS_ZIP:-}" ]; then
  # CI has no pinned jars: a bundle compiled before (only Horizon's classes, their manifest
  # and sources; packaging/android/prebuilt/README.md).
  cp "$HORIZON_EXPORTERS_ZIP" "$OUT/horizon-exporters.zip"
elif [[ " $ABIS " == *" arm64-v8a "* ]]; then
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
ANDROID_CARGO_FLAGS=()
[ "$VR" != "1" ] || ANDROID_CARGO_FLAGS+=(--features vr)
for ABI in $ABIS; do
  cargo ndk -t "$ABI" -P 26 -o "$OUT/jni" build -p horizon-android --profile "$PROFILE" \
    ${ANDROID_CARGO_FLAGS[@]+"${ANDROID_CARGO_FLAGS[@]}"} ${CARGO_FLAGS:-}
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
# HORIZON_PACKAGE: another application id (Horizon Quest's releases), its providers renamed with it,
# so it installs beside Horizon.
LINK_FLAGS=()
if [ -n "${HORIZON_PACKAGE:-}" ]; then
  sed "s/android:authorities=\"dev\.horizonlab\.horizon\./android:authorities=\"$HORIZON_PACKAGE./g" \
    "$MANIFEST" > "$OUT/AndroidManifest.renamed.xml"
  MANIFEST="$OUT/AndroidManifest.renamed.xml"
  LINK_FLAGS+=(--rename-manifest-package "$HORIZON_PACKAGE")
fi
# HORIZON_VERSION_CODE: the release's versionCode (Android installs only a higher one over it).
[ -z "${HORIZON_VERSION_CODE:-}" ] || LINK_FLAGS+=(--version-code "$HORIZON_VERSION_CODE")
[ -z "${HORIZON_VERSION_NAME:-}" ] || LINK_FLAGS+=(--version-name "$HORIZON_VERSION_NAME")
[ -z "${HORIZON_VERSION_CODE:-}${HORIZON_VERSION_NAME:-}" ] || LINK_FLAGS+=(--replace-version)
"$BT/aapt2" link -o "$OUT/unaligned.apk" --manifest "$MANIFEST" -I "$PLATFORM" ${LINK_FLAGS[@]+"${LINK_FLAGS[@]}"} \
  --min-sdk-version 26 --target-sdk-version 35 -A packaging/android/assets "$OUT/res/res.zip"
python3 - "$OUT" "$VR" $ABIS <<'PY'
import pathlib, sys, zipfile
out, vr = sys.argv[1], sys.argv[2] == "1"
abis = sys.argv[3:]
with zipfile.ZipFile(f"{out}/unaligned.apk", "a", zipfile.ZIP_DEFLATED) as z:
    z.write(f"{out}/java/classes.dex", "classes.dex")
    if "arm64-v8a" in abis:
        z.write(f"{out}/horizon-exporters.zip", "assets/horizon-exporters.zip", zipfile.ZIP_STORED)
    if vr:
        z.write("packaging/android/OPENXR-LOADER-NOTICE.txt", "assets/licenses/OPENXR-LOADER-NOTICE.txt")
        z.write(f"{out}/stage/OPENXR-LOADER-LICENSE.txt", "assets/licenses/OPENXR-LOADER-LICENSE.txt")
    for abi in abis:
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
