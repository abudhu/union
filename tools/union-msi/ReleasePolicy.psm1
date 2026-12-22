Set-StrictMode -Version 3

function ConvertTo-MsiVersion([string]$Value) {
    if ($Value -cmatch '\A(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,2})\.(0|[1-9][0-9]{0,4})\z') {
        $version = [version]::Parse($Value)
        if ($version.Major -le 255 -and $version.Minor -le 255 -and $version.Build -le 65535) {
            return $version
        }
    }
    throw 'Invalid MSI version; expected major.minor.build within Windows Installer limits.'
}

function Assert-ReleaseUpgrade([string]$Candidate, [string[]]$Installed) {
    $candidateVersion = ConvertTo-MsiVersion $Candidate
    foreach ($value in $Installed) {
        $installedVersion = ConvertTo-MsiVersion $value
        if ($candidateVersion -le $installedVersion) {
            throw "Union $candidateVersion is not newer than installed Union $installedVersion."
        }
    }
}

function Assert-ReleaseSignature($Signature, [string]$PublisherCertificateSha256) {
    if ($Signature.Status -ne 'Valid' -or $Signature.SignatureType -ne 'Authenticode' -or
        $null -eq $Signature.SignerCertificate -or $null -eq $Signature.TimeStamperCertificate) {
        throw "Expected valid embedded, timestamped Authenticode (status: $($Signature.Status))."
    }
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $hash = [BitConverter]::ToString($sha256.ComputeHash($Signature.SignerCertificate.RawData)).Replace('-', '')
    } finally {
        $sha256.Dispose()
    }
    if ($hash -ine $PublisherCertificateSha256) {
        throw 'MSI signer does not match the pinned publisher certificate.'
    }
}

function Assert-ReleaseDigest([IO.Stream]$Contents, [string]$ExpectedSha256) {
    if ((Get-FileHash -InputStream $Contents -Algorithm SHA256).Hash -ine $ExpectedSha256) {
        throw 'MSI SHA-256 does not match the published release digest.'
    }
}

Export-ModuleMember -Function Assert-ReleaseUpgrade, Assert-ReleaseSignature, Assert-ReleaseDigest
