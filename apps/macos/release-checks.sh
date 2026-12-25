# Sourced by package.sh and the offline package checks.
fail() { printf '%s\n' "$1" >&2; exit 1; }

sha256() {
    digest=$(shasum -a 256 < "$1") || return 1
    printf '%s\n' "${digest%% *}"
}

bundle_value() {
    value=$(plutil -extract "$2" raw -expect string -n -o - -- "$1/Contents/Info.plist" && printf .) || return 1
    value=${value%.}
    case "$value" in ''|*[!A-Za-z0-9._-]*) return 1 ;; esac
    printf '%s\n' "$value"
}

version_key() {
    # Compare in the same numeric range as Windows Installer; reject suffixes
    # and aliases. CFBundleVersion is Union's independently increasing build.
    LC_ALL=C UNION_VERSION=$1 UNION_BUILD=$2 awk 'BEGIN {
        version = ENVIRON["UNION_VERSION"]
        build = ENVIRON["UNION_BUILD"]
        if (version !~ /^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/ ||
            build !~ /^[1-9][0-9]*$/ || build + 0 > 9999) exit 1
        split(version, v, ".")
        if (v[1] + 0 > 255 || v[2] + 0 > 255 || v[3] + 0 > 65535) exit 1
        printf "%.0f\n", (v[1] * 256 + v[2]) * 65536 + v[3]
    }' || fail 'Bundle has an invalid Union version or build number.'
}

check_bundle() {
    [ -d "$1" ] && [ ! -L "$1" ] || fail 'Supply a local Union.app bundle, not a link.'
    codesign --verify --strict --deep "$1" || fail 'Union bundle has an invalid signature or seal.'
    [ "$(bundle_value "$1" CFBundleIdentifier)" = org.union-remote-desktop.Union ] || fail 'Wrong Union bundle identifier.'
    [ "$(bundle_value "$1" CFBundleExecutable)" = Union ] || fail 'Wrong Union launcher executable.'
}

check_standard_bundle() {
    for key in UnionInteractiveTestPeer UnionInteractiveDesktop; do
        if plutil -type "$key" -- "$1/Contents/Info.plist" >/dev/null 2>&1; then
            fail 'A bundle with an embedded peer is not compatible with this release workflow.'
        fi
    done
}

check_upgrade() {
    candidate_version=$1
    candidate_build=$2
    check_bundle "$3"
    check_standard_bundle "$3"
    installed_version=$(bundle_value "$3" CFBundleShortVersionString) || fail 'Missing installed version.'
    installed_build=$(bundle_value "$3" CFBundleVersion) || fail 'Missing installed build.'
    candidate_key=$(version_key "$candidate_version" "$candidate_build") || exit 1
    # Earlier Union bundles used a dotted CFBundleVersion (3.1). Apple
    # allows up to three numeric components; new releases use an integer.
    installed_major=$(LC_ALL=C awk -v b="$installed_build" 'BEGIN {
        if (b !~ /^[1-9][0-9]{0,3}(\.[0-9]{1,2}){0,2}$/) exit 1
        split(b, parts, ".")
        print parts[1]
    }') || fail 'Bundle has an invalid Union version or build number.'
    installed_key=$(version_key "$installed_version" "$installed_major") || exit 1
    [ "$candidate_key" -gt "$installed_key" ] && [ "$candidate_build" -gt "$installed_major" ] ||
        fail "Union $candidate_version ($candidate_build) is not newer than installed Union $installed_version ($installed_build)."
}

# An Apple Developer ID Application chain, not ad-hoc, development, or a
# certificate with a matching string but a different Apple signing program.
apple_requirement() {
    case "$1" in *[!A-Z0-9]*) fail 'Expected an Apple Developer Team ID.' ;; esac
    [ "${#1}" -eq 10 ] || fail 'Expected a 10-character Apple Developer Team ID.'
    printf 'anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "%s"\n' "$1"
}

check_developer_id() {
    codesign --verify --strict -R "$2" "$1" || fail 'Expected a valid Developer ID signature from the pinned Apple team.'
}

check_signed_bundle() {
    check_bundle "$1"
    check_standard_bundle "$1"
    check_developer_id "$1" "identifier \"org.union-remote-desktop.Union\" and $2"
    for executable in Union union-client-macos; do
        path=$1/Contents/MacOS/$executable
        [ -f "$path" ] && [ ! -L "$path" ] && [ -x "$path" ] || fail 'Missing Union executable.'
        case "$(file -b "$path")" in 'Mach-O 64-bit executable arm64'*) ;; *) fail 'Expected native Apple Silicon executables.' ;; esac
    done
    viewer_path=$1/Contents/MacOS/union-client-macos
    check_developer_id "$viewer_path" "$2"
    sealed_digest=$(bundle_value "$1" UnionViewerSHA256) || fail 'Missing bundled viewer digest.'
    [ "$(sha256 "$viewer_path")" = "$sealed_digest" ] || fail 'Bundled viewer digest does not match.'
}
