#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Msi,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9A-Fa-f]{64}\z')][string]$ExpectedSha256,
    [Parameter(Mandatory)][ValidatePattern('\A[0-9A-Fa-f]{64}\z')][string]$PublisherCertificateSha256
)

Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne 'Win32NT' -or
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'Arm64') {
    throw 'Run the release check on Windows ARM64.'
}
Import-Module (Join-Path $PSScriptRoot 'ReleasePolicy.psm1')

function Get-MsiProperty($Database, [string]$Name) {
    $query = 'SELECT `Value` FROM `Property` WHERE `Property` = ''{0}''' -f $Name
    $view = $Database.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $Database, @($query))
    try {
        $view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null) | Out-Null
        $record = $view.GetType().InvokeMember('Fetch', 'InvokeMethod', $null, $view, $null)
        if ($null -eq $record) { throw "Missing MSI property: $Name." }
        $record.GetType().InvokeMember('StringData', 'GetProperty', $null, $record, @(1))
    } finally {
        $view.GetType().InvokeMember('Close', 'InvokeMethod', $null, $view, $null) | Out-Null
    }
}

$item = Get-Item -LiteralPath $Msi
if ($item -isnot [IO.FileInfo] -or $item.Extension -ine '.msi' -or
    ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $item.FullName -notmatch '\A[A-Z]:\\') {
    throw 'Supply a local .msi file, not a link.'
}
$path = $item.FullName
# Deny writes and deletion during verification. This script never invokes the MSI.
$locked = [IO.File]::Open($path, 'Open', 'Read', 'Read')
try {
    Assert-ReleaseDigest $locked $ExpectedSha256
    Assert-ReleaseSignature (Get-AuthenticodeSignature -LiteralPath $path) $PublisherCertificateSha256

    $family = '{7A74680A-4A3E-5E0F-919E-33905CA19850}'
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $type = $installer.GetType()
    $db = $type.InvokeMember('OpenDatabase', 'InvokeMethod', $null, $installer, @($path, 0))
    $summary = $db.GetType().InvokeMember('SummaryInformation', 'GetProperty', $null, $db, @(0))
    $template = $summary.GetType().InvokeMember('Property', 'GetProperty', $null, $summary, @(7))
    if ($template -inotmatch '\AArm64;' -or (Get-MsiProperty $db ProductName) -cne 'Union' -or
        (Get-MsiProperty $db UpgradeCode) -ine $family -or (Get-MsiProperty $db ALLUSERS) -cne '1') {
        throw 'Expected the per-machine Union ARM64 MSI upgrade family.'
    }
    $version = [string](Get-MsiProperty $db ProductVersion)
    $related = $type.InvokeMember('RelatedProducts', 'GetProperty', $null, $installer, @($family))
    if ($null -eq $related) { throw 'Cannot determine installed Union versions.' }
    $listType = $related.GetType()
    $count = $listType.InvokeMember('Count', 'GetProperty', $null, $related, $null)
    if ($null -eq $count -or $count -lt 0) { throw 'Cannot determine installed Union versions.' }
    $installed = @(for ($i = 0; $i -lt $count; $i++) {
        $code = $listType.InvokeMember('Item', 'GetProperty', $null, $related, @($i))
        [string]$type.InvokeMember('ProductInfo', 'GetProperty', $null, $installer, @($code, 'VersionString'))
    })
    Assert-ReleaseUpgrade $version $installed
} finally {
    $locked.Dispose()
}
Write-Output "Verified Union $version for a manual install or upgrade: $path"
