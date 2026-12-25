#!/bin/sh
set -eu
src=$(cd "$(dirname "$0")" && pwd -P)
package=$src/package.sh
. "$src/release-checks.sh"

assert_package_rejected() {
    message=$1
    shift
    if ("$@") >"$stage/rejected" 2>&1; then
        fail "Unexpected success: $*"
    fi
    grep -Fq "$message" "$stage/rejected" || { cat "$stage/rejected" >&2; exit 1; }
}

stage=$(mktemp -d "${TMPDIR:-/tmp}/union-package-check.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
client=$stage/union-client-macos
printf 'int main(void) { return 0; }\n' > "$stage/client.c"
xcrun clang -arch arm64 "$stage/client.c" -o "$client"
codesign --force --sign - "$client"
expected=$(sha256 "$client")
"$package" build "$client" "$expected" "$stage/dev"
app=$stage/dev/Union.app
viewer=$app/Contents/MacOS/union-client-macos
cmp "$client" "$viewer"
[ "$(bundle_value "$app" UnionViewerSHA256)" = "$expected" ]
version=$(bundle_value "$app" CFBundleShortVersionString)
build=$(bundle_value "$app" CFBundleVersion)
assert_package_rejected 'already exists' "$package" build "$client" "$expected" "$stage/dev"
assert_package_rejected 'does not match' "$package" build "$client" "$(printf '%064d' 0)" "$stage/bad-hash"
[ ! -e "$stage/bad-hash/Union.app" ]
assert_package_rejected 'signing certificate SHA-1' "$package" build-release "$client" "$expected" "$stage/no-signing" - ABCD123456
[ ! -e "$stage/no-signing/Union.app" ]
assert_package_rejected 'Apple Developer Team ID' "$package" verify-release "$app" 'bad" team'
assert_package_rejected 'Developer ID' "$package" verify-release "$app" ABCD123456

old=$stage/old/Union.app
mkdir -p "$stage/old"
ditto "$app" "$old"
plutil -replace CFBundleShortVersionString -string 0.3.0 "$old/Contents/Info.plist"
plutil -replace CFBundleVersion -string 3 "$old/Contents/Info.plist"
codesign --force --sign - "$old"
check_upgrade "$version" "$build" "$old"
assert_package_rejected 'not newer' check_upgrade 0.3.0 3 "$app"
assert_package_rejected 'not newer' check_upgrade "$version" "$build" "$app"
for bad in 0.4 0.04.0 0.4.0.1 0.4.0-rc 0.4.65536; do
    assert_package_rejected 'invalid Union version' version_key "$bad" 4
done
[ "$(version_key 1.10.0 11)" -gt "$(version_key 1.9.0 10)" ]

plutil -replace CFBundleShortVersionString -string 0.3.1 "$old/Contents/Info.plist"
plutil -replace CFBundleVersion -string 3.1 "$old/Contents/Info.plist"
codesign --force --sign - "$old"
check_upgrade "$version" "$build" "$old"
assert_package_rejected 'not newer' check_upgrade "$version" 3 "$old"
plutil -replace CFBundleVersion -string 3.1.0.1 "$old/Contents/Info.plist"
codesign --force --sign - "$old"
assert_package_rejected 'invalid Union version' check_upgrade "$version" "$build" "$old"
plutil -replace CFBundleShortVersionString -string 0.4.0 "$old/Contents/Info.plist"
plutil -replace CFBundleVersion -string 4 "$old/Contents/Info.plist"
codesign --force --sign - "$old"
check_upgrade "$version" "$build" "$old"
plutil -replace CFBundleVersion -string "$build" "$old/Contents/Info.plist"
codesign --force --sign - "$old"
assert_package_rejected 'not newer' check_upgrade "$version" "$build" "$old"
plutil -insert UnionInteractiveTestPeer -dictionary "$old/Contents/Info.plist"
codesign --force --sign - "$old"
assert_package_rejected 'embedded peer' check_upgrade "$version" "$build" "$old"

printf 'modified' >> "$viewer"
assert_package_rejected 'invalid signature' "$package" verify-release "$app" ABCD123456
printf '%s\n' 'macOS package checks passed.'
