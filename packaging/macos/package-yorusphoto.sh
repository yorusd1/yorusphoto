#!/usr/bin/env bash
# Build and assemble the yorusphoto macOS portable: yorusphoto.app with the Codex runtime inside,
# plus notices, in a folder and a ZIP below dist/. Runs on a Mac only (Apple's linker and codesign).
#
#   dist/<name>/yorusphoto.app         the editor; yorusphoto-cli is inside Contents/MacOS
#   dist/<name>.zip (+ .sha256)        the same folder, zipped with ditto (keeps executable bits)
#
# Usage: packaging/macos/package-yorusphoto.sh [--arch aarch64|x86_64] [--name NAME]
#                                              [--skip-build] [--no-codex]
#
# Inputs (see scripts/yorusphoto/README.md):
#   .toolchain/craft-i18n                       craft-i18n at craft-i18n.rev (required: else English only)
#   .toolchain/codex-latest/<v>-darwin-arm64    from fetch_codex_runtime.py --platform darwin-arm64
#                                               (newest verified one is used; --no-codex skips it)
# Signing: ad hoc (MACOS_SIGN_IDENTITY="-", the default) unless MACOS_SIGN_IDENTITY names a
# Developer ID. Ad hoc copies run on any Mac, but Gatekeeper asks once (docs/yorusphoto-macos.md).
# The script never replaces an existing output folder.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HERE="$ROOT/packaging/macos"
ARCH=aarch64
NAME=""
SKIP_BUILD=0
WITH_CODEX=1
while [[ $# -gt 0 ]]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --name) NAME="$2"; shift 2 ;;
    --skip-build) SKIP_BUILD=1; shift ;;
    --no-codex) WITH_CODEX=0; shift ;;
    -h | --help) sed -n '2,19p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done
case "$ARCH" in
  aarch64) TARGET=aarch64-apple-darwin; PLATFORM=darwin-arm64; LABEL=arm64 ;;
  x86_64) TARGET=x86_64-apple-darwin; PLATFORM=darwin-x64; LABEL=x64 ;;
  *) echo "unknown --arch $ARCH (aarch64 or x86_64)" >&2; exit 2 ;;
esac
[[ "$(uname -s)" = Darwin ]] || { echo "error: build the macOS package on a Mac" >&2; exit 1; }
[[ -n "$NAME" ]] || NAME="yorusphoto-macos-$LABEL-portable"
[[ "$NAME" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "error: --name may use letters, digits, '.', '_' and '-' only" >&2; exit 2; }

DIST="$ROOT/dist"
OUT="$DIST/$NAME"
ZIP="$DIST/$NAME.zip"
if [[ -e "$OUT" || -e "$ZIP" ]]; then
  echo "error: $OUT or its ZIP already exists; choose a fresh --name (existing packages are never removed)" >&2
  exit 1
fi
IDENTITY="${MACOS_SIGN_IDENTITY:--}"
export MACOSX_DEPLOYMENT_TARGET=11.0 # keep in sync with LSMinimumSystemVersion in Info.plist.in
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/yorusphoto-macos}"
VERSION="$(awk '/^\[/{p=($0=="[workspace.package]");next} p&&$1=="version"{gsub(/[" ]/,"",$3);print $3;exit}' "$ROOT/Cargo.toml")"
SHORT_VERSION="${VERSION%%-*}"
BUILD_SHA="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"

# ---- build -------------------------------------------------------------------------------------
if [[ "$SKIP_BUILD" = 0 ]]; then
  # The interface translations: a release without them would be English only.
  if [[ -z "${CRAFT_I18N_DIR:-}" && -d "$ROOT/.toolchain/craft-i18n/locales" ]]; then
    export CRAFT_I18N_DIR="$ROOT/.toolchain/craft-i18n"
  fi
  export CRAFT_I18N_REQUIRED=1
  # Keep the build machine's home and checkout paths out of the shipped binaries.
  flags=(--remap-path-prefix "$HOME=/build-home" --remap-path-prefix "$ROOT=/yorusphoto")
  CARGO_ENCODED_RUSTFLAGS="$(IFS=$'\x1f'; echo "${flags[*]}")"
  export CARGO_ENCODED_RUSTFLAGS
  export PHOTOCRAFT_BUILD_SHA="$BUILD_SHA"
  (cd "$ROOT" && cargo build --release --locked -p photocraft -p photocraft-cli --target "$TARGET")
