# Package and verify Union releases

Local builds and trusted releases are separate. The ordinary ARM64 MSI is unsigned and `apps/macos/package.sh build` makes an ad-hoc app. An ad-hoc signature provides a local integrity check, not publisher trust. Do not publish either build as a signed release or turn off platform protections to open it. An app with an embedded peer is a private development artifact, never a release.

## Update by hand

The primary Windows installer is `Union-Setup-arm64-Consent.msi`, including
the permission prompt service. The separate `Standard/Union-Setup-arm64.msi`
does not install a service. Upgrading a service installation with the
standard MSI removes that service. The two variants cannot replace each
other at the same version. The Mac upgrade check accepts earlier dotted
build numbers such as 3.1 and requires a newer integer build and version.

Get the matched Windows and Mac artifacts through an approved release channel. Get publisher pins and, on Windows, the **final signed MSI** SHA-256 from trusted release information, not from an untrusted copy of the download. Run the verifier from an independently trusted copy of Union's sources. Work from a private local folder, not a share or a folder another user can write to. Keep the verified artifact unchanged until installation. If verification or system policy rejects it, stop; do not override the rejection. Nothing in this workflow downloads, launches or installs Union automatically.

**Windows 11 ARM64.** Disconnect the Mac, choose **Stop sharing**, and exit Union. In ordinary PowerShell run:

```powershell
powershell.exe -NoProfile -NonInteractive -File .\tools\union-msi\Verify-Release.ps1 `
  -Msi C:\path\to\Union-Setup-arm64-Consent.msi -ExpectedSha256 <SIGNED_MSI_SHA256> `
  -PublisherCertificateSha256 <PUBLISHER_CERT_DER_SHA256>
```

The verifier requires the exact file digest, valid embedded and timestamped Authenticode from the pinned certificate, and the per-machine Union ARM64 MSI upgrade family. It reads Windows Installer's registered products without installing anything. If Union is installed, the candidate must be newer than every related registered version. Only after a successful check, open **that MSI** yourself and review the normal Windows prompts and publisher. Do not uninstall the previous version first. The 0.4.0 MSI uses the 0.3.0 upgrade family, removes older versions within the installation transaction, and blocks newer versions or same-version products with a different product code. Open the upgraded Union normally from Start. The MSI does not own `%LOCALAPPDATA%\Union` or the pairing identity: keep using the same Windows account; the saved Mac, video settings and local reports stay in place. A normal same-product Windows Installer repair is not a release update.

**Apple Silicon macOS.** Quit Union, then run this against the extracted candidate and the **actual installed app**:

```sh
apps/macos/package.sh verify-update /path/to/staged/Union.app TEAM_ID /Applications/Union.app
```

It verifies the Apple Developer ID team for both launcher and nested viewer, the bundle seal and viewer digest, the stapled notary ticket and macOS distribution policy. An update must increase both the marketing version and the build number. On success, use Finder to replace the installed app rather than merging bundles, then open it yourself. Keep the same macOS user and leave the preferences, Application Support files and Keychain identity in place. The standard app retains its bundle identifier and preference keys: replacing it does not remove the saved host, viewer settings or reports. An app with an embedded peer is **not** a compatible update source for the standard app. If moving off such a private build, install the standard app after verifying it, then reselect the existing public peer, independently verify its pin, and save the connection after admission. Do not transfer the private build or any pairing keys. For a first install only (or when checking a release before distribution), use `verify-release /path/to/Union.app TEAM_ID` without an installed app.

## Produce a trusted release (authorized release operator only)

