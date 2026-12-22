#!/bin/sh
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
unset CDPATH
src=$(cd "$(dirname "$0")" && pwd -P)

usage() {
    cat <<'EOF'
Usage:
  apps/macos/package.sh check
  apps/macos/package.sh build PATH/union-client-macos EXPECTED_SHA256 OUTPUT_DIRECTORY [--interactive-test PEER_JSON | --interactive-desktop PEER_JSON]

check: lint the script/plist, type-check AppKit and run offline launcher and child IPC checks.
build: package an already validated Apple Silicon client, preserving its ad-hoc signature.
       Supply the lowercase SHA-256 from validation. OUTPUT_DIRECTORY/Union.app must not exist.
       Both interactive options embed public peer settings from a JSON file. Keep this app local.
       --interactive-test uses temporary display settings.
       --interactive-desktop saves viewer settings and enables confirmed reconnect.
Neither command launches Union, connects to a host, installs software or provisions an identity.
EOF
}

fail() { printf '%s\n' "$1" >&2; exit 1; }
compile() {
    xcrun --sdk macosx swiftc -target arm64-apple-macosx14.4 -swift-version 6 \
        -warnings-as-errors -parse-as-library "$src/Session.swift" "$@"
}

case "${1:-}" in
    check) [ "$#" -eq 1 ] || { usage >&2; exit 2; } ;;
    build)
        case "$#:${5:-}" in
            4:|6:--interactive-test|6:--interactive-desktop) ;;
            *) usage >&2; exit 2 ;;
        esac
        ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

sh -n "$src/package.sh"
plutil -lint "$src/Info.plist"
if [ "$1" = check ]; then
    stage=$(mktemp -d "${TMPDIR:-/tmp}/union-check.XXXXXXXX")
    trap 'rm -rf "$stage"' EXIT
    compile -typecheck "$src/Union.swift"
    xcrun --sdk macosx swiftc -typecheck "$src/../icon.swift"
    compile -D LAUNCHER_CHECKS "$src/Union.swift" "$src/Checks.swift" -o "$stage/checks"
    "$stage/checks"
    exit 0
fi

client=$2
expected=$3
out=$4
[ "${client##*/}" = union-client-macos ] && [ -f "$client" ] && [ ! -L "$client" ] && [ -x "$client" ] \
    || fail 'Supply the validated union-client-macos executable, not a symlink.'
[ -n "$out" ] || fail 'An output directory is required.'
case "$client" in /*) ;; *) client=$PWD/$client ;; esac
case "$out" in /*) ;; *) out=$PWD/$out ;; esac
mkdir -p "$out"
destination=$out/Union.app
[ ! -e "$destination" ] && [ ! -L "$destination" ] || fail 'Union.app already exists; choose a fresh output directory.'
stage=$(mktemp -d "$out/.union-build.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
app=$stage/Union.app
bin=$app/Contents/MacOS
viewer=$bin/union-client-macos
mkdir -p "$bin" "$app/Contents/Resources"
xcrun --sdk macosx swift "$src/../icon.swift" "$stage"
iconutil -c icns -o "$app/Contents/Resources/Union.icns" "$stage/Union.iconset"
install -m 755 "$client" "$viewer"
digest=$(shasum -a 256 < "$viewer")
[ "${digest%% *}" = "$expected" ] || fail 'Client digest does not match the validation receipt.'
case "$(file -b "$viewer")" in
    'Mach-O 64-bit executable arm64'*) ;;
    *) fail 'Expected a native Apple Silicon Mach-O executable.' ;;
esac
codesign --verify --strict "$viewer"
codesign -dv "$viewer" 2>&1 | grep -q '^Signature=adhoc$' || fail 'Expected an ad-hoc signed client.'
cp "$src/Info.plist" "$app/Contents/Info.plist"
plutil -insert UnionViewerSHA256 -string "$expected" "$app/Contents/Info.plist"
if [ "$#" -eq 6 ]; then
    info="$app/Contents/Info.plist"
    if [ "$5" = --interactive-desktop ]; then
        plutil -insert UnionInteractiveDesktop -bool true "$info"
    fi
    plutil -insert UnionInteractiveTestPeer -dictionary "$info"
    for key in host port local certificate pin placement; do
        value=$(plutil -extract "$key" raw -expect string -o - -- "$6")
        plutil -insert "UnionInteractiveTestPeer.$key" -string "$value" "$info"
    done
fi
compile -O "$src/Union.swift" -o "$bin/Union"
codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict --deep "$app"
cmp "$client" "$viewer"
mv "$app" "$destination"
printf 'Built %s\n' "$destination"