fi
BIN="$CARGO_TARGET_DIR/$TARGET/release"
for bin in photocraft photocraft-cli; do
  [[ -f "$BIN/$bin" ]] || { echo "error: $BIN/$bin is missing; build without --skip-build" >&2; exit 1; }
done
python3 - "$ROOT/scripts/yorusphoto" "$BIN/photocraft" "$BIN/photocraft-cli" <<'EOF'
import json, sys
sys.path.insert(0, sys.argv[1])
from pathlib import Path
from verify_release_privacy import verify_native_binaries
report = verify_native_binaries(Path(p) for p in sys.argv[2:])
assert report["passed"], "The binaries contain private build paths; rebuild without --skip-build\n" + json.dumps(report, indent=2)
print("==> binaries carry no private build paths")
EOF

# ---- Codex runtime -----------------------------------------------------------------------------
CODEX=""
if [[ "$WITH_CODEX" = 1 ]]; then
  CODEX="$(find "$ROOT/.toolchain/codex-latest" -mindepth 1 -maxdepth 1 -type d -name "*.*.*-$PLATFORM" 2>/dev/null \
    | while read -r d; do [[ -f "$d/distribution-manifest.json" ]] && echo "$d"; done | sort -V | tail -1)"
  if [[ -z "$CODEX" ]]; then
    echo "error: no verified Codex runtime for $PLATFORM; run" >&2
    echo "  python3 scripts/yorusphoto/fetch_codex_runtime.py --version <x.y.z> --platform $PLATFORM" >&2
    echo "or pass --no-codex (the app then uses an installed Codex CLI)" >&2
    exit 1
  fi
  echo "==> bundling Codex from $(basename "$CODEX")"
fi

# ---- yorusphoto.app ----------------------------------------------------------------------------
mkdir -p "$DIST"
mkdir "$OUT"
APP="$OUT/yorusphoto.app"
echo "==> assembling $APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN/photocraft" "$APP/Contents/MacOS/yorusphoto"
cp "$BIN/photocraft-cli" "$APP/Contents/MacOS/yorusphoto-cli"
cp "$ROOT/NOTICE" "$ROOT/ATTRIBUTION.md" "$APP/Contents/Resources/"

# The app icon, from the fork's logo (assets/yorusphoto/logo.png, 1594 px square).
ICONSET="$(mktemp -d)/yorusphoto.iconset"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$ROOT/assets/yorusphoto/logo.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) "$ROOT/assets/yorusphoto/logo.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/yorusphoto.icns"
rm -rf "$(dirname "$ICONSET")"

# Upstream's Info.plist with the fork's name, executable, icon and bundle id. Document type ids
# (ai.storyteller.photocraft.*) are machine names and stay, like the .pcraft format.
sed -e "s/@VERSION@/$VERSION/g" -e "s/@SHORT_VERSION@/$SHORT_VERSION/g" -e "s/@BUILD_SHA@/$BUILD_SHA/g" \
  -e 's|<string>PhotoCraft</string>|<string>yorusphoto</string>|g' \
  -e 's|<string>PhotoCraft Document</string>|<string>yorusphoto Document</string>|g' \
  -e 's|<string>ai.storyteller.photocraft</string>|<string>io.github.yorusd1.yorusphoto</string>|g' \
  "$HERE/Info.plist.in" >"$APP/Contents/Info.plist"
plutil -lint "$APP/Contents/Info.plist"
printf 'APPL????' >"$APP/Contents/PkgInfo"

if [[ -n "$CODEX" ]]; then
  # Contents/Resources/codex: found by codex_update::bundled_runtime_dir(). The runtime's own
  # binaries keep OpenAI's signatures; only the files its manifest lists are copied.
  RUNTIME="$APP/Contents/Resources/codex"
  VENDOR="$CODEX/native/package/vendor/$TARGET"
  mkdir -p "$RUNTIME"
  python3 - "$CODEX/distribution-manifest.json" "$VENDOR" "$RUNTIME" <<'EOF'
