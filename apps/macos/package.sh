#!/bin/sh
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
export LC_ALL=C
unset CDPATH
src=$(cd "$(dirname "$0")" && pwd -P)
. "$src/release-checks.sh"

usage() {
    cat <<'EOF'
Usage:
  apps/macos/package.sh check
  apps/macos/package.sh build PATH/union-client-macos EXPECTED_SHA256 OUTPUT_DIRECTORY [--interactive-test PEER_JSON | --interactive-desktop PEER_JSON]
  apps/macos/package.sh build-release PATH/union-client-macos EXPECTED_SHA256 OUTPUT_DIRECTORY IDENTITY_SHA1 TEAM_ID
  apps/macos/package.sh verify-release PATH/Union.app TEAM_ID
  apps/macos/package.sh verify-update PATH/Union.app TEAM_ID INSTALLED_APP

check: lint the scripts/plist, type-check AppKit and run offline AppKit launcher and child IPC checks.
build: package an ad-hoc signed development app. Keep any embedded peer build local.
build-release: opt in to Developer ID signing with the selected certificate and secure timestamp.
               Builds a candidate only; notarization and stapling are separate steps.
Both builds require the validated client SHA-256 and a fresh output path.
verify-release: check the pinned publisher, notarization and bundle integrity.
verify-update: also require a compatible, strictly newer version and build.
None of these commands launches Union, connects to a peer or installs software.
EOF
}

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
    build-release) [ "$#" -eq 6 ] || { usage >&2; exit 2; } ;;
    verify-release) [ "$#" -eq 3 ] || { usage >&2; exit 2; } ;;
    verify-update) [ "$#" -eq 4 ] || { usage >&2; exit 2; } ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

if [ "$1" = verify-release ] || [ "$1" = verify-update ]; then
    candidate=$2
    case "$candidate" in /*) ;; *) candidate=$PWD/$candidate ;; esac
    requirement=$(apple_requirement "$3") || exit 1
    check_signed_bundle "$candidate" "$requirement"
    release_version=$(bundle_value "$candidate" CFBundleShortVersionString) || fail 'Missing release version.'
    release_build=$(bundle_value "$candidate" CFBundleVersion) || fail 'Missing release build.'
    if [ "$1" = verify-update ]; then
        installed=$4
        case "$installed" in /*) ;; *) installed=$PWD/$installed ;; esac
        check_upgrade "$release_version" "$release_build" "$installed"
    else
        version_key "$release_version" "$release_build" >/dev/null || exit 1
    fi
    xcrun stapler validate "$candidate" || fail 'Union release does not have a valid stapled notary ticket.'
    syspolicy_check distribution "$candidate" || fail 'macOS distribution assessment rejected Union.'
    printf 'Verified Union %s (%s): %s\n' "$release_version" "$release_build" "$candidate"
    exit 0
fi

plutil -lint "$src/Info.plist"
if [ "$1" = check ]; then
    for script in package.sh release-checks.sh package-checks.sh; do
        sh -n "$src/$script"
    done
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
case "$expected" in *[!a-f0-9]*) fail 'Expected a lowercase validation SHA-256.' ;; esac
[ "${#expected}" -eq 64 ] || fail 'Expected a 64-hex lowercase validation SHA-256.'
if [ "$1" = build-release ]; then
    identity=$5
    case "$identity" in *[!0-9A-Fa-f]*) fail 'Expected the signing certificate SHA-1 selector.' ;; esac
    [ "${#identity}" -eq 40 ] || fail 'Expected the 40-hex signing certificate SHA-1 selector.'
    requirement=$(apple_requirement "$6") || exit 1
fi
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
install -m 755 "$client" "$viewer"
[ "$(sha256 "$viewer")" = "$expected" ] || fail 'Client digest does not match the validation receipt.'
case "$(file -b "$viewer")" in
    'Mach-O 64-bit executable arm64'*) ;;
    *) fail 'Expected a native Apple Silicon Mach-O executable.' ;;
esac
codesign --verify --strict "$viewer"
codesign -dv "$viewer" 2>&1 | grep -q '^Signature=adhoc$' || fail 'Expected an ad-hoc signed client.'
xcrun --sdk macosx swift "$src/../icon.swift" "$stage"
iconutil -c icns -o "$app/Contents/Resources/Union.icns" "$stage/Union.iconset"
info=$app/Contents/Info.plist
cp "$src/Info.plist" "$info"
if [ "$1" = build-release ]; then
    codesign --force --sign "$identity" --options runtime --timestamp "$viewer"
    check_developer_id "$viewer" "$requirement"
    expected=$(sha256 "$viewer")
elif [ "$#" -eq 6 ]; then
    if [ "$5" = --interactive-desktop ]; then
        plutil -insert UnionInteractiveDesktop -bool true "$info"
    fi
    plutil -insert UnionInteractiveTestPeer -dictionary "$info"
    for key in host port local certificate pin placement; do
        value=$(plutil -extract "$key" raw -expect string -o - -- "$6")
        plutil -insert "UnionInteractiveTestPeer.$key" -string "$value" "$info"
    done
fi
plutil -insert UnionViewerSHA256 -string "$expected" "$info"
compile -O "$src/Union.swift" -o "$bin/Union"
if [ "$1" = build-release ]; then
    codesign --force --sign "$identity" --options runtime --timestamp "$app"
    check_signed_bundle "$app" "$requirement"
    label='Developer ID candidate (not notarized)'
else
    codesign --force --sign - --timestamp=none "$app"
    codesign --verify --strict --deep "$app"
    cmp "$client" "$viewer"
    label='ad-hoc development app (not a trusted release)'
fi
mv -n "$app" "$out/"
[ ! -e "$app" ] || fail 'Union.app appeared during the build; nothing was overwritten.'
printf 'Built %s: %s\n' "$label" "$destination"
