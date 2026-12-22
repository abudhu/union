# Build commands.txt on the staging Mac. The Surface needs only stock Windows
# PowerShell; the line contains public pins, never credentials or private keys.
param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$Image,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$PeerHash,
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{64}$')][string]$PeerPin,
    [Parameter(Mandatory)][ipaddress]$Surface,
    [Parameter(Mandatory)][ipaddress]$Mac,
    [Parameter(Mandatory)][ValidatePattern('^[a-zA-Z0-9_-]+$')][string]$UserName,
    [switch]$Desktop
)
$ErrorActionPreference = 'Stop'
if ($Surface.AddressFamily -ne 'InterNetwork' -or $Mac.AddressFamily -ne 'InterNetwork') { throw 'IPv4 only' }

# WmiMonitorConnectionParams uses SDK d3dkmdt.h: LVDS, embedded DP,
# embedded UDI, INTERNAL (unsigned). One logical screen alone can be external.
# Keep explicit statement separators: the generated command is a single paste.
$setup = {
    $ErrorActionPreference='Stop';
    if ($PSVersionTable.PSEdition -ne 'Desktop' -or -not [Environment]::UserInteractive -or
        ([Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Use ordinary local Windows PowerShell, not Administrator'
    };
    $dir='C:\Program Files\Union Surface Test';
    $userDir='C:\Users\@USER@';
    $testData=Join-Path $userDir 'Downloads';
    $exe=Join-Path $dir 'union-host.exe';
    $peer=Join-Path $testData 'mac.union-peer';
    Add-Type -AssemblyName System.Windows.Forms;
    $folder='Union Surface Update @BUILD@';
    $stage=if ($PSScriptRoot) { $PSScriptRoot } else { $PWD.ProviderPath };
    if ([IO.Path]::GetFileName($stage) -ine $folder) { $stage=(Read-Host "Paste the Explorer folder path for $folder").Trim('"') };
    $stage=(Get-Item -LiteralPath $stage).FullName;
    if ([IO.Path]::GetFileName($stage) -ine $folder -or -not [IO.File]::Exists([IO.Path]::Combine($stage,'commands.txt'))) { throw 'Wrong staging folder; nothing launched' };
    $claim=Join-Path $testData '.union-clipboard-@CLAIM@-24.once';
}
$timedConsent = {
    if ((Read-Host 'Allow paired Mac keyboard and mouse control of the ENTIRE desktop for 5 minutes? Built-in only, blank Notepad, disposable text only. If enabled on Mac, new copies from ANY app (even passwords) may replace the other clipboard in BOTH directions outside the viewer. No sensitive data. Save diagnostics beside commands.txt. Type CLIPBOARD to start') -cne 'CLIPBOARD') { throw 'Nothing launched' };
    $desktop=$false; $limit=1; $options=' --clipboard both --seconds 300';
}
$desktopConsent = {
    'Union Desktop | @SURFACE@ | paired Mac @MAC@';
    'Allow viewing and control of the ENTIRE built-in display until disconnect. Stay present. Ctrl+C stops the host.';
    'Up to 8 sessions. Wait up to 2 minutes for the Mac initially and after each clean disconnect. Save diagnostics beside commands.txt.';
    'Optional plain text: new copies in ANY app (including passwords) can replace the other clipboard BOTH ways outside the viewer. The Mac must opt in each time.';
    $choice=Read-Host 'Type DESKTOP for control only, or SHARE to also permit plain text for these sessions';
    if ($choice -cnotin 'DESKTOP','SHARE') { throw 'Nothing launched' };
    $desktop=$true; $limit=8; $options=' --until-disconnect';
    if ($choice -ceq 'SHARE') { $options=' --clipboard both'+$options };
}
$preflight = {
    foreach ($p in 'C:\','C:\Program Files',$dir,$exe,'C:\Users',$userDir,$testData,$peer) {
        if ((Get-Item -LiteralPath $p -Force).Attributes.HasFlag([IO.FileAttributes]::ReparsePoint)) { throw "Unexpected reparse point: $p" }
    };
    if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ine '@IMAGE@' -or
        (Get-FileHash -LiteralPath $peer -Algorithm SHA256).Hash -ine '@PEER_HASH@') { throw 'Image or public peer hash mismatch; nothing launched' };
    $panels=@(Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorConnectionParams -OperationTimeoutSec 5 -ErrorAction Stop | Where-Object { $_.Active });
    if (@([System.Windows.Forms.Screen]::AllScreens).Count -ne 1 -or $panels.Count -ne 1 -or
        $panels[0].VideoOutputTechnology -notin 6,11,13,2147483648) { throw 'Could not verify a single built-in display; nothing launched' };
}
$prepare = {
    $info=[Diagnostics.ProcessStartInfo]::new();
    $info.FileName=$exe;
    $info.WorkingDirectory=$dir;
    $info.UseShellExecute=$false;
    $info.RedirectStandardOutput=$true;
    $info.StandardOutputEncoding=[Text.Encoding]::UTF8;
    $info.Arguments=('--serve-control @SURFACE@:44243 @MAC@ "'+$peer+'" @PIN@ --monitor-index 0 --gpu-input --fps 60 --mbps 24 --local-cursor'+$options+' --json');
}
$launch = {
    if ($attempt -eq 1) {
        try { [IO.File]::Open($claim,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None).Dispose() }
        catch { throw 'Cannot claim this attempt (already used or path unavailable); nothing launched' }
    };
    $name=if ($attempt -eq 1) { 'Windows Trial.txt' } else { "Windows Trial $attempt.txt" };
    if ($desktop) { "Union Desktop | session $attempt of $limit | starting" };
    $started=[DateTime]::UtcNow.ToString('o');
    $clock=[Diagnostics.Stopwatch]::StartNew();
    $hostProcess=[Diagnostics.Process]::new();
    $hostProcess.StartInfo=$info;
    $code='unconfirmed';
    $status='start_unconfirmed';
    $json=$null;
    $report=$null; $ready=$false; $output=$null; $exited=$false;
    try {
        if (-not $hostProcess.Start()) { throw 'Start did not confirm ownership' };
        $status='exit_unconfirmed';
        $output=$hostProcess.StandardOutput.ReadToEndAsync();
        try {
            while (-not $hostProcess.HasExited -and $clock.ElapsedMilliseconds -lt 8000) {
                $rows=@(Get-NetUDPEndpoint -ErrorAction Stop | Where-Object { $_.LocalAddress -eq '@SURFACE@' -and $_.LocalPort -eq 44243 });
                if ($rows.Count -eq 1 -and $rows[0].OwningProcess -gt 0 -and $clock.ElapsedMilliseconds -lt 8000) {
                    $pidFilter='ProcessId=' + [uint32]$rows[0].OwningProcess;
                    $worker=@(Get-CimInstance -ClassName Win32_Process -Filter $pidFilter -OperationTimeoutSec 2 -ErrorAction Stop);
                    if ($worker.Count -eq 1 -and $worker[0].ParentProcessId -eq $hostProcess.Id -and $worker[0].ExecutablePath -ieq $exe -and
                        $worker[0].CommandLine -match '\s--union-internal-worker-v1\s' -and -not $hostProcess.HasExited -and $clock.ElapsedMilliseconds -lt 8000) {
                        $ready=$true; 'WINDOWS_CONTROL_READY'; break
                    }
                };
                Start-Sleep -Milliseconds 150
            }
        } catch { 'WINDOWS_CONTROL_READY_CHECK_ERROR: ' + $_.Exception.Message };
        if (-not $ready) { 'WINDOWS_CONTROL_NOT_READY; do not start Mac' };
        if ($desktop) {
            while (-not $hostProcess.WaitForExit(250)) {}
        } elseif (-not $hostProcess.WaitForExit([int][Math]::Max(0,450000-$clock.ElapsedMilliseconds))) { throw 'Host exit not confirmed' };
        $exited=$true
    } catch { "WINDOWS_CONTROL_ERROR: $status; do not retry: " + $_.Exception.Message }
    finally {
        try {
            if ($null -ne $output -and ($exited -or $hostProcess.WaitForExit(6000))) {
                $code=$hostProcess.ExitCode;
                $status='report_unavailable';
                if ($output.Wait(2000)) {
                    $line=$output.Result.Trim();
                    $report=ConvertFrom-Json -InputObject $line;
                    if ($report.schema_version -eq 1 -and $report.mode -ceq 'serve_control' -and $report.os -ceq 'windows') {
                        $json=$line; $status='reported'
                    }
                }
            }
        } catch { $report=$null } finally { $hostProcess.Dispose() };
        $text=@('build=@BUILD@',"started_utc=$started",('ended_utc='+[DateTime]::UtcNow.ToString('o')),"status=$status",$json,"surface_exit=$code",'') -join [Environment]::NewLine;
        $saved=$false;
        $shared=[IO.Path]::Combine($stage,$name);
        foreach ($path in $shared,[IO.Path]::Combine($testData,"Union @BUILD@ $name")) {
            $tmp=$path+'.'+[Guid]::NewGuid().ToString('N')+'.tmp';
            try {
                [IO.File]::WriteAllText($tmp,$text,[Text.UTF8Encoding]::new($false));
                [IO.File]::Move($tmp,$path);
                $saved=$true; "Trial saved: $path"; break
            } catch {
                Write-Warning "Could not save $path";
                try { [IO.File]::Delete($tmp) } catch {}
            }
        };
        if ($json -and (-not $saved -or -not $desktop)) { $json };
        "surface_exit=$code";
        if (-not $saved) { Write-Warning 'No trial file saved; keep this console open' }
    };
    if (-not $desktop -or -not $exited -or $attempt -eq $limit) { break };
    if (-not $ready -or -not $saved -or $path -ne $shared -or $code -ne 0 -or $status -cne 'reported' -or
        $report.stop_reason -cne 'desktop_disconnected' -or $report.live_view.until_disconnect -ne $true -or
        $report.live_view.viewer_closed_orderly -ne $true -or $report.live_view.input.unresolved -ne 0 -or
        $report.cleanup_errors.Count -ne 0) { 'Union stopped. No further listener.'; break };
    'Disconnected cleanly. Waiting for a fresh Mac connection. Ctrl+C to stop.'
}
function New-TrialCommand {
    param($setup, $preflight, $prepare, $desktop)
    $consent = if ($desktop) { $desktopConsent } else { $timedConsent }
    $line = '& { ' + $setup + $consent + ' for ($attempt=1; $attempt -le $limit; $attempt++) { ' + $preflight + $prepare + $launch + ' } }'
    $line = $line -replace '\r?\n\s*',' '
    $line = $line.Replace('@IMAGE@',$Image).Replace('@PEER_HASH@',$PeerHash).Replace('@PIN@',$PeerPin)
    $line = $line.Replace('@BUILD@',$Image.Substring(0,8)).Replace('@CLAIM@',$Image.Substring(0,12))
    $line = $line.Replace('@USER@',$UserName).Replace('@SURFACE@',$Surface.ToString()).Replace('@MAC@',$Mac.ToString())
    $null = [scriptblock]::Create($line)
    $line
}
New-TrialCommand $setup $preflight $prepare $Desktop