**Windows:** Use the [existing ARM64 payload build](../README.md#windows-installer-for-an-existing-pair-experimental) and a Windows SDK SignTool with access to an approved code-signing certificate and protected private key. Use a fresh, reviewed payload without profiles, keys or reports. On the signing machine select an explicit certificate (the SHA-1 selector in the approved certificate store is **not** the publisher SHA-256 pin). In ordinary PowerShell, with SDK SignTool on `PATH` and `$certSelector`, `$timestampUrl` and `$payload` set to the approved selector, RFC 3161 timestamp endpoint and fresh payload directory:

```powershell
$owned = 'union-desktop.exe', 'union-host.exe', 'union-consent.exe', 'UI\Union.exe', 'UI\Union.dll' |
  ForEach-Object { Join-Path $payload $_ }
& signtool.exe sign /sha1 $certSelector /fd SHA256 /tr $timestampUrl /td SHA256 $owned
if ($LASTEXITCODE -ne 0) { throw 'Union payload signing failed; discard this staging copy.' }
& signtool.exe verify /pa /all /tw $owned
if ($LASTEXITCODE -ne 0) { throw 'Union payload signature verification failed.' }
```

Leave the SDK and .NET files as supplied. Build the MSI from the signed payload with the documented `union-msi` command, then sign the **final** file. No rebuilds, transforms or other edits after signing:

```powershell
& signtool.exe sign /sha1 $certSelector /fd SHA256 /tr $timestampUrl /td SHA256 .\Union-Setup-arm64-Consent.msi
if ($LASTEXITCODE -ne 0) { throw 'MSI signing failed; discard this staging copy.' }
& signtool.exe verify /pa /all /tw .\Union-Setup-arm64-Consent.msi
if ($LASTEXITCODE -ne 0) { throw 'MSI signature verification failed.' }
Get-FileHash -Algorithm SHA256 -LiteralPath .\Union-Setup-arm64-Consent.msi
```

Publish the final MSI digest and SHA-256 of the signer's public certificate in DER form through an authenticated channel. Validate the pin and final artifact with `Verify-Release.ps1` on Windows ARM64 before distribution. A certificate rotation requires independently distributing the new pin. Do not distribute a key, PFX or signing credentials.

**macOS:** On a Mac with Xcode and an authorized **Developer ID Application** certificate and protected key, use the local certificate's exact SHA-1 selector and the expected Apple Team ID:

```sh
apps/macos/package.sh build-release /path/to/union-client-macos VALIDATED_CLIENT_SHA256 OUT IDENTITY_SHA1 TEAM_ID
```

This verifies the original client digest, signs the nested viewer first, seals its new digest into the bundle and signs the outer app with hardened runtime and secure timestamps. It produces a **candidate**, not a notarized release. The authorized operator separately [submits it to Apple and staples the accepted notary ticket](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow), then runs `verify-release` on the stapled app. If shipping a ZIP, archive the stapled app with `ditto -c -k --keepParent` and verify again after extraction. Publish the expected Team ID through an authenticated channel. macOS verification needs Xcode's `stapler`; platform assessment may consult Apple or Windows trust services. No signing command changes system trust policy.

Advance the package version in `tools/union-msi/Cargo.toml` and its lockfile, the Windows app version in `apps/windows/Union.csproj` and `Union.manifest`, and both Mac bundle versions in `apps/macos/Info.plist`. Reserve versions before publishing; never issue different release payloads with the same version. Keep the MSI upgrade family and Mac bundle identifier stable.

## Offline checks and release gates

```sh
CARGO_BUILD_JOBS=2 cargo test --offline --locked --manifest-path tools/union-msi/Cargo.toml --test package
pwsh -NoProfile -File tools/union-msi/release-policy-checks.ps1
apps/macos/package.sh check
sh apps/macos/package-checks.sh
```

The MSI check builds a synthetic ARM64 package and inspects the cabinet and upgrade tables. The PowerShell policy checks model signature status and version boundaries without an identity. The Mac check packages an ad-hoc synthetic viewer and verifies rejection of malformed, modified, untrusted, same-version and older candidates. None exercises a live peer or changes the machine's install state.

Release acceptance still needs the approved Windows signer and timestamp provider, the Apple Developer ID signer and a stapled notarization ticket, and native approval to test upgrades. On Windows ARM64, verify the signed MSI and test upgrading an installed 0.3.0 with disposable saved settings, refusal of an older MSI, failed-install rollback, and removal without deleting per-user data. On macOS, use the signed, notarized artifact to verify a standard-app upgrade with disposable saved pairing and display preferences, Gatekeeper launch, and negative checks with an incorrect team, altered bundle and missing ticket. Check access to the existing Keychain item after switching from ad-hoc to Developer ID: macOS can ask for access again when signing changes. Do not delete or recreate the pairing identity to make a test pass. Packaging success does not verify native install, launch or retained settings.
