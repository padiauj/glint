#!/bin/sh
# Build dist/Glint.app and dist/Glint-macos.zip, the asset the app's
# self-updater downloads. The bundle holds the GUI and the `glint` CLI.
#
# Builds a universal binary (Apple silicon and Intel) by default; set
# GLINT_TARGETS="aarch64-apple-darwin" for a quicker single-architecture build.
#
#   SIGN_IDENTITY                             codesign identity, e.g. "Developer ID Application: … (TEAMID)";
#                                             default "-" (ad-hoc, for local builds)
#   NOTARY_KEY, NOTARY_KEY_ID, NOTARY_ISSUER  App Store Connect API key (.p8 file); when set, the app is
#                                             notarized and the ticket stapled to it
#
# Installed apps only accept updates signed with Glint's Developer ID (crates/glint-gui/src/update.rs).
set -eu
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
targets=${GLINT_TARGETS:-"aarch64-apple-darwin x86_64-apple-darwin"}

for target in $targets; do
    cargo build --release --locked -p glint-gui -p glint-cli --target "$target"
done

app=dist/Glint.app
rm -rf dist
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for bin in glint-gui glint; do
    inputs=""
    for target in $targets; do inputs="$inputs target/$target/release/$bin"; done
    # shellcheck disable=SC2086 # one path per target
    lipo -create -output "$app/Contents/MacOS/$bin" $inputs
done
sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
cp assets/Glint.icns "$app/Contents/Resources/Glint.icns"

# The CLI first, as nested code, then the bundle that seals it. Notarization
# requires the hardened runtime and a secure timestamp.
identity=${SIGN_IDENTITY:--}
set -- --force --sign "$identity"
if [ "$identity" != "-" ]; then set -- "$@" --options runtime --timestamp; fi
codesign "$@" "$app/Contents/MacOS/glint"
codesign "$@" "$app"
codesign --verify --deep --strict "$app"

if [ -n "${NOTARY_KEY:-}" ]; then
    ditto -c -k --keepParent "$app" dist/notarize.zip
    xcrun notarytool submit dist/notarize.zip --key "$NOTARY_KEY" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER" --wait
    rm dist/notarize.zip
    xcrun stapler staple "$app"
    spctl --assess --type execute --verbose "$app"
fi

ditto -c -k --keepParent "$app" dist/Glint-macos.zip
echo "Built $app and dist/Glint-macos.zip (version $version)"
