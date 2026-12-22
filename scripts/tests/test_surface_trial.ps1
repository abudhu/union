# On the staging Mac: exercise the generated PowerShell command with local
# child processes. No Windows executables, real endpoints, clipboard or UI.
$ErrorActionPreference = 'Stop'
$generator = Join-Path $PSScriptRoot '../surface_trial.ps1'
$base = [IO.Directory]::CreateTempSubdirectory('union-desktop-').FullName
$settings = @{
    Image=('a'*64); PeerHash=('b'*64); PeerPin=('c'*64)
    Surface='10.1.2.3'; Mac='10.4.5.6'; UserName='test'
}
$null = . $generator @settings
function Read-Host { $answer }
function Get-NetUDPEndpoint { [pscustomobject]@{ LocalAddress='10.1.2.3'; LocalPort=44243; OwningProcess=123 } }
function Get-CimInstance {
    param($ClassName, $Namespace, $OperationTimeoutSec, $Filter, $ErrorAction)
    $script:child=$hostProcess
    [pscustomobject]@{ ParentProcessId=$hostProcess.Id; ExecutablePath=$exe; CommandLine='child --union-internal-worker-v1 --json' }
}
function Invoke-Case($case, $answer, $expected, $desktop = $true) {
    $testData = Join-Path $base $case
    $stage = Join-Path $testData 'Shared Drive [test]'
    $null = [IO.Directory]::CreateDirectory($stage)
    $exe = '/bin/sh'
    $peer = 'test peer'
    $dir = $testData
    $claim = Join-Path $testData '.union-clipboard-aaaaaaaaaaaa-24.once'
    # The real child drains stdin on our readiness notification, not a timer.
    $fixture={
        $profile=if ($answer -eq 'SHARE') { ' --clipboard both --until-disconnect' } elseif ($desktop) { ' --until-disconnect' } else { ' --clipboard both --seconds 300' }
        if (!$info.Arguments.EndsWith("--local-cursor$profile --json")) { throw 'incorrect launch permissions' }
        $info.WorkingDirectory=$testData
        $info.RedirectStandardInput=$true
        $info.Arguments='-c "read -t 2 input; cat sample; exit '+$exit+'"';
    }
    $optionsForCase = $prepare.ToString() + ($fixture.ToString().Trim() -replace '\r?\n\s+', '; ')
    $run=[scriptblock]::Create((New-TrialCommand '' '' $optionsForCase $desktop))
    $exit=if ($case -eq 'failure') {1} else {0}
    $report=@{schema_version=1;mode='serve_control';os='windows';stop_reason='desktop_disconnected';cleanup_errors=@();detail=('x'*131072);
        live_view=@{until_disconnect=$desktop;viewer_closed_orderly=$true;input=@{unresolved=0}}}
    if ($case -eq 'debt') { $report.live_view.input.unresolved=1 }
    if ($case -eq 'bad-close') { $report.live_view.viewer_closed_orderly=$false }
    if ($case -eq 'cleanup') { $report.cleanup_errors=@('failed') }
    $line=if ($case -eq 'missing') {''} else {ConvertTo-Json $report -Depth 5 -Compress}
    [IO.File]::WriteAllText((Join-Path $testData 'sample'),$line)
    if ($case -eq 'offline') { [IO.Directory]::Delete($stage) }
    if ($case -eq 'existing') { [IO.File]::WriteAllText((Join-Path $stage 'Windows Trial.txt'),'prior') }
    if ($case -eq 'spent') { [IO.File]::WriteAllText($claim,'') }
    try {
        & $run 3>&1 | ForEach-Object {
            if ($_ -eq 'WINDOWS_CONTROL_READY') { $script:child.StandardInput.Close() }
        }
    } catch {
        if ($expected -ne 0 -or $_.Exception.Message -notmatch 'nothing launched|cannot claim') { throw }
    }
    if ($case -eq 'existing') {
        $prior=Join-Path $stage 'Windows Trial.txt'
        if ([IO.File]::ReadAllText($prior) -cne 'prior') {throw 'overwrote a previous session'}
        [IO.File]::Delete($prior)
    }
    $files=[IO.Directory]::GetFiles($testData,'*Trial*.txt','AllDirectories')
    if ($files.Length -ne $expected) { throw "${case}: expected $expected reports, got $($files.Length)" }
    foreach ($path in $files) {
        $lines=[IO.File]::ReadAllLines($path)
        if ($lines[-1] -cne "surface_exit=$exit" -or $lines[4] -cne $line) {throw "${case}: report lost"}
        if ($case -eq 'missing' -and $lines[3] -cne 'status=report_unavailable') {throw 'false clean disconnect'}
    }
    "PASS $case ($expected sessions)"
}
try {
    Invoke-Case timed CLIPBOARD 1 $false
    Invoke-Case workday DESKTOP 8
    Invoke-Case sharing SHARE 8
    Invoke-Case existing CLIPBOARD 1 $false
    Invoke-Case declined NO 0
    Invoke-Case spent SHARE 0
    foreach ($case in 'bad-close','failure','cleanup','debt','missing','offline') { Invoke-Case $case DESKTOP 1 }
} finally { [IO.Directory]::Delete($base,$true) }