import hashlib, json, shutil, sys
from pathlib import Path, PurePosixPath
manifest, vendor, runtime = json.loads(Path(sys.argv[1]).read_text()), Path(sys.argv[2]), Path(sys.argv[3])
assert manifest["target"] == vendor.name, "The runtime manifest is for another platform"
for row in manifest["files"]:
    path = PurePosixPath(row["path"])
    assert not path.is_absolute() and ".." not in path.parts, "Unsafe runtime path"
    source = vendor.joinpath(*path.parts)
    assert not source.is_symlink() and source.is_file(), f"Missing runtime file {path}"
    digest = hashlib.sha256()  # file_digest needs Python 3.11; macOS ships 3.9
    with source.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    assert digest.hexdigest() == row["sha256"], f"Runtime file changed: {path}"
    target = runtime.joinpath(*path.parts)
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, target)
print(f"==> copied {len(manifest['files'])} verified Codex files")
EOF
  cp "$CODEX/distribution-manifest.json" "$RUNTIME/"
  cp "$CODEX/notices/LICENSE" "$CODEX/notices/NOTICE" "$RUNTIME/"
  "$RUNTIME/bin/codex" --version
fi

# Sign inside-out: the nested CLI, the editor, then the bundle (no --deep on the final signature).
sign() {
  local ts=(--timestamp)
  [[ "$IDENTITY" = "-" ]] && ts=(--timestamp=none)
  codesign --force --sign "$IDENTITY" "${ts[@]}" "$@"
}
sign --options runtime --identifier io.github.yorusd1.yorusphoto-cli "$APP/Contents/MacOS/yorusphoto-cli"
sign --options runtime --entitlements "$HERE/entitlements.plist" "$APP/Contents/MacOS/yorusphoto"
sign --options runtime --entitlements "$HERE/entitlements.plist" "$APP"
codesign --verify --strict --verbose=2 "$APP"

# ---- notices and ZIP ---------------------------------------------------------------------------
cp "$ROOT/docs/yorusphoto-macos.md" "$OUT/README.md"
cp "$ROOT/LICENSE-MIT" "$ROOT/LICENSE-APACHE" "$ROOT/NOTICE" "$ROOT/ATTRIBUTION.md" "$OUT/"
mkdir "$OUT/licenses"
licence() { [[ -f "$1" ]] || { echo "error: required licence missing: $1" >&2; exit 1; }; cp "$1" "$OUT/licenses/$2"; }
licence "$ROOT/assets/yorusphoto/LICENSE-brand.txt" yorusphoto-brand.txt
licence "$ROOT/assets/yorusphoto/NOTICE-OpenAI.txt" openai-marks.txt
licence "$ROOT/assets/yorusphoto/NOTICE-YorusAi-Direct.txt" yorusai-direct.txt
licence "$ROOT/docs/brand/LICENSE-brand.txt" artcraft-brand.txt
licence "$ROOT/assets/app-icon/LICENSE.txt" photocraft-app-icon.txt
licence "$ROOT/assets/icons/LICENSE-lucide.txt" lucide-icons.txt
licence "$ROOT/assets/icons/LICENSE-noun-magnetic-lasso.txt" noun-magnetic-lasso.txt
licence "$ROOT/assets/icons/LICENSE-symmetry-axes.txt" symmetry-icons.txt
licence "$ROOT/assets/dict/LICENSE-SCOWL.txt" scowl-dictionary.txt
licence "$ROOT/assets/fonts/OFL-Inter.txt" OFL-Inter.txt
licence "$ROOT/assets/fonts/OFL-JetBrainsMono.txt" OFL-JetBrainsMono.txt
# egui's bundled fonts, from the pinned egui checkout Cargo fetched.
EGUI_REV="$(sed -n 's|.*storytold/egui.git?rev=\([0-9a-f]\{7\}\).*|\1|p' "$ROOT/Cargo.lock" | head -1)"
EGUI_FONTS="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/git/checkouts/egui-*/"$EGUI_REV"*/crates/epaint_default_fonts/fonts 2>/dev/null | head -1)"
[[ -n "$EGUI_FONTS" ]] || { echo "error: cannot find egui's font licences (epaint_default_fonts)" >&2; exit 1; }
licence "$EGUI_FONTS/Hack-Regular.txt" egui-Hack-Regular.txt
licence "$EGUI_FONTS/OFL.txt" egui-NotoEmoji-OFL.txt
licence "$EGUI_FONTS/UFL.txt" egui-Ubuntu-UFL.txt
licence "$EGUI_FONTS/emoji-icon-font-mit-license.txt" egui-emoji-icon-font-MIT.txt

echo "==> building $ZIP"
(cd "$DIST" && ditto -c -k --sequesterRsrc --keepParent "$NAME" "$ZIP")
(cd "$DIST" && shasum -a 256 "$NAME.zip" >"$NAME.zip.sha256")
"$APP/Contents/MacOS/yorusphoto-cli" --version
ls -lh "$ZIP"
cat "$ZIP.sha256"
