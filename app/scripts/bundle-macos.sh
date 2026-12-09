#!/usr/bin/env bash
# Builds a universal (arm64 + x86_64) TaskManager.app and release archives.
#
# Usage: app/scripts/bundle-macos.sh [--skip-build]
#
#   --skip-build      Use binaries already built at
#                     app/target/<target>/release/task-manager (also SKIP_BUILD=1).
#
# Environment:
#   VERSION           Override the version (default: frontend package version from Cargo).
#   SKIP_BUILD=1      Same as --skip-build.
#   CI=true           Make a failed icon generation an error (set by GitHub Actions).
#
# Outputs (in app/dist/):
#   TaskManager.app
#   TaskManager-v<ver>-macos-universal.zip
#   task-manager-v<ver>-macos-universal.tar.gz
#   SHA256SUMS.txt
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
DIST_DIR="$APP_DIR/dist"

BIN_NAME="task-manager"
PACKAGE="frontend"
BUNDLE_NAME="TaskManager.app"
BUNDLE_ID="com.josiahhands.taskmanager"
DISPLAY_NAME="Task Manager"
MIN_MACOS="11.0"
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)

SKIP_BUILD="${SKIP_BUILD:-0}"
for arg in "$@"; do
    case "$arg" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

log()  { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }

cd "$APP_DIR"

# --- version -----------------------------------------------------------------
detect_version() {
    local v=""
    if command -v cargo >/dev/null 2>&1; then
        v="$(cargo metadata --no-deps --format-version 1 --manifest-path "$APP_DIR/Cargo.toml" 2>/dev/null \
            | sed -n "s/.*\"name\":\"$PACKAGE\",\"version\":\"\([^\"]*\)\".*/\1/p" | head -n1 || true)"
    fi
    if [[ -z "$v" ]]; then
        # Fallback: read [workspace.package] version from Cargo.toml.
        v="$(awk '
            /^\[/ { in_ws = ($0 == "[workspace.package]") }
            in_ws && /^version[[:space:]]*=/ { gsub(/.*=[[:space:]]*"|".*/, ""); print; exit }
        ' "$APP_DIR/Cargo.toml")"
    fi
    printf '%s' "$v"
}

VERSION="${VERSION:-$(detect_version)}"
VERSION="${VERSION#v}"
if [[ -z "$VERSION" ]]; then
    echo "error: could not determine version (set VERSION=x.y.z)" >&2
    exit 1
fi
log "Version $VERSION"

# --- build -------------------------------------------------------------------
export MACOSX_DEPLOYMENT_TARGET="$MIN_MACOS"
if [[ "$SKIP_BUILD" != "1" ]]; then
    for t in "${TARGETS[@]}"; do
        log "Building $PACKAGE for $t"
        cargo build --release --locked -p "$PACKAGE" --bin "$BIN_NAME" --target "$t"
    done
else
    log "Skipping build; using existing binaries"
fi

INPUTS=()
for t in "${TARGETS[@]}"; do
    bin="$APP_DIR/target/$t/release/$BIN_NAME"
    if [[ ! -f "$bin" ]]; then
        echo "error: missing $bin (run without --skip-build, or 'rustup target add $t')" >&2
        exit 1
    fi
    INPUTS+=("$bin")
done

# --- universal binary + bundle -----------------------------------------------
rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

UNIVERSAL="$WORK_DIR/$BIN_NAME"
log "Creating universal binary"
lipo -create -output "$UNIVERSAL" "${INPUTS[@]}"
lipo -info "$UNIVERSAL"

APP="$DIST_DIR/$BUNDLE_NAME"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$UNIVERSAL" "$APP/Contents/MacOS/$BIN_NAME"
chmod 755 "$APP/Contents/MacOS/$BIN_NAME"

# Icon: generated at build time. Failures are non-fatal locally but fatal in
# CI (CI=true), so a release can never ship without an icon.
make_icon() {
    local png="$WORK_DIR/icon_1024.png"
    local iconset="$WORK_DIR/AppIcon.iconset"
    command -v swift >/dev/null 2>&1 || { warn "swift not found"; return 1; }
    swift "$SCRIPT_DIR/make-icon.swift" "$png" || return 1
    [[ -s "$png" ]] || return 1
    mkdir -p "$iconset" || return 1
    local sz
    for sz in 16 32 128 256 512; do
        sips -z "$sz" "$sz" "$png" --out "$iconset/icon_${sz}x${sz}.png" >/dev/null || return 1
        sips -z "$((sz * 2))" "$((sz * 2))" "$png" --out "$iconset/icon_${sz}x${sz}@2x.png" >/dev/null || return 1
    done
    iconutil -c icns "$iconset" -o "$APP/Contents/Resources/AppIcon.icns" || return 1
}

ICON_PLIST=""
log "Generating icon"
if make_icon; then
    ICON_PLIST=$'\t<key>CFBundleIconFile</key>\n\t<string>AppIcon</string>'
else
    if [[ "${CI:-}" == "true" ]]; then
        echo "error: icon generation failed (fatal in CI)" >&2
        exit 1
    fi
    warn "icon generation failed; continuing without an icon"
    rm -f "$APP/Contents/Resources/AppIcon.icns"
fi

log "Writing Info.plist"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>$DISPLAY_NAME</string>
	<key>CFBundleExecutable</key>
	<string>$BIN_NAME</string>
${ICON_PLIST}
	<key>CFBundleIdentifier</key>
	<string>$BUNDLE_ID</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>$DISPLAY_NAME</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$VERSION</string>
	<key>CFBundleVersion</key>
	<string>$VERSION</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.utilities</string>
	<key>LSMinimumSystemVersion</key>
	<string>$MIN_MACOS</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSHumanReadableCopyright</key>
	<string>Copyright © 2026 Josiah Hands. MIT License.</string>
</dict>
</plist>
EOF
plutil -lint "$APP/Contents/Info.plist" >/dev/null
printf 'APPL????' > "$APP/Contents/PkgInfo"

# --- sign (ad-hoc) -----------------------------------------------------------
log "Ad-hoc signing"
xattr -cr "$APP"  # drop Finder/provenance xattrs so archives stay clean
codesign --force --deep -s - "$APP"
codesign --verify --deep --strict "$APP"

# --- archives ----------------------------------------------------------------
ZIP_NAME="TaskManager-v$VERSION-macos-universal.zip"
TAR_NAME="$BIN_NAME-v$VERSION-macos-universal.tar.gz"

log "Creating $ZIP_NAME"
(cd "$DIST_DIR" && ditto -c -k --norsrc --noextattr --noacl --keepParent "$BUNDLE_NAME" "$ZIP_NAME")

log "Creating $TAR_NAME"
TAR_STAGE="$WORK_DIR/tar"
mkdir -p "$TAR_STAGE"
cp "$APP/Contents/MacOS/$BIN_NAME" "$TAR_STAGE/$BIN_NAME"
[[ -f "$APP_DIR/LICENSE" ]] && cp "$APP_DIR/LICENSE" "$TAR_STAGE/LICENSE"
(cd "$TAR_STAGE" && COPYFILE_DISABLE=1 tar -czf "$DIST_DIR/$TAR_NAME" *)

log "Writing SHA256SUMS.txt"
(cd "$DIST_DIR" && shasum -a 256 "$ZIP_NAME" "$TAR_NAME" > SHA256SUMS.txt)
cat "$DIST_DIR/SHA256SUMS.txt"

log "Done: $DIST_DIR"
ls -lh "$DIST_DIR"
