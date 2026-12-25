$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'ReleasePolicy.psm1')

function Assert-Rejected($Message, [scriptblock]$Action) {
    try { & $Action } catch {
        if ($_.Exception.Message -notlike "*$Message*") { throw }
        return
    }
    throw "Expected rejection: $Message"
}

Assert-ReleaseUpgrade '0.4.0' @('0.3.0')
Assert-ReleaseUpgrade '1.10.0' @('1.9.65', '0.255.65535')
Assert-ReleaseUpgrade '255.255.65535' @()
Assert-Rejected 'not newer' { Assert-ReleaseUpgrade '0.4.0' @('0.3.0', '0.5.0') }
Assert-Rejected 'not newer' { Assert-ReleaseUpgrade '0.4.0' @('0.4.0') }
foreach ($bad in '256.0.0', '0.256.0', '0.0.65536', '0.04.0', '0.4.0.1', '0.4.0-rc', "0.4.0`n", '') {
    Assert-Rejected 'Invalid MSI version' { Assert-ReleaseUpgrade $bad @() }
    Assert-Rejected 'Invalid MSI version' { Assert-ReleaseUpgrade '0.4.0' @($bad) }
}

$fixtureDigest = '039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81'
$contents = [IO.MemoryStream]::new([byte[]](1,2,3))
try {
    Assert-ReleaseDigest $contents $fixtureDigest
    $contents.Position = 0
    $contents.WriteByte(4)
    $contents.Position = 0
    Assert-Rejected 'published release digest' { Assert-ReleaseDigest $contents $fixtureDigest }
} finally {
    $contents.Dispose()
}

# Synthetic signer state; this checks the policy, not Windows trust evaluation.
$signed = @{Status='Valid'; SignatureType='Authenticode'; SignerCertificate=@{RawData=[byte[]](1,2,3)}; TimeStamperCertificate=@{}}
Assert-ReleaseSignature $signed $fixtureDigest
Assert-Rejected 'publisher certificate' { Assert-ReleaseSignature $signed ('0' * 64) }
foreach ($case in @(
    @{Status='NotSigned'}, @{Status='HashMismatch'}, @{Status='NotTrusted'},
    @{SignatureType='Catalog'}, @{TimeStamperCertificate=$null}, @{SignerCertificate=$null}
)) {
    $bad = $signed.Clone()
    foreach ($key in $case.Keys) { $bad[$key] = $case[$key] }
    Assert-Rejected 'embedded, timestamped Authenticode' { Assert-ReleaseSignature $bad $fixtureDigest }
}

Write-Output 'Windows release policy checks passed.'
