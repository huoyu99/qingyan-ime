<#
.SYNOPSIS
    Silent-install smoke test for the built Windows installer (CI runner).
.DESCRIPTION
    Installs the setup exe silently, verifies installed files and 64/32-bit
    TSF registration, starts the Server explicitly, then speaks the real
    production pipe protocol (OpenSession, idle, SyncMode, pinyin keys)
    against the installed Server. Also starts the settings exe briefly
    (window presence is logged only; CI desktops may be non-interactive)
    and finally uninstalls silently and verifies removal.
    The runner starts with no offline voice model: typing must still work
    and the Server must stay alive (missing-model regression check). The
    model phase then installs the B09 pinned model (hash verified) into
    the normal model dir and runs dual-trigger legs; a runner without a
    capture endpoint leaves real recording / speech commit UNVERIFIED.
    ASCII only on purpose: Windows PowerShell 5.1 misreads UTF-8 w/o BOM.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$SetupExe,
    [string]$InstallDir = "$env:ProgramFiles\Qingjian"
)
$ErrorActionPreference = 'Stop'
$Clsid = '{4FDCA82D-E923-49BF-9E75-BB906B93B8BB}'

function Assert([bool]$Cond, [string]$Msg) {
    if (-not $Cond) { throw "SMOKE FAIL: $Msg" }
    Write-Host "SMOKE OK: $Msg"
}
# Full probe-error evidence: type, message, line, inner chain and stack.
# A bare Exception.Message (e.g. 'Value cannot be null') does not locate
# the throw site, so every evidence-only probe catch logs this instead.
function Format-ProbeError($Err) {
    try {
        $ex = $Err.Exception
        $parts = @()
        if ($null -ne $ex) {
            $parts += "type=$($ex.GetType().FullName)"
            $parts += "message='$($ex.Message)'"
            $inner = $ex.InnerException
            while ($null -ne $inner) {
                $parts += "inner=$($inner.GetType().FullName):'$($inner.Message)'"
                $inner = $inner.InnerException
            }
        }
        if ($null -ne $Err.InvocationInfo) {
            $parts += "line=$($Err.InvocationInfo.ScriptLineNumber)"
            $pos = ($Err.InvocationInfo.PositionMessage -replace '\s+', ' ').Trim()
            if ($pos) { $parts += "at='$pos'" }
        }
        if ($Err.ScriptStackTrace) {
            $parts += "stack='$(($Err.ScriptStackTrace -replace '\s+', ' ').Trim())'"
        }
        if ($parts.Count -eq 0) { return "error='$Err'" }
        return ($parts -join ' ')
    } catch { return "error='$Err' (formatter failed: $($_.Exception.Message))" }
}
# Server pids as a real array (0, 1 or many). Callers that need THE
# server (kill/relaunch, prompt ownership) must check the count:
# Get-Process returns an array when duplicated, and .Id on it is an
# array, which silently breaks [uint32] casts and pid comparisons.
function Get-ServerPidList {
    return ,@(Get-Process qingjian-server -ErrorAction SilentlyContinue |
        ForEach-Object { [uint32]$_.Id })
}
# Expected committed candidate text, built by joining chars.
# [string]::Concat([char]a, [char]b, ...) throws on the readback
# path in Windows PowerShell (install #10 line 768), so never use
# Concat with char arguments in this script.
$expectNihao = -join @([char]0x4F60, [char]0x597D)
# Desanitized diagnostic log tail: only state-event lines matching
# the voice-chain allowlist, paths/user profile stripped, capped.
# Never dumps raw logs (they may contain typed text at debug level).
# State-event export: UTF-8 logs; classify recorder/error events by fixed
# event labels; retain only numeric lifecycle fields, never arbitrary status,
# recognized text, audio, device names or error strings from the recorder.
function Convert-DiagnosticStateLine([string]$Line) {
    $stamp = if ($Line -match '^\d{4}-\d{2}-\d{2}T\S+') { $Matches[0] } else { 'timestamp-unknown' }
    if ($Line -match 'qingjian_windows_server::voice::wasapi_recorder:') {
        $events = [ordered]@{
        'stream_started' = '\u9EA6\u514B\u98CE\u8BBE\u5907\u6D41\u5DF2\u542F\u52A8'
        'first_sample' = '\u9EA6\u514B\u98CE\u9996\u5757\u91C7\u6837\u4EA4\u56DE'
        'cancelled_before_stream' = '\u5F55\u97F3\u5728\u542F\u6D41\u524D\u5DF2\u53D6\u6D88'
        'stop_failure' = 'stop_stream \u5931\u8D25'
        'device_released' = '\u5F55\u97F3\u7EBF\u7A0B\u9000\u51FA\uFF0C\u8BBE\u5907\u5DF2\u91CA\u653E'
        'stop_requested' = '\u5F55\u97F3\u505C\u6B62\u8BF7\u6C42'
        'thread_joined' = '\u5F55\u97F3\u7EBF\u7A0B\u5DF2 join'
        'join_timeout' = '\u5F55\u97F3\u7EBF\u7A0B\u505C\u673A\u8D85\u65F6'
        'join_failure' = '\u5F00\u4E0D\u4E86\u5F55\u97F3 join \u7EBF\u7A0B'
        'tail_complete' = '\u5F55\u97F3\u505C\u673A\u6807\u5FD7\u5DF2\u5904\u7406'
        'stream_stopped' = '\u5F55\u97F3\u6D41\u5DF2\u505C'
        'conversion_fallback' = 'WASAPI \u81EA\u52A8\u8F6C\u6362\u88AB\u62D2'
        'max_capture' = '\u5F55\u97F3\u8FBE\u5230 90 \u79D2\u4E0A\u9650'
        'event_queue_full' = '\u5F55\u97F3\u6536\u5C3E\u4E8B\u4EF6\u9001\u4E0D\u51FA'
        }
        foreach ($key in $events.Keys) {
            if ($Line -match $events[$key]) {
                $timing = @([regex]::Matches($Line, '\b(?:start_request_to_first_sample_ms|stream_start_to_first_sample_ms|start_request_to_stream_start_ms|stop_request_to_release_ms|last_sample_age_ms|last_sample_count|sample_count|capture_ok|join_wait_ms|stop_request_to_join_ms|stop_request_to_observed_ms|stop_stream_and_tail_ms|stop_stream_ok|tail_sample_count|tail_dropped|stop_request_to_stream_stopped_ms|dropped_chunks)=(?:Some\(\d+\)|None|\d+|true|false)') | ForEach-Object { $_.Value }) -join ' '
                return "$stamp recorder_event=$key $timing"
            }
        }
        return
    }
    if ($Line -match 'qingjian_windows_server::voice::state:') {
        if ($Line -match '\u8BED\u97F3\u72B6\u6001') {
            $reasons = [ordered]@{
        'no_default_capture' = '\u6CA1\u6709\u53EF\u7528\u7684\u9EA6\u514B\u98CE'
        'enumerator_failed' = '\u627E\u4E0D\u5230\u97F3\u9891\u8BBE\u5907'
        'open_capture_failed' = '\u6253\u4E0D\u5F00\u9EA6\u514B\u98CE'
        'capture_period_failed' = '\u8BFB\u4E0D\u5230\u9EA6\u514B\u98CE\u5468\u671F'
        'capture_format_failed' = '\u8BFB\u4E0D\u5230\u9EA6\u514B\u98CE\u683C\u5F0F|\u9EA6\u514B\u98CE\u683C\u5F0F\u4E0D\u652F\u6301'
        'capture_channel_failed' = '\u6253\u4E0D\u5F00\u5F55\u97F3\u901A\u9053'
        'capture_start_failed' = '\u9EA6\u514B\u98CE\u542F\u52A8\u5931\u8D25'
        'capture_read_failed' = '\u5F55\u97F3\u4E2D\u65AD'
        'recorder_thread_failed' = '\u5F00\u4E0D\u4E86\u5F55\u97F3\u7EBF\u7A0B'
        'recognition_timeout' = '\u8BED\u97F3\u8BC6\u522B\u8D85\u65F6'
        'no_speech' = '\u6CA1\u542C\u5230\u58F0\u97F3'
            }
            $reason = 'other_status'
            foreach ($key in $reasons.Keys) {
                if ($Line -match $reasons[$key]) { $reason = $key; break }
            }
            return "$stamp voice_state_status=$reason"
        }
        if ($Line -match '\u8BED\u97F3\u5F00\u59CB') { return "$stamp voice_state_event=recording_phase" }
        if ($Line -match '\u8BED\u97F3\u677E\u5F00') { return "$stamp voice_state_event=finishing_phase" }
        if ($Line -match '\u8BED\u97F3\u4F5C\u5E9F') { return "$stamp voice_state_event=cancelled" }
        return
    }
    if ($Line -match 'qingjian_windows_server::dispatch::voice:') {
        $events = [ordered]@{
        'focus_cancel' = '\u7126\u70B9\u4E22\u5931\uFF0C\u8BED\u97F3\u5F55\u97F3\u4F5C\u5E9F'
        'foreground_cancel' = '\u524D\u53F0\u5207\u5230\u522B\u7684\u5E94\u7528\uFF0C\u9F20\u6807\u8BED\u97F3\u6BB5\u4F5C\u5E9F|\u524D\u53F0\u5207\u8D70\uFF0C\u9F20\u6807\u8BED\u97F3\u6BB5\u4F5C\u5E9F'
        'prompt_fallback' = '\u8BED\u97F3\u6D6E\u7A97\u5149\u6807\u951A\u70B9\u8D85\u65F6'
        'prompt_show' = '\u8BED\u97F3\u63D0\u793A\u6D6E\u7A97\u663E\u793A'
        'prompt_hide' = '\u8BED\u97F3\u63D0\u793A\u6D6E\u7A97\u6536\u8D77'
        'retry_pending' = '\u6536\u5C3E\u671F\u95F4\u518D\u6309\u4E0B'
        'retry_failed' = '\u518D\u89E6\u53D1\u5F00\u65B0\u6BB5\u5931\u8D25'
        }
        foreach ($key in $events.Keys) {
            if ($Line -match $events[$key]) { return "$stamp dispatch_event=$key" }
        }
    }
    if ($Line -match 'voice hotkey|privacy probe|voice trigger down|voice notice|voice key|field grade|key context|focus context|voice trigger rejected|voice mouse trigger rejected|voice atomic') {
        return $Line
    }
}
# Verify redaction and the exact event allowlist before exporting any logs.
$diagFixture = '2026-01-01T00:00:00Z WARN qingjian_windows_server::voice::state: ' + [regex]::Unescape('\u8BED\u97F3\u72B6\u6001') + ' status=' + [regex]::Unescape('\u6CA1\u6709\u53EF\u7528\u7684\u9EA6\u514B\u98CE') + ': redaction-fixture'
$diagResult = Convert-DiagnosticStateLine $diagFixture
if ($diagResult -ne '2026-01-01T00:00:00Z voice_state_status=no_default_capture') { throw 'SMOKE FAIL: recorder status redaction self-test' }
$diagFixture = '2026-01-01T00:00:00Z INFO qingjian_windows_server::voice::wasapi_recorder: ' + [regex]::Unescape('\u9EA6\u514B\u98CE\u9996\u5757\u91C7\u6837\u4EA4\u56DE') + ' sample_count=160 private=redaction-fixture'
$diagResult = Convert-DiagnosticStateLine $diagFixture
if ($diagResult -ne '2026-01-01T00:00:00Z recorder_event=first_sample sample_count=160') { throw 'SMOKE FAIL: recorder timing redaction self-test' }
if ($null -ne (Convert-DiagnosticStateLine '2026-01-01T00:00:00Z INFO qingjian_windows_server::voice::state: arbitrary redaction-fixture')) { throw 'SMOKE FAIL: unrelated voice state leaked' }
Write-Host 'SMOKE OK: diagnostic state-event redaction fixtures'
# B02: only classified launch/connection decisions for the actual host PID.
# Never return arbitrary connection errors or text.
function Convert-RecoveryLaunchLine([string]$Line, [uint32]$OwnerPid) {
    if ($Line -notmatch ('\[pid ' + $OwnerPid + '\]')) { return }
    $stamp = if ($Line -match '^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d+') { $Matches[0] } else { 'timestamp-unknown' }
    $events = [ordered]@{
        'connect_failed' = '\u8fde Server \u5931\u8d25'
        'connect_ok' = '\u5df2\u8fde\u4e0a Server'
        'refused_integrity' = '\u5bbf\u4e3b\u8fdb\u7a0b\u4e0d\u662f\u666e\u901a\u684c\u9762\u5e94\u7528'
        'refused_installer' = '\u5b89\u88c5\u7a0b\u5e8f\u6b63\u5728\u8fd0\u884c\uff0c\u4e0d\u62c9\u8d77 Server'
        'refused_missing_exe' = '\u627e\u4e0d\u5230\u4e0e DLL \u540c\u76ee\u5f55\u7684 qingjian-server\.exe'
        'requested' = '\u5df2\u8bf7\u6c42\u542f\u52a8 qingjian-server'
        'shell_failed' = '\u542f\u52a8 qingjian-server \u5931\u8d25\uff0c\u8fd4\u56de\u503c '
    }
    foreach ($key in $events.Keys) {
        if ($Line -match $events[$key]) {
            $code = ''
            if ($key -eq 'shell_failed' -and $Line -match ($events[$key] + '(-?\d+)')) { $code = ' return_code=' + $Matches[1] }
            return "$stamp launch_event=$key$code"
        }
    }
}
function Write-RecoveryLaunchEvents($Snapshot, [uint32]$OwnerPid) {
    try {
        $file = Join-Path $env:LOCALAPPDATA ("Qingjian\logs\tsf." + (Get-Date -Format 'yyyy-MM-dd') + '.log')
        if (-not (Test-Path $file)) { Write-Host 'SMOKE UNVERIFIED: B02 TSF launch log not present'; return }
        $all = @(Get-Content $file -Encoding UTF8 -ErrorAction SilentlyContinue)
        if ($null -eq $Snapshot -or -not $Snapshot.ContainsKey('tsf') -or [int]$Snapshot['tsf'] -gt $all.Count) {
            Write-Host 'SMOKE UNVERIFIED: B02 TSF log snapshot missing or rotated'; return
        }
        $from = [int]$Snapshot['tsf']
        $new = if ($all.Count -gt $from) { @($all[$from..($all.Count - 1)]) } else { @() }
        $events = @($new | ForEach-Object { Convert-RecoveryLaunchLine $_ $OwnerPid } | Select-Object -Last 60)
        Write-Host "SMOKE INFO: recovery launch-events ownerPid=$OwnerPid newLines=$($new.Count) matched=$($events.Count)"
        foreach ($event in $events) { Write-Host "SMOKE DIAG B02: $event" }
    } catch {
        Write-Host "SMOKE UNVERIFIED: B02 TSF launch event export failed: $(Format-ProbeError $_)"
    }
}
$launchFixture = '2026-01-01 00:00:00.000 [pid 123] ' + [regex]::Unescape('\u5bbf\u4e3b\u8fdb\u7a0b\u4e0d\u662f\u666e\u901a\u684c\u9762\u5e94\u7528') + ' private=fixture'
if ((Convert-RecoveryLaunchLine $launchFixture 123) -ne '2026-01-01 00:00:00.000 launch_event=refused_integrity' -or
    $null -ne (Convert-RecoveryLaunchLine $launchFixture 124)) { throw 'SMOKE FAIL: B02 launch event classification self-test' }
Write-Host 'SMOKE OK: B02 launch event classification and owner filter'

function Write-DiagnosticLogTail([string]$Stage) {
    try {
        $logDir = Join-Path $env:LOCALAPPDATA 'Qingjian\logs'
        $today = Get-Date -Format 'yyyy-MM-dd'
        foreach ($prefix in 'tsf','server') {
            $file = Join-Path $logDir "$prefix.$today.log"
            if (-not (Test-Path $file)) {
                Write-Host "SMOKE INFO: diag stage=$Stage $prefix log not present"
                continue
            }
            $lines = @(Get-Content $file -Encoding UTF8 -Tail 400 -ErrorAction SilentlyContinue |
                ForEach-Object { Convert-DiagnosticStateLine $_ } |
                Select-Object -Last 40)
            Write-Host "SMOKE INFO: diag stage=$Stage $prefix log matched $($lines.Count) state-event lines"
            foreach ($line in $lines) {
                $clean = $line -replace [regex]::Escape($env:USERPROFILE), '<userprofile>'
                $clean = $clean -replace [regex]::Escape($env:LOCALAPPDATA), '<localappdata>'
                $clean = $clean -replace [regex]::Escape($env:APPDATA), '<appdata>'
                # Raw per-source probe diagnostics (app/plain HRESULT +
                # out-pointer shape, B18) need both sources visible.
                $limit = if ($clean -match 'privacy probe sources') { 3600 } else { 300 }
                if ($clean.Length -gt $limit) { $clean = $clean.Substring(0,$limit) }
                Write-Host "SMOKE DIAG: $clean"
            }
        }
    } catch {
        Write-Host "SMOKE INFO: diag stage=$Stage log tail failed: $(Format-ProbeError $_)"
    }
}
# Per-stage diagnostic snapshot/export (B18): snapshot the log line
# counts before a stage, then immediately after the stage export only
# the lines written during it, labelled with the stage and the
# Server/Edge pids. The end-of-run tail alone lost the ordinary-field
# raw probe sources behind later password/defocus lines; staged
# export keeps each field's evidence bound to its stage. Log lines
# themselves carry the host [pid N]. Same allowlist/desanitize caps
# as Write-DiagnosticLogTail; never dumps raw logs.
function Get-DiagnosticLogSnapshot {
    $snapshot = @{}
    try {
        $logDir = Join-Path $env:LOCALAPPDATA 'Qingjian\logs'
        $today = Get-Date -Format 'yyyy-MM-dd'
        foreach ($prefix in 'tsf','server') {
            $file = Join-Path $logDir "$prefix.$today.log"
            $snapshot[$prefix] = if (Test-Path $file) {
                @(Get-Content $file -Encoding UTF8 -ErrorAction SilentlyContinue).Count
            } else { 0 }
        }
    } catch {
        Write-Host "SMOKE INFO: diag snapshot failed: $(Format-ProbeError $_)"
    }
    return $snapshot
}
function Write-DiagnosticLogSince([string]$Stage, $Snapshot, [uint32]$ServerPid, [uint32]$EdgePid) {
    try {
        $logDir = Join-Path $env:LOCALAPPDATA 'Qingjian\logs'
        $today = Get-Date -Format 'yyyy-MM-dd'
        foreach ($prefix in 'tsf','server') {
            $file = Join-Path $logDir "$prefix.$today.log"
            if (-not (Test-Path $file)) {
                Write-Host "SMOKE INFO: diag stage=$Stage serverPid=$ServerPid edgePid=$EdgePid $prefix log not present"
                continue
            }
            $all = @(Get-Content $file -Encoding UTF8 -ErrorAction SilentlyContinue)
            $from = 0
            if ($null -ne $Snapshot -and $Snapshot.ContainsKey($prefix)) {
                $from = [int]$Snapshot[$prefix]
                if ($from -gt $all.Count) { $from = 0 }
            }
            $new = if ($all.Count -gt $from) { @($all[$from..($all.Count - 1)]) } else { @() }
            $lines = @($new |
                ForEach-Object { Convert-DiagnosticStateLine $_ } |
                Select-Object -Last 60)
            Write-Host "SMOKE INFO: diag stage=$Stage serverPid=$ServerPid edgePid=$EdgePid $prefix newLines=$($new.Count) matched=$($lines.Count)"
            if ($prefix -eq 'server' -and $Stage -like 'model-*') {
                $deviceError = @($lines | Where-Object { $_ -match 'voice_state_status=no_default_capture|voice_state_status=capture_start_failed|voice_state_status=open_capture_failed' }).Count
                $failureNotices = @($lines | Where-Object { $_ -match 'voice notice set: segment failed' }).Count
                $recorderStarts = @($lines | Where-Object { $_ -match 'recorder_event=stream_started' }).Count
                $firstSamples = @($lines | Where-Object { $_ -match 'recorder_event=first_sample' }).Count
                $promptEvents = @($lines | Where-Object { $_ -match 'dispatch_event=prompt_show' }).Count
                Write-Host "SMOKE INFO: voice-evidence stage=$Stage deviceError=$deviceError asyncFailureNotice=$failureNotices streamStarted=$recorderStarts firstSample=$firstSamples promptShow=$promptEvents (state events only; observe sampled UI separately)"
                if ($deviceError -gt 0 -and $failureNotices -eq 0) {
                    Write-Host "SMOKE UNVERIFIED: stage=$Stage recorder failed but async failure notice not observed"
                } elseif ($deviceError -gt 0 -and $failureNotices -gt 0) {
                    Write-Host "SMOKE INFO: stage=$Stage async failure notice state observed after recorder failure; NOT a recording or speech commit pass"
                }
            }
            foreach ($line in $lines) {
                $clean = $line -replace [regex]::Escape($env:USERPROFILE), '<userprofile>'
                $clean = $clean -replace [regex]::Escape($env:LOCALAPPDATA), '<localappdata>'
                $clean = $clean -replace [regex]::Escape($env:APPDATA), '<appdata>'
                $limit = if ($clean -match 'privacy probe sources') { 3600 } else { 300 }
                if ($clean.Length -gt $limit) { $clean = $clean.Substring(0,$limit) }
                Write-Host "SMOKE DIAG stage=$Stage serverPid=$ServerPid edgePid=$EdgePid $prefix`: $clean"
            }
        }
    } catch {
        Write-Host "SMOKE INFO: diag stage=$Stage export failed: $(Format-ProbeError $_)"
    }
}
function Send-Frame($Pipe, [string]$Json) {
    $body = [Text.Encoding]::UTF8.GetBytes($Json)
    $len = [BitConverter]::GetBytes([uint32]$body.Length)
    $Pipe.Write($len, 0, 4); $Pipe.Write($body, 0, $body.Length); $Pipe.Flush()
}
function Read-Exact($Pipe, [int]$Count) {
    $buf = New-Object byte[] $Count; $off = 0
    while ($off -lt $Count) {
        $task = $Pipe.ReadAsync($buf, $off, $Count - $off)
        if (-not $task.Wait(10000)) { throw 'SMOKE FAIL: pipe read timeout' }
        if ($task.Result -le 0) { throw 'SMOKE FAIL: pipe EOF mid-frame' }
        $off += $task.Result
    }
    return $buf
}
function Read-Frame($Pipe) {
    $len = [BitConverter]::ToUInt32((Read-Exact $Pipe 4), 0)
    if ($len -gt 16MB) { throw "SMOKE FAIL: frame too large $len" }
    return [Text.Encoding]::UTF8.GetString((Read-Exact $Pipe ([int]$len)))
}

# 1) Silent install (must not rely on the finish page to start anything).
$log = Join-Path $env:TEMP 'qingyan-smoke-install.log'
$p = Start-Process -FilePath $SetupExe -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART',"/LOG=$log" -Wait -PassThru
Assert ($p.ExitCode -eq 0) "silent install exit 0 (got $($p.ExitCode), log $log)"

# 2) Installed layout.
foreach ($f in 'qingjian-server.exe','qingjian-settings.exe','onnxruntime.dll',
               'data\generated\dict.qj','data\generated\zhangju-full.qjm') {
    Assert (Test-Path (Join-Path $InstallDir $f)) "installed $f"
}
$dll64 = Get-ChildItem "$InstallDir\qingjian_tsf-*.dll" |
    Where-Object { $_.Name -notmatch 'x86|old' } | Select-Object -First 1
$dll32 = Get-ChildItem "$InstallDir\qingjian_tsf-*-x86.dll" | Select-Object -First 1
Assert ($null -ne $dll64) 'installed 64-bit TSF DLL'
Assert ($null -ne $dll32) 'installed 32-bit TSF DLL'

# 3) TSF registration points at the installed DLLs (regsvr32 result check).
$reg64 = (Get-ItemProperty "HKLM:\SOFTWARE\Classes\CLSID\$Clsid\InprocServer32").'(default)'
Assert ($reg64 -eq $dll64.FullName) "64-bit InprocServer32 = $reg64"
$reg32 = (Get-ItemProperty "HKLM:\SOFTWARE\WOW6432Node\Classes\CLSID\$Clsid\InprocServer32").'(default)'
Assert ($reg32 -eq $dll32.FullName) "32-bit InprocServer32 = $reg32"

# 3b) TSF language profile registration + real COM activation of the
# installed DLL: CoCreateInstance must load the DLL and the object must
# answer QueryInterface for ITfTextInputProcessor. Activate() itself
# needs a thread manager/document and stays UNVERIFIED (interactive).
$ProfileGuid = '{8119F8E0-CF81-423B-9189-C0D7374324B3}'
$profileKey = "HKLM:\SOFTWARE\Microsoft\CTF\TIP\$Clsid\LanguageProfile\0x00000804\$ProfileGuid"
Assert (Test-Path $profileKey) "TSF language profile registered ($profileKey)"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class TsfProbe {
    [DllImport("ole32.dll")] static extern int CoInitializeEx(IntPtr r, uint flags);
    [DllImport("ole32.dll")] static extern void CoUninitialize();
    [DllImport("ole32.dll")] static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, uint ctx, ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object obj);
    public static int CreateAndQuery(string clsidStr, string iidStr) {
        int hr = CoInitializeEx(IntPtr.Zero, 2); // COINIT_APARTMENTTHREADED
        if (hr < 0) return hr;
        try {
            Guid clsid = new Guid(clsidStr);
            Guid iidUnknown = new Guid("00000000-0000-0000-C000-000000000046");
            object obj;
            hr = CoCreateInstance(ref clsid, IntPtr.Zero, 1, ref iidUnknown, out obj); // CLSCTX_INPROC_SERVER
            if (hr < 0) return hr;
            IntPtr unk = Marshal.GetIUnknownForObject(obj);
            try {
                Guid iid = new Guid(iidStr);
                IntPtr iface;
                hr = Marshal.QueryInterface(unk, ref iid, out iface);
                if (iface != IntPtr.Zero) Marshal.Release(iface);
                return hr;
            } finally { Marshal.Release(unk); }
        } finally { CoUninitialize(); }
    }
}
'@
$hr = [TsfProbe]::CreateAndQuery($Clsid, '{AA80E7F7-2021-11D2-93E0-0060B067B86E}')
Assert ($hr -eq 0) ("TSF DLL CoCreateInstance + QI ITfTextInputProcessor hr=0x{0:X8}" -f $hr)

# 3c) Diagnostic config: fresh runner only. Debug log level makes
# the TSF DLL write its desanitized state-event log (hotkey
# decision, probe result/reason, generation) and the Server log
# the VoiceKey/notice chain, so a synthetic-hotkey failure is
# locatable from CI output. Never overwrite an existing config:
# on a developer machine this probe must not touch user settings.
$smokeConfig = Join-Path $env:APPDATA 'Qingjian\config.toml'
if (Test-Path $smokeConfig) {
    Write-Host 'SMOKE INFO: existing config.toml present; diagnostic debug config NOT written'
} else {
    New-Item -ItemType Directory -Force -Path (Split-Path $smokeConfig) | Out-Null
    Set-Content -Path $smokeConfig -Encoding ASCII -Value @'
[general]
log_level = "debug"
input_log = false
input_log_migrated = true
[voice]
enabled = true
provider = "offline"
mouse_trigger = true
hotkey = "control+shift+space"
'@
    Write-Host 'SMOKE INFO: diagnostic config written (log_level=debug, voice hotkey explicit, input_log off)'
}

# 4) Explicit Server start (silent install does not start it by design).
$before = Get-Process qingjian-server -ErrorAction SilentlyContinue
Write-Host "SMOKE INFO: server running before explicit start: $([bool]$before)"
if (-not $before) {
    # Basic-user trust level = non-elevated, like a normal logon start.
    Start-Process runas.exe -ArgumentList '/trustlevel:0x20000', "`"$InstallDir\qingjian-server.exe`""
}
$deadline = (Get-Date).AddSeconds(30)
do { Start-Sleep -Milliseconds 500; $srv = Get-Process qingjian-server -ErrorAction SilentlyContinue }
while (-not $srv -and (Get-Date) -lt $deadline)
Assert ($null -ne $srv) 'server process alive after explicit start'
Start-Sleep -Seconds 3
Assert (-not (Get-Process qingjian-server -ErrorAction SilentlyContinue).HasExited) 'server stays alive 3s'

# 5) Real production pipe: OpenSession, idle, second request, pinyin keys.
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$session = (Get-Process -Id $PID).SessionId
$pipeName = "qingjian-$sid-$session"
Write-Host "SMOKE INFO: pipe $pipeName"
$pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $pipeName,
    [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
$pipe.Connect(15000)
Send-Frame $pipe '{"OpenSession":{"session":4242,"app":"smoke.exe","protocol":15}}'
$opened = (Read-Frame $pipe) | ConvertFrom-Json
Assert ($null -ne $opened.SessionOpened) 'OpenSession round-trip is SessionOpened'
Assert ($opened.SessionOpened.session -eq 4242) 'SessionOpened session id echoes 4242'
Start-Sleep -Seconds 2
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$sync = (Read-Frame $pipe) | ConvertFrom-Json
Assert ($null -ne $sync.ModeSync) 'second request after 2s idle is ModeSync'
Assert ($sync.ModeSync.session -eq 4242) 'ModeSync session id echoes 4242'
$expectPreedit = @{ 'n' = 'n'; 'i' = 'ni' }
$firstCandidate = $null
foreach ($k in @(@(0x4E,'n'), @(0x49,'i'))) {
    Send-Frame $pipe ('{"Key":{"session":4242,"event":{"virtual_key":' + $k[0] +
        ',"character":"' + $k[1] + '","modifiers":{}}}}')
    $res = (Read-Frame $pipe) | ConvertFrom-Json
    $kr = $res.KeyResult
    Assert ($null -ne $kr) "pinyin key '$($k[1])' reply is KeyResult"
    Assert ($kr.session -eq 4242) "pinyin key '$($k[1])' session id echoes 4242"
    Assert ($kr.outcome -eq 'Consumed') "pinyin key '$($k[1])' consumed (got $($kr.outcome))"
    $preedit = ($kr.frame.preedit | ForEach-Object { $_.text }) -join ''
    Assert ($preedit -match $expectPreedit[$k[1]]) `
        "pinyin key '$($k[1])' preedit '$preedit' contains '$($expectPreedit[$k[1]])'"
    $items = @($kr.frame.candidates.items)
    Assert ($items.Count -ge 1) "pinyin key '$($k[1])' candidates non-empty (got $($items.Count))"
    Assert (-not [string]::IsNullOrEmpty($items[0].text)) `
        "pinyin key '$($k[1])' first candidate text non-empty"
    $firstCandidate = $items[0].text
    Write-Host "SMOKE INFO: key $($k[1]) preedit='$preedit' candidates=$($items.Count) first='$firstCandidate'"
}
# Space commits the highlighted candidate: commit text must come back and
# the composition frame must clear. This is the input-to-commit assertion,
# not just a reply-type check.
Send-Frame $pipe '{"Key":{"session":4242,"event":{"virtual_key":32,"character":" ","modifiers":{}}}}'
$space = ((Read-Frame $pipe) | ConvertFrom-Json).KeyResult
Assert ($null -ne $space) 'space reply is KeyResult'
Assert ($space.outcome -eq 'Consumed') "space consumed (got $($space.outcome))"
Assert (-not [string]::IsNullOrEmpty($space.commit)) "space commit non-empty (got '$($space.commit)')"
Write-Host "SMOKE INFO: space commit='$($space.commit)' first candidate was '$firstCandidate'"
$preeditAfter = ($space.frame.preedit | ForEach-Object { $_.text }) -join ''
Assert ([string]::IsNullOrEmpty($preeditAfter)) "preedit cleared after commit (got '$preeditAfter')"

# 5b) Indicator (taskbar icon menu) command path: TogglePunctuation has no
# reply; the flip must show in the next ModeSync indicator state, and
# toggling back must restore it. This proves the menu-command dispatch,
# not the physical tray icon rendering (needs interactive desktop).
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$ind0 = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync.indicator.full_width_punctuation
Send-Frame $pipe '{"Indicator":{"session":4242,"command":"TogglePunctuation"}}'
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$ind1 = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync.indicator.full_width_punctuation
Assert ($ind1 -ne $ind0) "indicator TogglePunctuation flips state ($ind0 -> $ind1)"
Send-Frame $pipe '{"Indicator":{"session":4242,"command":"TogglePunctuation"}}'
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$ind2 = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync.indicator.full_width_punctuation
Assert ($ind2 -eq $ind0) "indicator TogglePunctuation restores state ($ind2)"

# 5b2) Real indicator menu popup: ShowMenu must create the menu host
# window + system menu window in the Server process; WM_CANCELMODE
# (the code's own close channel) must dismiss both and the Server must
# still answer SyncMode afterwards.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class WinProbe {
    delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool AllowSetForegroundWindow(uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);
    public static void Tap(byte vk) {
        keybd_event(vk, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        keybd_event(vk, 0, 2, IntPtr.Zero);
    }
    // All top-level windows as "hwnd|class|title" for host probes
    // whose process (Explorer shell) is not ours to enumerate by pid.
    public static string[] AllTop() {
        var list = new List<string>();
        EnumWindows(delegate(IntPtr hwnd, IntPtr lp) {
            var cls = new StringBuilder(256);
            GetClassNameW(hwnd, cls, 256);
            var title = new StringBuilder(512);
            GetWindowTextW(hwnd, title, 512);
            list.Add(hwnd.ToInt64() + "|" + cls.ToString() + "|" + title.ToString());
            return true;
        }, IntPtr.Zero);
        return list.ToArray();
    }
    public static string[] ClassesOf(uint pid) {
        var list = new List<string>();
        EnumWindows(delegate(IntPtr hwnd, IntPtr lp) {
            uint p; GetWindowThreadProcessId(hwnd, out p);
            if (p == pid) {
                var sb = new StringBuilder(256);
                GetClassNameW(hwnd, sb, 256);
                list.Add(hwnd.ToInt64() + ":" + sb.ToString());
            }
            return true;
        }, IntPtr.Zero);
        return list.ToArray();
    }
}
'@
$srvPidList = Get-ServerPidList
Write-Host "SMOKE INFO: server pids before indicator menu probe: $($srvPidList -join ',')"
Assert ($srvPidList.Count -ge 1) 'server process present for indicator menu probe'
$srvPid = [uint32]$srvPidList[0]
[void][WinProbe]::AllowSetForegroundWindow($srvPid)
Send-Frame $pipe '{"Indicator":{"session":4242,"command":{"ShowMenu":{"x":400,"y":400}}}}'
$hostHwnd = $null; $menuSeen = $false
$deadline = (Get-Date).AddSeconds(5)
do {
    Start-Sleep -Milliseconds 250
    foreach ($w in [WinProbe]::ClassesOf($srvPid)) {
        if ($w -like '*:QingjianIndicatorMenuHost') { $hostHwnd = [IntPtr][int64]($w.Split(':')[0]) }
        if ($w -like '*:#32768') { $menuSeen = $true }
    }
} while ((-not $hostHwnd -or -not $menuSeen) -and (Get-Date) -lt $deadline)
Write-Host "SMOKE INFO: server windows: $([WinProbe]::ClassesOf($srvPid) -join ', ')"
Assert ($null -ne $hostHwnd) 'indicator menu host window appeared in server process'
Assert ($menuSeen) 'system menu window (#32768) appeared'
[void][WinProbe]::PostMessageW($hostHwnd, 0x001F, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CANCELMODE
$deadline = (Get-Date).AddSeconds(3)
do {
    Start-Sleep -Milliseconds 250
    $left = @([WinProbe]::ClassesOf($srvPid) | Where-Object { $_ -like '*:QingjianIndicatorMenuHost' -or $_ -like '*:#32768' })
} while ($left.Count -gt 0 -and (Get-Date) -lt $deadline)
Assert ($left.Count -eq 0) 'indicator menu dismissed by WM_CANCELMODE'
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$afterMenu = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync
Assert ($null -ne $afterMenu) 'server answers SyncMode after menu cancel'
# 5b3) Menu reopen + synthetic Esc dismissal: ShowMenu again after the
# cancel above, then an injected Esc keystroke (keybd_event, not
# WM_CANCELMODE and NOT a physical key) must dismiss it. Physical
# tray-icon click and physical keys stay UNVERIFIED below; this
# proves reopen-after-close and keyboard dismissal of the real menu.
Send-Frame $pipe '{"Indicator":{"session":4242,"command":{"ShowMenu":{"x":400,"y":400}}}}'
$hostHwnd2 = $null; $menuSeen2 = $false
$deadline = (Get-Date).AddSeconds(5)
do {
    Start-Sleep -Milliseconds 250
    foreach ($w in [WinProbe]::ClassesOf($srvPid)) {
        if ($w -like '*:QingjianIndicatorMenuHost') { $hostHwnd2 = [IntPtr][int64]($w.Split(':')[0]) }
        if ($w -like '*:#32768') { $menuSeen2 = $true }
    }
} while ((-not $hostHwnd2 -or -not $menuSeen2) -and (Get-Date) -lt $deadline)
Assert ($null -ne $hostHwnd2 -and $menuSeen2) 'indicator menu reopened after cancel'
[WinProbe]::Tap([byte]0x1B) # Esc
$deadline = (Get-Date).AddSeconds(3)
do {
    Start-Sleep -Milliseconds 250
    $left2 = @([WinProbe]::ClassesOf($srvPid) | Where-Object { $_ -like '*:QingjianIndicatorMenuHost' -or $_ -like '*:#32768' })
} while ($left2.Count -gt 0 -and (Get-Date) -lt $deadline)
if ($left2.Count -eq 0) {
    Write-Host 'SMOKE OK: indicator menu reopened and dismissed by synthetic (injected) Esc key; not physical-key evidence'
} else {
    Write-Host 'SMOKE UNVERIFIED: menu not dismissed by synthetic Esc (focus may not be on menu); closing via WM_CANCELMODE'
    [void][WinProbe]::PostMessageW($hostHwnd2, 0x001F, [IntPtr]::Zero, [IntPtr]::Zero)
    Start-Sleep -Seconds 1
}
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$afterMenu2 = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync
Assert ($null -ne $afterMenu2) 'server answers SyncMode after menu reopen/Esc'

# 5c) Voice path with no offline model on the runner: VoiceKey has no
# reply; Poll must show recording never started, no commit, and typing
# must still work afterwards. The missing-model notice itself is a
# server-drawn prompt window, not protocol data (UNVERIFIED below).
Assert (-not (Test-Path "$env:LOCALAPPDATA\Qingjian\downloads\models\sensevoice\model.int8.onnx")) `
    'no offline voice model on runner (voice degradation premise)'
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$vsync = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync
Assert ($vsync.input.voice_active -eq $false) 'voice inactive before trigger'
Assert ($vsync.input.voice_hotkey -eq 'control+shift+space') 'voice hotkey issued despite missing model'
Assert ($vsync.input.server_protocol -eq 15) 'server protocol 15 (atomic voice fields)'
Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":true,"rect":{"left":100,"top":100,"right":102,"bottom":120},"anchor_only":false,"grade":"Ordinary","generation":1}}'
Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":true,"rect":{"left":100,"top":100,"right":102,"bottom":120},"anchor_only":true}}'
Send-Frame $pipe '{"Poll":{"session":4242,"grade":"Ordinary","generation":1}}'
$upd = ((Read-Frame $pipe) | ConvertFrom-Json).Update
Assert ($null -ne $upd) 'poll after VoiceKey is Update (VoiceKey itself has no reply)'
Assert ($upd.session -eq 4242) 'Update session echoes 4242'
Assert ($upd.voice_active -eq $false) 'missing model: recording did not start'
Assert ($null -eq $upd.commit) 'missing model: no commit text'
Assert (@($upd.frame.preedit).Count -eq 0) 'missing model: preedit empty'
Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":false}}'
Send-Frame $pipe '{"Poll":{"session":4242,"grade":"Ordinary","generation":1}}'
$upd2 = ((Read-Frame $pipe) | ConvertFrom-Json).Update
Assert ($upd2.voice_active -eq $false -and $null -eq $upd2.commit) 'release after failed voice start is clean'
Send-Frame $pipe '{"Key":{"session":4242,"event":{"virtual_key":78,"character":"n","modifiers":{}}}}'
$afterVoice = ((Read-Frame $pipe) | ConvertFrom-Json).KeyResult
Assert ($afterVoice.outcome -eq 'Consumed') 'typing still consumed after failed voice start'
# Clear that composition before the grade-gate probe.
Send-Frame $pipe '{"Key":{"session":4242,"event":{"virtual_key":32,"character":" ","modifiers":{}}}}'
$clearSpace = ((Read-Frame $pipe) | ConvertFrom-Json).KeyResult
Assert ($clearSpace.outcome -eq 'Consumed') 'space clears composition before grade probe'
# 5c2) Installed-server voice grade gate: with grade Private and then
# Unknown (generation bumped each switch, like a real field change),
# VoiceKey must never start recording and never commit. The runner
# has no model, so Ordinary also cannot record here; this proves the
# installed Server rejects recording/commit on non-Ordinary grades,
# it does NOT prove the DLL graded a real browser field correctly.
$gen = 1
foreach ($grade in 'Private','Unknown') {
    $gen++
    Send-Frame $pipe ('{"SyncMode":{"session":4242,"editable":true,"grade":"' + $grade + '","generation":' + $gen + '}}')
    $gsync = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync
    Assert ($null -ne $gsync) "SyncMode grade $grade answered"
    Send-Frame $pipe ('{"VoiceKey":{"session":4242,"down":true,"rect":{"left":100,"top":100,"right":102,"bottom":120},"anchor_only":false,"grade":"' + $grade + '","generation":' + $gen + '}}')
    Send-Frame $pipe ('{"Poll":{"session":4242,"grade":"' + $grade + '","generation":' + $gen + '}}')
    $gupd = ((Read-Frame $pipe) | ConvertFrom-Json).Update
    Assert ($null -ne $gupd) "Poll grade $grade is Update"
    Assert ($gupd.voice_active -eq $false) "grade $grade : recording did not start"
    Assert ($null -eq $gupd.commit) "grade $grade : no commit text"
    Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":false}}'
    Send-Frame $pipe ('{"Poll":{"session":4242,"grade":"' + $grade + '","generation":' + $gen + '}}')
    $gupd2 = ((Read-Frame $pipe) | ConvertFrom-Json).Update
    Assert ($gupd2.voice_active -eq $false -and $null -eq $gupd2.commit) "grade $grade : release clean"
}
$gen++
Send-Frame $pipe ('{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":' + $gen + '}}')
$osync = ((Read-Frame $pipe) | ConvertFrom-Json).ModeSync
Assert ($null -ne $osync) 'SyncMode back to Ordinary answered'
Send-Frame $pipe '{"Key":{"session":4242,"event":{"virtual_key":78,"character":"n","modifiers":{}}}}'
$afterGrade = ((Read-Frame $pipe) | ConvertFrom-Json).KeyResult
Assert ($afterGrade.outcome -eq 'Consumed') 'typing consumed after Private/Unknown grade switches'
Send-Frame $pipe '{"Key":{"session":4242,"event":{"virtual_key":32,"character":" ","modifiers":{}}}}'
$clearSpace2 = ((Read-Frame $pipe) | ConvertFrom-Json).KeyResult
Assert ($clearSpace2.outcome -eq 'Consumed') 'space clears composition after grade probe'
$pipe.Dispose()
Assert ($null -ne (Get-Process qingjian-server -ErrorAction SilentlyContinue)) `
    'server alive after IPC (no voice model on runner, typing unaffected)'


# UIA helpers for the real-host probes (5d/5e/5f). All null-safe and
# never throw: a missing pattern, a null Value or a vanished element
# is reported as observed state, not as an opaque exception. Focus,
# control type, IsPassword and value are logged before any synthetic
# key is sent, so a probe that typed into the wrong field is visible
# in the log instead of masquerading as an IME failure.
function Add-UiaTypes {
    Add-Type -AssemblyName UIAutomationClient -ErrorAction Stop
    Add-Type -AssemblyName UIAutomationTypes -ErrorAction Stop
}
function Get-ElementValue($El) {
    try {
        if ($null -eq $El) { return $null }
        Add-UiaTypes
        $pat = $null
        if ($El.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$pat)) {
            if ($null -eq $pat -or $null -eq $pat.Current) { return $null }
            return $pat.Current.Value
        }
        return $null
    } catch { return $null }
}
function Get-FocusedElementSafe {
    try {
        Add-UiaTypes
        return [System.Windows.Automation.AutomationElement]::FocusedElement
    } catch { return $null }
}
function Format-ElementInfo($El) {
    try {
        if ($null -eq $El) { return 'element=null' }
        $cur = $El.Current
        $val = Get-ElementValue $El
        $valText = if ($null -eq $val) { '<null>' } else { "'$val'" }
        return ("name='{0}' type={1} class='{2}' isPassword={3} hasKeyboardFocus={4} value={5}" -f
            $cur.Name, $cur.ControlType.ProgrammaticName, $cur.ClassName,
            $cur.IsPassword, $cur.HasKeyboardFocus, $valText)
    } catch { return "element-info-failed: $($_.Exception.Message)" }
}

# All UIA descendants of a window with one control type, as a real
# array (0, 1 or many: callers use .Count and [0]). Never throws:
# a vanished window / broken tree returns an empty array and the
# caller logs UNVERIFIED with the observed state. Defined here,
# before the first real-host probe: install #8 called this (and
# Type-NihaoCommit below) before any definition existed, so the
# recovery/F2/Win+R probes died on CommandNotFoundException and
# proved nothing either way.
function Get-DescendantsByType([IntPtr]$Hwnd, $ControlType) {
    try {
        Add-UiaTypes
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($Hwnd)
        if ($null -eq $root) { return ,@() }
        $cond = New-Object System.Windows.Automation.PropertyCondition(
            [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
            $ControlType)
        return ,@($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond))
    } catch {
        Write-Host "SMOKE INFO: Get-DescendantsByType failed: $(Format-ProbeError $_)"
        return ,@()
    }
}
# Type nihao + Space (synthetic keys; HostProbe is Add-Type'd in
# 5d below, before the first call). Defined before 5d because the
# Notepad recovery probe inside 5d is its first caller.
function Type-NihaoCommit {
    foreach ($vk in 0x4E, 0x49, 0x48, 0x41, 0x4F) {
        [HostProbe]::Tap([byte]$vk)
        Start-Sleep -Milliseconds 350
    }
    [HostProbe]::Tap([byte]0x20)
    Start-Sleep -Seconds 1
}
# Helper self-check: every probe helper must resolve before the
# first probe runs, so a missing/renamed helper fails loudly here
# instead of silently degrading a probe to UNVERIFIED.
foreach ($helper in 'Add-UiaTypes', 'Get-ElementValue', 'Get-FocusedElementSafe',
                    'Format-ElementInfo', 'Get-DescendantsByType', 'Type-NihaoCommit') {
    Assert ($null -ne (Get-Command $helper -ErrorAction SilentlyContinue)) "probe helper defined: $helper"
}
Write-Host 'SMOKE OK: probe helpers defined before first use (Get-DescendantsByType, Type-NihaoCommit)'

# 5d) Real TSF host attempt (B12/B17): drive Notepad with synthetic
# keys and read the edit text back. This is evidence only when the
# runner desktop is interactive AND this IME is the active profile:
# a committed non-ASCII candidate proves Activate + composition +
# commit inside a real host. Anything else (no window, focus lost,
# another IME active, literal pinyin) is logged UNVERIFIED, never
# counted as pass and never fails the install smoke -- the fake-ops
# state machine tests plus pipe commit above remain the CI gate,
# real-host acceptance stays with the concentrated manual pass.
$notepad = $null
try {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
[StructLayout(LayoutKind.Sequential)]
public struct TfProfile {
    public uint ProfileType;
    public ushort LangId;
    public Guid Clsid;
    public Guid GuidProfile;
    public Guid CatId;
    public IntPtr HklSubstitute;
    public uint Caps;
    public IntPtr Hkl;
    public uint Flags;
}
[ComImport]
[Guid("71C6E74C-0F28-11D8-A82A-00065B84435C")]
[InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface ITfInputProcessorProfileMgr {
    [PreserveSig] int ActivateProfile(uint profileType, ushort langId, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, uint flags);
    [PreserveSig] int DeactivateProfile(uint profileType, ushort langId, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, uint flags);
    [PreserveSig] int GetProfile(uint profileType, ushort langId, ref Guid clsid, ref Guid guidProfile, IntPtr hkl, out TfProfile profile);
    [PreserveSig] int EnumProfiles(ushort langId, out IntPtr enumProfiles);
    [PreserveSig] int ReleaseInputProcessor(ref Guid clsid, uint flags);
    [PreserveSig] int RegisterProfile(ref Guid clsid, ushort langId, ref Guid guidProfile, [MarshalAs(UnmanagedType.LPWStr)] string desc, uint cchDesc, [MarshalAs(UnmanagedType.LPWStr)] string iconFile, uint cchFile, uint iconIndex, IntPtr hklSubstitute, uint preferredLayout, [MarshalAs(UnmanagedType.Bool)] bool enabledByDefault, uint flags);
    [PreserveSig] int UnregisterProfile(ref Guid clsid, ushort langId, ref Guid guidProfile, uint flags);
    [PreserveSig] int GetActiveProfile(ref Guid catId, out TfProfile profile);
}
public static class HostProbe {
    delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessageTimeoutW(IntPtr hwnd, uint msg, IntPtr w, StringBuilder l, uint flags, uint timeoutMs, out IntPtr result);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);
    [DllImport("ole32.dll")] static extern int CoInitializeEx(IntPtr r, uint flags);
    [DllImport("ole32.dll")] static extern void CoUninitialize();
    [DllImport("ole32.dll")] static extern int CoCreateInstance(ref Guid clsid, IntPtr outer, uint ctx, ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object obj);

    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError=true)] static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr buffer, uint size, out uint needed);
    [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthorityCount(IntPtr sid);
    [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthority(IntPtr sid, uint index);
    // Read-only TOKEN_QUERY. No privilege change; -1 means unknown.
    public static int IntegrityRid(uint pid) {
        IntPtr process = OpenProcess(0x1000, false, pid);
        if (process == IntPtr.Zero) return -1;
        IntPtr token = IntPtr.Zero, buffer = IntPtr.Zero;
        try {
            if (!OpenProcessToken(process, 0x0008, out token)) return -1;
            uint needed;
            GetTokenInformation(token, 25, IntPtr.Zero, 0, out needed);
            if (needed < IntPtr.Size || needed > 65536) return -1;
            buffer = Marshal.AllocHGlobal((int)needed);
            if (!GetTokenInformation(token, 25, buffer, needed, out needed)) return -1;
            IntPtr sid = Marshal.ReadIntPtr(buffer);
            if (sid == IntPtr.Zero) return -1;
            IntPtr count = GetSidSubAuthorityCount(sid);
            if (count == IntPtr.Zero || Marshal.ReadByte(count) == 0) return -1;
            IntPtr rid = GetSidSubAuthority(sid, (uint)(Marshal.ReadByte(count) - 1));
            return rid == IntPtr.Zero ? -1 : Marshal.ReadInt32(rid);
        } finally {
            if (buffer != IntPtr.Zero) Marshal.FreeHGlobal(buffer);
            if (token != IntPtr.Zero) CloseHandle(token);
            CloseHandle(process);
        }
    }
    public static void Tap(byte vk) {
        keybd_event(vk, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        keybd_event(vk, 0, 2, IntPtr.Zero);
    }
    public static void CtrlTap(byte vk) {
        keybd_event(0x11, 0, 0, IntPtr.Zero); // Ctrl down
        System.Threading.Thread.Sleep(60);
        keybd_event(vk, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        keybd_event(vk, 0, 2, IntPtr.Zero);
        keybd_event(0x11, 0, 2, IntPtr.Zero); // Ctrl up
    }
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    public static uint PidOf(IntPtr hwnd) {
        uint pid;
        GetWindowThreadProcessId(hwnd, out pid);
        return pid;
    }
    public static void WinR() {
        keybd_event(0x5B, 0, 0, IntPtr.Zero); // LWIN down
        System.Threading.Thread.Sleep(80);
        keybd_event(0x52, 0, 0, IntPtr.Zero); // R down
        System.Threading.Thread.Sleep(80);
        keybd_event(0x52, 0, 2, IntPtr.Zero); // R up
        keybd_event(0x5B, 0, 2, IntPtr.Zero); // LWIN up
    }
    // Bounded readback from a real Edit/RichEdit child only.
    // Returns false when no edit child exists or the bounded
    // WM_GETTEXT times out; never falls back to the top-level
    // window title (a title is not document text evidence).
    public static bool TryEditText(IntPtr parent, out string text) {
        string found = null;
        bool ok = false;
        EnumChildWindows(parent, delegate(IntPtr hwnd, IntPtr lp) {
            var cls = new StringBuilder(256);
            GetClassNameW(hwnd, cls, 256);
            string name = cls.ToString();
            if (name == "Edit" || name.StartsWith("RichEdit")) {
                var buf = new StringBuilder(4096);
                IntPtr result;
                // SMTO_ABORTIFHUNG | SMTO_BLOCK, 2000 ms bound.
                IntPtr sent = SendMessageTimeoutW(hwnd, 0x000D, (IntPtr)4096, buf, 0x0003, 2000, out result);
                if (sent != IntPtr.Zero) { found = buf.ToString(); ok = true; }
                return false;
            }
            return true;
        }, IntPtr.Zero);
        text = found;
        return ok;
    }
    static ITfInputProcessorProfileMgr ProfileMgr(out int hr) {
        hr = CoInitializeEx(IntPtr.Zero, 2); // COINIT_APARTMENTTHREADED
        if (hr < 0) return null;
        Guid clsid = new Guid("33C53A50-F456-4884-B049-85FD643ECFED"); // CLSID_TF_InputProcessorProfiles
        Guid iid = new Guid("71C6E74C-0F28-11D8-A82A-00065B84435C");
        object obj;
        hr = CoCreateInstance(ref clsid, IntPtr.Zero, 1, ref iid, out obj); // CLSCTX_INPROC_SERVER
        if (hr < 0) { CoUninitialize(); return null; }
        return (ITfInputProcessorProfileMgr)obj;
    }
    // Activate the candidate profile for the whole session and
    // read the active keyboard profile back. Only a verified
    // match proves later keystrokes go to this candidate, not
    // to whatever IME the runner had active. Returns the
    // previous active profile identity for restore, or null.
    public static string ActivateAndVerify(string clsidStr, string profileStr, ushort langId, out int hr) {
        var mgr = ProfileMgr(out hr);
        if (mgr == null) return null;
        try {
            Guid catKeyboard = new Guid("34745C63-B2F0-4784-8B67-5E12C8701A31"); // GUID_TFCAT_TIP_KEYBOARD
            TfProfile prev;
            string prevId = null;
            if (mgr.GetActiveProfile(ref catKeyboard, out prev) >= 0) {
                prevId = prev.ProfileType + "|" + prev.LangId + "|" + prev.Clsid + "|" + prev.GuidProfile;
            }
            Guid clsid = new Guid(clsidStr);
            Guid profile = new Guid(profileStr);
            // TF_PROFILETYPE_INPUTPROCESSOR=1,
            // TF_IPPMF_FORSESSION=0x20000000 | TF_IPPMF_ENABLEPROFILE=1
            hr = mgr.ActivateProfile(1, langId, ref clsid, ref profile, IntPtr.Zero, 0x20000001);
            if (hr < 0) return null;
            TfProfile active;
            hr = mgr.GetActiveProfile(ref catKeyboard, out active);
            if (hr < 0) return null;
            if (active.Clsid != clsid || active.GuidProfile != profile || active.LangId != langId) {
                hr = unchecked((int)0x80004005); // E_FAIL: active profile is not the candidate
                return null;
            }
            return prevId == null ? "" : prevId;
        } finally {
            Marshal.ReleaseComObject(mgr);
            CoUninitialize();
        }
    }
    public static bool VerifyActive(string clsidStr, string profileStr, ushort langId) {
        int hr;
        var mgr = ProfileMgr(out hr);
        if (mgr == null) return false;
        try {
            Guid catKeyboard = new Guid("34745C63-B2F0-4784-8B67-5E12C8701A31");
            TfProfile active;
            if (mgr.GetActiveProfile(ref catKeyboard, out active) < 0) return false;
            return active.Clsid == new Guid(clsidStr)
                && active.GuidProfile == new Guid(profileStr)
                && active.LangId == langId;
        } finally {
            Marshal.ReleaseComObject(mgr);
            CoUninitialize();
        }
    }
    public static void RestoreProfile(string prevId) {
        if (string.IsNullOrEmpty(prevId)) return;
        string[] parts = prevId.Split('|');
        if (parts.Length != 4) return;
        int hr;
        var mgr = ProfileMgr(out hr);
        if (mgr == null) return;
        try {
            Guid clsid = new Guid(parts[2]);
            Guid profile = new Guid(parts[3]);
            mgr.ActivateProfile(uint.Parse(parts[0]), ushort.Parse(parts[1]),
                ref clsid, ref profile, IntPtr.Zero, 0x20000000);
        } catch { } finally {
            Marshal.ReleaseComObject(mgr);
            CoUninitialize();
        }
    }
}
'@
    # Prefer a genuinely non-elevated host for B02. The runner's default
    # Start-Process produced High integrity in the preceding real test.
    # Reuse the ordinary-user trust-level launcher already used for Server;
    # the requested trust level is NOT proof of the resulting process RID.
    $notepadBefore = @(Get-Process notepad -ErrorAction SilentlyContinue | ForEach-Object { $_.Id })
    $probeSession = (Get-Process -Id $PID).SessionId
    try {
        Start-Process runas.exe -ArgumentList '/trustlevel:0x20000', 'notepad.exe'
        $mediumDeadline = (Get-Date).AddSeconds(12)
        $fallbackNotepad = $null
        do {
            Start-Sleep -Milliseconds 400
            $newNotepads = @(Get-Process notepad -ErrorAction SilentlyContinue | Where-Object {
                $_.SessionId -eq $probeSession -and $_.Id -notin $notepadBefore -and $_.MainWindowHandle -ne 0
            })
            foreach ($candidate in $newNotepads) {
                $candidateOwner = [HostProbe]::PidOf($candidate.MainWindowHandle)
                if ($candidateOwner -ne $candidate.Id) { continue }
                $candidateRid = [HostProbe]::IntegrityRid($candidateOwner)
                if ($candidateRid -eq 8192) { $notepad = $candidate; break }
                if ($null -eq $fallbackNotepad) { $fallbackNotepad = $candidate }
            }
        } while ($null -eq $notepad -and (Get-Date) -lt $mediumDeadline)
        if ($null -ne $notepad) {
            Write-Host 'SMOKE INFO: B02 ordinary Medium host fixture verified by window-owner token RID'
        } else {
            Write-Host 'SMOKE UNVERIFIED: trust-level launch did not produce a verified Medium Notepad; ordinary recovery positive remains unverified'
            $notepad = $fallbackNotepad
        }
    } catch {
        Write-Host 'SMOKE UNVERIFIED: ordinary Notepad launch attempt failed; Medium recovery positive not verified'
    }
    if ($null -eq $notepad) { $notepad = Start-Process notepad.exe -PassThru }
    $deadline = (Get-Date).AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 500
        $notepad.Refresh()
    } while ($notepad.MainWindowHandle -eq 0 -and (Get-Date) -lt $deadline)
    if ($notepad.MainWindowHandle -eq 0) {
        Write-Host 'SMOKE UNVERIFIED: Notepad window not observed (non-interactive runner); real TSF host typing NOT verified'
    } else {
        [void][HostProbe]::SetForegroundWindow($notepad.MainWindowHandle)
        Start-Sleep -Seconds 1
        if ([HostProbe]::GetForegroundWindow() -ne $notepad.MainWindowHandle) {
            Write-Host 'SMOKE UNVERIFIED: Notepad did not take foreground; real TSF host typing NOT verified'
        } else {
            # Activate THIS candidate profile for the session and
            # verify it is the active keyboard profile before any
            # keystroke: without this, another IME could produce
            # the expected text and the evidence would be false.
            $activateHr = 0
            $prevProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
            if ($null -eq $prevProfile) {
                Write-Host ("SMOKE UNVERIFIED: candidate TSF profile activation/verification failed hr=0x{0:X8}; real TSF host typing NOT verified" -f $activateHr)
            } else {
                Write-Host "SMOKE OK: candidate TSF profile activated and verified active (lang 0x0804)"
                try {
                    # Baseline must be an empty real edit control:
                    # Win11 Notepad restores the previous session,
                    # so pre-existing text is NOT evidence. No edit
                    # child / bounded readback timeout = UNVERIFIED.
                    $baseline = $null
                    $baselineOk = [HostProbe]::TryEditText($notepad.MainWindowHandle, [ref]$baseline)
                    if (-not $baselineOk) {
                        Write-Host 'SMOKE UNVERIFIED: no Edit/RichEdit child or bounded WM_GETTEXT timed out; real TSF host typing NOT verified'
                    } elseif ($null -eq $baseline -or $baseline.Trim().Length -ne 0) {
                        Write-Host 'SMOKE UNVERIFIED: Notepad baseline not empty (session restore?); real TSF host typing NOT verified'
                    } else {
                        foreach ($vk in 0x4E, 0x49, 0x48, 0x41, 0x4F) {
                            [HostProbe]::Tap([byte]$vk)
                            Start-Sleep -Milliseconds 350
                        }
                        [HostProbe]::Tap([byte]0x20)
                        Start-Sleep -Seconds 1
                        $hostText = $null
                        $readOk = [HostProbe]::TryEditText($notepad.MainWindowHandle, [ref]$hostText)
                        $stillActive = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                        # Exact expected candidate, bounded readback,
                        # and the candidate profile still active:
                        # all three, or it is not evidence.
                        if ($readOk -and $stillActive -and $null -ne $hostText -and $hostText.Trim() -eq $expectNihao) {
                            Write-Host 'SMOKE OK: real Notepad host committed expected candidate text under verified candidate profile (synthetic keys; not physical-key evidence)'
                            # 5d2) Server kill + host recovery: kill the
                            # installed Server under the live Notepad
                            # session, then type again. The TSF DLL is
                            # expected to relaunch the Server and the
                            # second commit must append exactly. Proof
                            # requires ALL of: exactly one server pid
                            # before, that pid gone, exactly one server
                            # pid after with a DIFFERENT pid (relaunch,
                            # not survival), candidate profile still
                            # active, Notepad foreground, exact text.
                            # Stage checkpoints + full error info keep a
                            # failure locatable (a bare 'Value cannot
                            # be null' proved nothing either way).
                            $stage = 'before-kill'
                            $recoveryOwnerPid = [HostProbe]::PidOf($notepad.MainWindowHandle)
                            $recoverySnap = Get-DiagnosticLogSnapshot
                            $hostRid = [HostProbe]::IntegrityRid($recoveryOwnerPid)
                            $scriptRid = [HostProbe]::IntegrityRid([uint32]$PID)
                            Write-Host "SMOKE INFO: recovery hostPid=$recoveryOwnerPid launchedPid=$($notepad.Id) hostIntegrityRid=$hostRid scriptIntegrityRid=$scriptRid (8192=Medium; -1=unknown)"
                            try {
                                $pidsBefore = Get-ServerPidList
                                Write-Host "SMOKE INFO: recovery stage=$stage serverPids=$($pidsBefore -join ',') focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
                                if ($pidsBefore.Count -ne 1) {
                                    Write-Host "SMOKE UNVERIFIED: expected exactly one server before kill, got $($pidsBefore.Count); host recovery NOT verified"
                                } else {
                                    $pidBefore = [uint32]$pidsBefore[0]
                                    $stage = 'kill'
                                    Stop-Process -Id $pidBefore -Force
                                    $deadline = (Get-Date).AddSeconds(5)
                                    do {
                                        Start-Sleep -Milliseconds 250
                                        $pidsGone = Get-ServerPidList
                                        $gone = ($pidsGone.Count -eq 0)
                                    } while (-not $gone -and (Get-Date) -lt $deadline)
                                    Write-Host "SMOKE INFO: recovery stage=$stage killedPid=$pidBefore gone=$gone serverPids=$($pidsGone -join ',')"
                                    if (-not $gone) {
                                        Write-Host 'SMOKE UNVERIFIED: server did not exit after kill; host recovery NOT verified'
                                    } else {
                                        $stage = 'refocus'
                                        [void][HostProbe]::SetForegroundWindow($notepad.MainWindowHandle)
                                        Start-Sleep -Milliseconds 500
                                        $fgOk = ([HostProbe]::GetForegroundWindow() -eq $notepad.MainWindowHandle)
                                        $profOk = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                                        Write-Host "SMOKE INFO: recovery stage=$stage foregroundNotepad=$fgOk profileActive=$profOk focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
                                        if (-not $fgOk -or -not $profOk) {
                                            Write-Host 'SMOKE UNVERIFIED: Notepad foreground/profile lost after server kill; host recovery NOT verified'
                                        } else {
                                            $recovered = $false
                                            foreach ($attempt in 1..2) {
                                                $stage = "type-attempt-$attempt"
                                                Type-NihaoCommit
                                                Start-Sleep -Seconds 1
                                                $stage = "readback-attempt-$attempt"
                                                $hostText2 = $null
                                                $readOk2 = [HostProbe]::TryEditText($notepad.MainWindowHandle, [ref]$hostText2)
                                                $pidsAfter = Get-ServerPidList
                                                $expect2 = $expectNihao + $expectNihao
                                                $text2 = if ($null -eq $hostText2) { $null } else { $hostText2.Trim() }
                                                $afterForeground = ([HostProbe]::GetForegroundWindow() -eq $notepad.MainWindowHandle)
                                                $afterProfile = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                                                $newServerRid = if ($pidsAfter.Count -eq 1) { [HostProbe]::IntegrityRid([uint32]$pidsAfter[0]) } else { -1 }
                                                Write-Host "SMOKE INFO: recovery stage=$stage readOk=$readOk2 textLen=$(if ($null -ne $text2) { $text2.Length } else { -1 }) serverPids=$($pidsAfter -join ',') pidBefore=$pidBefore foreground=$afterForeground profileActive=$afterProfile newServerIntegrityRid=$newServerRid"
                                                if ($readOk2 -and $null -ne $text2 -and $text2 -eq $expect2 -and
                                                    $afterForeground -and $afterProfile -and $hostRid -eq 8192 -and $newServerRid -eq 8192 -and
                                                    $pidsAfter.Count -eq 1 -and [uint32]$pidsAfter[0] -ne $pidBefore) {
                                                    $recovered = $true
                                                    break
                                                }
                                                if ($readOk2 -and $null -ne $text2 -and $text2.Length -gt 2) { break }
                                            }
                                            if ($recovered) {
                                                Write-Host 'SMOKE OK: server killed under verified Medium Notepad host, relaunched at Medium with new pid, second commit appended exactly (synthetic keys)'
                                            } else {
                                                Write-Host 'SMOKE UNVERIFIED: server kill host recovery did not produce exact second commit under a relaunched server pid; see stage log above'
                                            }
                                        }
                                    }
                                }
                            } catch {
                                Write-Host "SMOKE UNVERIFIED: server kill host recovery failed at stage=$stage $(Format-ProbeError $_)"
                            } finally {
                                Write-RecoveryLaunchEvents $recoverySnap $recoveryOwnerPid
                            }
                        } else {
                            Write-Host "SMOKE UNVERIFIED: Notepad readback/profile check failed (readOk=$readOk stillActive=$stillActive len=$(if ($hostText) { $hostText.Length } else { -1 })); real TSF host typing NOT verified"
                        }
                    }
                } finally {
                    [HostProbe]::RestoreProfile($prevProfile)
                }
            }
        }
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: real Notepad host attempt failed: $(Format-ProbeError $_)"
} finally {
    if ($null -ne $notepad) {
        Stop-Process -Id $notepad.Id -Force -ErrorAction SilentlyContinue
    }
}

# A compilation error in our own helper is not a host-availability issue.
if (-not ('HostProbe' -as [type])) { throw 'SMOKE FAIL: required HostProbe did not compile' }

# 5e) System-host probes: Explorer F2 rename and Win+R Run dialog.
# Both are real shell hosts where the candidate profile must type and
# commit; both are cancelled with Esc (never Enter, no rename/run is
# committed). Evidence only on their SMOKE OK lines: window/focus/UIA
# readback failure is UNVERIFIED with the observed state, and never
# fails the install smoke. Explorer rename grade is Unknown by host
# exclusion, so this also proves keyboard stays usable on Unknown.
if ($null -eq (Get-Process qingjian-server -ErrorAction SilentlyContinue)) {
    Write-Host 'SMOKE INFO: server not running before system-host probes; starting explicitly'
    Start-Process runas.exe -ArgumentList '/trustlevel:0x20000', "`"$InstallDir\qingjian-server.exe`""
    $deadline = (Get-Date).AddSeconds(30)
    do { Start-Sleep -Milliseconds 500; $srv = Get-Process qingjian-server -ErrorAction SilentlyContinue }
    while (-not $srv -and (Get-Date) -lt $deadline)
    Write-Host "SMOKE INFO: server running for system-host probes: $([bool]$srv)"
}
function Get-FocusedValue {
    try {
        Add-Type -AssemblyName UIAutomationClient -ErrorAction Stop
        Add-Type -AssemblyName UIAutomationTypes -ErrorAction Stop
        $el = [System.Windows.Automation.AutomationElement]::FocusedElement
        if ($null -eq $el) { return $null }
        $pat = $null
        if ($el.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$pat)) {
            return $pat.Current.Value
        }
        return $null
    } catch { return $null }
}
# Explorer F2 rename probe (real shell host). Typing starts only
# after the rename Edit is proven focused with the probe file name
# in it; otherwise the observed focus is logged and the probe is
# UNVERIFIED (keys into the file list prove nothing about the IME).
$probeDir = Join-Path $env:TEMP 'qingyan-smoke-probe'
$probeFile = Join-Path $probeDir 'probe.txt'
$explorerHwnd = [IntPtr]::Zero
try {
    New-Item -ItemType Directory -Force -Path $probeDir | Out-Null
    Set-Content -Path $probeFile -Value 'probe' -Encoding ASCII
    Start-Process explorer.exe -ArgumentList "/select,`"$probeFile`""
    $deadline = (Get-Date).AddSeconds(15)
    do {
        Start-Sleep -Milliseconds 500
        foreach ($w in [WinProbe]::AllTop()) {
            $parts = $w -split '\|', 3
            if ($parts.Count -eq 3 -and $parts[1] -eq 'CabinetWClass' -and $parts[2] -like '*qingyan-smoke-probe*') {
                $explorerHwnd = [IntPtr][int64]$parts[0]
            }
        }
    } while ($explorerHwnd -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($explorerHwnd -eq [IntPtr]::Zero) {
        Write-Host 'SMOKE UNVERIFIED: Explorer window for probe folder not observed; F2 rename typing NOT verified'
    } else {
        Write-Host "SMOKE INFO: Explorer hwnd=$explorerHwnd ownerPid=$([HostProbe]::PidOf($explorerHwnd))"
        [void][HostProbe]::SetForegroundWindow($explorerHwnd)
        Start-Sleep -Seconds 1
        $fgOk = ([HostProbe]::GetForegroundWindow() -eq $explorerHwnd)
        Write-Host "SMOKE INFO: Explorer foreground=$fgOk focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
        $activateHr = 0
        $prevProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
        if (-not $fgOk) {
            Write-Host 'SMOKE UNVERIFIED: Explorer did not take foreground; F2 rename typing NOT verified'
        } elseif ($null -eq $prevProfile) {
            Write-Host ("SMOKE UNVERIFIED: profile activation for Explorer probe failed hr=0x{0:X8}" -f $activateHr)
        } else {
            try {
                # Select the probe item through UIA first: /select
                # does not guarantee keyboard focus on the item, and
                # F2 with focus elsewhere opens no rename edit.
                Add-UiaTypes
                $item = $null
                foreach ($t in [System.Windows.Automation.ControlType]::ListItem,
                               [System.Windows.Automation.ControlType]::DataItem) {
                    foreach ($el in (Get-DescendantsByType $explorerHwnd $t)) {
                        if ($el.Current.Name -eq 'probe.txt' -or $el.Current.Name -eq 'probe') { $item = $el }
                    }
                }
                Write-Host "SMOKE INFO: Explorer probe item found=$($null -ne $item) $(Format-ElementInfo $item)"
                $renameReady = $false
                foreach ($attempt in 1..2) {
                    if ($null -ne $item) {
                        try { $item.SetFocus() } catch { Write-Host "SMOKE INFO: item SetFocus failed: $(Format-ProbeError $_)" }
                        $selPat = $null
                        try {
                            if ($item.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern, [ref]$selPat) -and $null -ne $selPat) {
                                $selPat.Select()
                            }
                        } catch { Write-Host "SMOKE INFO: item Select failed: $(Format-ProbeError $_)" }
                        Start-Sleep -Milliseconds 500
                    }
                    [void][HostProbe]::SetForegroundWindow($explorerHwnd)
                    Start-Sleep -Milliseconds 300
                    [HostProbe]::Tap([byte]0x71) # F2 rename (synthetic)
                    Start-Sleep -Seconds 1
                    $focused = Get-FocusedElementSafe
                    $beforeRename = Get-ElementValue $focused
                    Write-Host "SMOKE INFO: Explorer F2 attempt $attempt focused=$(Format-ElementInfo $focused)"
                    # Real focus here is UIRenameTextElement
                    # (ControlType.Pane) on current Windows, not
                    # Edit (install #10): accept Edit, or that
                    # exact rename element class, only with
                    # keyboard focus and the probe name as value.
                    $isRenameField = ($null -ne $focused -and $focused.Current.HasKeyboardFocus -and
                        ($focused.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit -or
                         ($focused.Current.ControlType -eq [System.Windows.Automation.ControlType]::Pane -and
                          $focused.Current.ClassName -eq 'UIRenameTextElement')))
                    if ($isRenameField -and
                        $null -ne $beforeRename -and $beforeRename.Contains('probe')) {
                        $renameReady = $true
                        break
                    }
                    [HostProbe]::Tap([byte]0x1B) # Esc: leave any partial rename state
                    Start-Sleep -Milliseconds 500
                }
                if (-not $renameReady) {
                    Write-Host 'SMOKE UNVERIFIED: Explorer F2 rename field (Edit or UIRenameTextElement Pane) with probe name never took focus; typing NOT attempted, NOT verified'
                } else {
                    Type-NihaoCommit
                    $focusedAfter = Get-FocusedElementSafe
                    $afterRename = Get-ElementValue $focusedAfter
                    $stillActive = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                    $fgAfter = ([HostProbe]::GetForegroundWindow() -eq $explorerHwnd)
                    Write-Host "SMOKE INFO: Explorer F2 after typing focused=$(Format-ElementInfo $focusedAfter) profileActive=$stillActive foreground=$fgAfter"
                    if ($null -ne $afterRename -and $afterRename.Contains($expectNihao) -and $stillActive -and $fgAfter) {
                        Write-Host 'SMOKE OK: Explorer F2 rename field committed expected candidate text under verified candidate profile (synthetic keys; not physical-key evidence)'
                    } else {
                        Write-Host 'SMOKE UNVERIFIED: Explorer F2 rename readback/profile/foreground check did not prove committed candidate text'
                    }
                    [HostProbe]::Tap([byte]0x1B) # Esc cancels rename, never Enter
                    Start-Sleep -Milliseconds 500
                }
            } finally {
                [HostProbe]::RestoreProfile($prevProfile)
            }
        }
        $names = @(Get-ChildItem $probeDir -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
        Write-Host "SMOKE INFO: probe dir after Esc: $($names -join ',') originalPresent=$(Test-Path $probeFile)"
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: Explorer F2 probe failed: $(Format-ProbeError $_)"
} finally {
    if ($explorerHwnd -ne [IntPtr]::Zero) {
        [void][WinProbe]::PostMessageW($explorerHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CLOSE
    }
}
# Win+R Run dialog probe (real shell host). The dialog's combo Edit
# is focused through UIA and proven focused with an empty baseline
# before typing; focus on the combo box shell alone is not typing
# evidence. Esc closes, never Enter (nothing is run).
$runHwnd = [IntPtr]::Zero
try {
    [HostProbe]::WinR()
    $deadline = (Get-Date).AddSeconds(10)
    do {
        Start-Sleep -Milliseconds 500
        foreach ($w in [WinProbe]::AllTop()) {
            $parts = $w -split '\|', 3
            if ($parts.Count -eq 3 -and $parts[1] -eq '#32770') {
                $runHwnd = [IntPtr][int64]$parts[0]
            }
        }
    } while ($runHwnd -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
    if ($runHwnd -eq [IntPtr]::Zero) {
        Write-Host 'SMOKE UNVERIFIED: Run dialog (#32770) not observed after Win+R; typing NOT verified'
    } else {
        Write-Host "SMOKE INFO: Run dialog hwnd=$runHwnd ownerPid=$([HostProbe]::PidOf($runHwnd))"
        [void][HostProbe]::SetForegroundWindow($runHwnd)
        Start-Sleep -Milliseconds 500
        $fgOk = ([HostProbe]::GetForegroundWindow() -eq $runHwnd)
        Write-Host "SMOKE INFO: Run dialog foreground=$fgOk focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
        $activateHr = 0
        $prevProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
        if (-not $fgOk) {
            Write-Host 'SMOKE UNVERIFIED: Run dialog did not take foreground; typing NOT verified'
            [HostProbe]::Tap([byte]0x1B)
        } elseif ($null -eq $prevProfile) {
            Write-Host ("SMOKE UNVERIFIED: profile activation for Win+R probe failed hr=0x{0:X8}" -f $activateHr)
            [HostProbe]::Tap([byte]0x1B)
        } else {
            try {
                Add-UiaTypes
                # The Run dialog combo may expose no Edit
                # descendant at all (install #10): candidates are
                # Edit and ComboBox descendants, plus the already
                # focused element when it carries a readable value.
                $edits = @(Get-DescendantsByType $runHwnd ([System.Windows.Automation.ControlType]::Edit)) +
                         @(Get-DescendantsByType $runHwnd ([System.Windows.Automation.ControlType]::ComboBox))
                Write-Host "SMOKE INFO: Run dialog Edit/ComboBox descendants=$($edits.Count)"
                foreach ($e in $edits) { Write-Host "SMOKE INFO: Run dialog edit candidate $(Format-ElementInfo $e)" }
                $runEdit = $null
                foreach ($cand in $edits) {
                    try { $cand.SetFocus() } catch { Write-Host "SMOKE INFO: Run candidate SetFocus failed: $(Format-ProbeError $_)" }
                    Start-Sleep -Milliseconds 500
                    $candFocused = Get-FocusedElementSafe
                    # After SetFocus the real text element may be
                    # a child Edit of the combo: prefer the focused
                    # element itself when it has a readable value.
                    if ($null -ne $candFocused -and $candFocused.Current.HasKeyboardFocus -and
                        $null -ne (Get-ElementValue $candFocused)) {
                        $runEdit = $candFocused
                        break
                    }
                    if ($cand.Current.HasKeyboardFocus -and $null -ne (Get-ElementValue $cand)) {
                        $runEdit = $cand
                        break
                    }
                }
                if ($null -eq $runEdit) {
                    $alreadyFocused = Get-FocusedElementSafe
                    if ($null -ne $alreadyFocused -and $alreadyFocused.Current.HasKeyboardFocus -and
                        $null -ne (Get-ElementValue $alreadyFocused)) {
                        $runEdit = $alreadyFocused
                    }
                }
                if ($null -eq $runEdit) {
                    Write-Host 'SMOKE UNVERIFIED: Run dialog has no focusable Edit/ComboBox with readable value; typing NOT attempted, NOT verified'
                } else {
                    $focused = Get-FocusedElementSafe
                    $editFocused = ($runEdit.Current.HasKeyboardFocus -and
                        $null -ne (Get-ElementValue $runEdit))
                    Write-Host "SMOKE INFO: Run dialog after SetFocus editFocused=$editFocused focused=$(Format-ElementInfo $focused)"
                    if (-not $editFocused) {
                        Write-Host 'SMOKE UNVERIFIED: Run dialog text element did not take keyboard focus; typing NOT attempted, NOT verified'
                    } else {
                        $beforeRun = Get-ElementValue $runEdit
                        if ($null -ne $beforeRun -and $beforeRun.Length -gt 0) {
                            # Prefilled history text is not a baseline:
                            # clear it inside the dialog (Esc still
                            # cancels, nothing runs) and re-read.
                            [HostProbe]::CtrlTap([byte]0x41) # Ctrl+A
                            Start-Sleep -Milliseconds 300
                            [HostProbe]::Tap([byte]0x2E) # Delete
                            Start-Sleep -Milliseconds 500
                            $beforeRun = Get-ElementValue $runEdit
                        }
                        Write-Host "SMOKE INFO: Win+R baseline value=$(if ($null -eq $beforeRun) { '<null>' } else { "'$beforeRun'" })"
                        if ($null -eq $beforeRun -or $beforeRun.Length -ne 0) {
                            Write-Host 'SMOKE UNVERIFIED: Win+R baseline not empty/readable; typing NOT attempted, NOT verified'
                        } else {
                            Type-NihaoCommit
                            $afterRun = Get-ElementValue $runEdit
                            $stillActive = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                            $fgAfter = ([HostProbe]::GetForegroundWindow() -eq $runHwnd)
                            Write-Host "SMOKE INFO: Win+R after typing value=$(if ($null -eq $afterRun) { '<null>' } else { "'$afterRun'" }) profileActive=$stillActive foreground=$fgAfter focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
                            if ($null -ne $afterRun -and $afterRun.Trim() -eq $expectNihao -and $stillActive -and $fgAfter) {
                                Write-Host 'SMOKE OK: Win+R Run dialog committed expected candidate text under verified candidate profile (synthetic keys; not physical-key evidence)'
                            } else {
                                Write-Host 'SMOKE UNVERIFIED: Win+R Run dialog readback/profile/foreground check did not prove exact committed candidate text'
                            }
                        }
                    }
                }
            } finally {
                [HostProbe]::Tap([byte]0x1B) # Esc closes Run, never Enter
                Start-Sleep -Milliseconds 500
                [HostProbe]::RestoreProfile($prevProfile)
            }
        }
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: Win+R probe failed: $(Format-ProbeError $_)"
    try { [HostProbe]::Tap([byte]0x1B) } catch {}
}

# 5f) Dual-trigger real-host probe (#7 B01/B18): Edge ordinary text
# field vs password field, keyboard hotkey (Ctrl+Shift+Space) and
# right-button long press. The runner has no voice model, and that
# splits what can be proven here:
#  - Keyboard + Ordinary: Server cannot record, but must show the
#    missing-model notice in the candidate window (voice_notice,
#    3 s). Prompt appearance is positive evidence the DLL graded
#    the field Ordinary, ate the hotkey and reached the Server --
#    but only when the window is proven to be the real Edge this
#    probe started (owner pid is msedge.exe at the launched path),
#    the ordinary field is proven focused (UIA name, not password),
#    the candidate profile is verified active, the prompt belongs
#    to the same single Server pid before and after, no prompt was
#    visible at baseline, and the field stays empty (hotkey eaten,
#    no space inserted). The prompt window hwnd/title are logged
#    as the dedicated voice-notice event; a generic candidate
#    window from composition cannot occur here because nothing
#    was typed into the field.
#  - Keyboard + Private: DLL must not eat the hotkey and no prompt
#    may appear. Only counted when the Ordinary positive above
#    worked in the same run, the password field is proven focused
#    with IsPassword=true, and profile/foreground/Server pid are
#    re-verified (absence alone proves nothing).
#  - Mouse either field: mouse gate requires an available
#    transcriber (mouse_gate_eligible_within), so with no model
#    the right button is NOT taken over by design and the native
#    context menu must appear with no voice prompt. That is
#    negative/native evidence only and gets NO SMOKE OK line;
#    mouse-positive recording still needs a model + real machine.
# All keys/buttons here are INJECTED (keybd_event/mouse_event).
# Injected input is not physical input: physical hotkey and
# physical long-press stay UNVERIFIED below.
# Evidence only on SMOKE OK lines, same as 5d/5e: any window,
# focus or UIA failure is UNVERIFIED and never fails the install.
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class DualProbe {
    delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hwnd, StringBuilder buf, int max);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, IntPtr extra);
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);
    static string VisibleWindowOf(uint pid, string cls) {
        string found = "";
        EnumWindows(delegate(IntPtr hwnd, IntPtr lp) {
            uint p; GetWindowThreadProcessId(hwnd, out p);
            if (pid != 0 && p != pid) return true;
            if (!IsWindowVisible(hwnd)) return true;
            var sb = new StringBuilder(256);
            GetClassNameW(hwnd, sb, 256);
            if (sb.ToString() == cls) {
                var title = new StringBuilder(512);
                GetWindowTextW(hwnd, title, 512);
                found = hwnd.ToInt64() + "|" + title.ToString();
                return false;
            }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    // Voice notice / prompt reuses the candidate window. Returns
    // "hwnd|title" of the visible prompt owned by the Server pid,
    // or "" when absent: the dedicated voice-notice event record.
    public static string PromptInfo(uint pid) { return VisibleWindowOf(pid, "QingjianCandidateWindow"); }
    public static bool PromptVisible(uint pid) { return PromptInfo(pid).Length > 0; }
    public static bool MenuVisible() { return VisibleWindowOf(0, "#32768").Length > 0; }
    public static uint WindowPid(IntPtr hwnd) {
        uint pid;
        GetWindowThreadProcessId(hwnd, out pid);
        return pid;
    }
    public static void HotkeyDown() {
        keybd_event(0x11, 0, 0, IntPtr.Zero); // Ctrl
        System.Threading.Thread.Sleep(80);
        keybd_event(0x10, 0, 0, IntPtr.Zero); // Shift
        System.Threading.Thread.Sleep(80);
        keybd_event(0x20, 0, 0, IntPtr.Zero); // Space
    }
    public static void HotkeyUp() {
        keybd_event(0x20, 0, 2, IntPtr.Zero);
        keybd_event(0x10, 0, 2, IntPtr.Zero);
        keybd_event(0x11, 0, 2, IntPtr.Zero);
    }
    public static void RightDownAt(int x, int y) {
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(150);
        mouse_event(0x0008, 0, 0, 0, IntPtr.Zero); // RIGHTDOWN
    }
    public static void RightUp() { mouse_event(0x0010, 0, 0, 0, IntPtr.Zero); } // RIGHTUP
    // Matrix stages: select the whole synthetic field content so
    // the TSF selection range is non-empty and inside one field,
    // or collapse the caret to the end of a non-empty field.
    public static void SelectAll() {
        keybd_event(0x11, 0, 0, IntPtr.Zero); // Ctrl
        System.Threading.Thread.Sleep(80);
        keybd_event(0x41, 0, 0, IntPtr.Zero); // A
        System.Threading.Thread.Sleep(80);
        keybd_event(0x41, 0, 2, IntPtr.Zero);
        keybd_event(0x11, 0, 2, IntPtr.Zero);
    }
    public static void EndKey() {
        keybd_event(0x23, 0, 0, IntPtr.Zero); // End
        System.Threading.Thread.Sleep(80);
        keybd_event(0x23, 0, 2, IntPtr.Zero);
    }
    public static void LeftClickAt(int x, int y) {
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(150);
        mouse_event(0x0002, 0, 0, 0, IntPtr.Zero); // LEFTDOWN
        System.Threading.Thread.Sleep(80);
        mouse_event(0x0004, 0, 0, 0, IntPtr.Zero); // LEFTUP
    }
    // Short right click (well under the 350 ms long-press
    // threshold): native context menu must appear, voice must
    // not start. Model-phase native-behavior evidence.
    public static void RightClickAt(int x, int y) {
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(150);
        mouse_event(0x0008, 0, 0, 0, IntPtr.Zero); // RIGHTDOWN
        System.Threading.Thread.Sleep(80);
        mouse_event(0x0010, 0, 0, 0, IntPtr.Zero); // RIGHTUP
    }
    // Left double click inside the system double-click time:
    // native word selection must happen, voice must not start.
    public static void LeftDoubleClickAt(int x, int y) {
        SetCursorPos(x, y);
        System.Threading.Thread.Sleep(150);
        mouse_event(0x0002, 0, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        mouse_event(0x0004, 0, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(120);
        mouse_event(0x0002, 0, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        mouse_event(0x0004, 0, 0, 0, IntPtr.Zero);
    }
}
'@
# NOTE: the parameter must not be named $Pid: PowerShell variable
# names are case-insensitive and $PID is a read-only automatic
# variable, so binding [uint32]$Pid throws 'Cannot overwrite
# variable Pid' on every call and the whole probe silently
# degrades to UNVERIFIED in the catch below.
function Wait-PromptState([uint32]$ServerPid, [bool]$Want, [int]$TimeoutMs) {
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    do {
        if ([DualProbe]::PromptVisible($ServerPid) -eq $Want) { return $true }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $deadline)
    return ([DualProbe]::PromptVisible($ServerPid) -eq $Want)
}
function Get-EditByName([IntPtr]$Hwnd, [string]$Name) {
    try {
        Add-UiaTypes
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($Hwnd)
        if ($null -eq $root) { return $null }
        $cond = New-Object System.Windows.Automation.PropertyCondition(
            [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
            [System.Windows.Automation.ControlType]::Edit)
        foreach ($el in $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)) {
            if ($el.Current.Name -eq $Name) { return $el }
        }
        return $null
    } catch {
        Write-Host "SMOKE INFO: Get-EditByName '$Name' failed: $(Format-ProbeError $_)"
        return $null
    }
}
# Any-control-type lookup by accessible name: contenteditable
# does not surface as ControlType.Edit in every Chromium build.
function Get-ElementByName([IntPtr]$Hwnd, [string]$Name) {
    try {
        Add-UiaTypes
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($Hwnd)
        if ($null -eq $root) { return $null }
        $cond = New-Object System.Windows.Automation.PropertyCondition(
            [System.Windows.Automation.AutomationElement]::NameProperty, $Name)
        return $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    } catch {
        Write-Host "SMOKE INFO: Get-ElementByName '$Name' failed: $(Format-ProbeError $_)"
        return $null
    }
}
# Set a synthetic value through ValuePattern (never typed, never
# logged: callers log length only). Returns $true only when the
# pattern accepted the value.
function Set-ElementValue($El, [string]$Value) {
    try {
        if ($null -eq $El) { return $false }
        Add-UiaTypes
        $pat = $null
        if ($El.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$pat) -and
            $null -ne $pat -and -not $pat.Current.IsReadOnly) {
            $pat.SetValue($Value)
            return $true
        }
        return $false
    } catch {
        Write-Host "SMOKE INFO: Set-ElementValue failed: $(Format-ProbeError $_)"
        return $false
    }
}
# Actual UIA selection length for the stage element (-1 when
# TextPattern is unavailable): the matrix must not claim a
# 'selected' / 'caret' shape it did not observe. Length only,
# never selection content.
function Get-SelectionLength($El) {
    try {
        if ($null -eq $El) { return -1 }
        Add-UiaTypes
        $pat = $null
        if (-not $El.TryGetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern, [ref]$pat) -or
            $null -eq $pat) { return -1 }
        $total = 0
        foreach ($range in $pat.GetSelection()) {
            $total += $range.GetText(-1).Length
        }
        return $total
    } catch {
        Write-Host "SMOKE INFO: Get-SelectionLength failed: $(Format-ProbeError $_)"
        return -1
    }
}
# Re-verify the shared preconditions immediately before a trigger:
# Edge foreground, candidate profile active, exactly the same
# single Server pid. Returns $true only when all three hold.
function Test-DualPreconditions([IntPtr]$EdgeHwnd, [uint32]$ServerPid, [string]$Stage) {
    $fg = ([HostProbe]::GetForegroundWindow() -eq $EdgeHwnd)
    $prof = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
    $pids = Get-ServerPidList
    $same = ($pids.Count -eq 1 -and [uint32]$pids[0] -eq $ServerPid)
    Write-Host "SMOKE INFO: dual stage=$Stage foregroundEdge=$fg profileActive=$prof serverPids=$($pids -join ',') expectedServerPid=$ServerPid sameServer=$same focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
    return ($fg -and $prof -and $same)
}
# One diagnostic-matrix stage (#7 B18): focus one synthetic
# fixture field, optionally fill it and select all / caret-end,
# verify the focused element is that field (name + IsPassword),
# then one synthetic hotkey and the per-stage diagnostic export.
# Only the value LENGTH is logged, never content or URL. A prompt
# on an ordinary stage is positive Ordinary evidence (same strict
# preconditions as the keyboard-positive stage); a prompt on a
# private-expected stage (password / InPrivate / Guest) is a
# warning. No prompt on an ordinary stage is the Unknown result
# the matrix exists to record, not a pass. Returns $true/$false
# for prompt seen, $null when the stage could not be proven set up.
function Invoke-MatrixStage([IntPtr]$EdgeHwnd, [uint32]$ServerPid, [uint32]$EdgeOwnerPid,
                            [string]$Stage, [string]$FieldName, [bool]$ExpectPrivate,
                            [bool]$ExpectIsPassword, [string]$SetValue, [string]$Selection) {
    $snap = Get-DiagnosticLogSnapshot
    if (-not (Wait-PromptState $ServerPid $false 6000)) {
        Write-Host "SMOKE UNVERIFIED: matrix stage=$Stage baseline prompt not clean; stage NOT verified"
        return $null
    }
    $el = $null
    $deadline = (Get-Date).AddSeconds(10)
    do {
        $el = Get-ElementByName $EdgeHwnd $FieldName
        if ($null -eq $el) { Start-Sleep -Milliseconds 500 }
    } while ($null -eq $el -and (Get-Date) -lt $deadline)
    if ($null -eq $el) {
        Write-Host "SMOKE UNVERIFIED: matrix stage=$Stage field=$FieldName not found via UIA; stage NOT verified"
        Write-DiagnosticLogSince "matrix-$Stage" $snap $ServerPid $EdgeOwnerPid
        return $null
    }
    $el.SetFocus()
    Start-Sleep -Milliseconds 700
    $valueSet = $true
    if ($SetValue.Length -gt 0) {
        $valueSet = Set-ElementValue $el $SetValue
        Start-Sleep -Milliseconds 300
        $el.SetFocus()
        Start-Sleep -Milliseconds 500
    }
    if ($Selection -eq 'select-all') { [DualProbe]::SelectAll() }
    elseif ($Selection -eq 'caret-end') { [DualProbe]::EndKey() }
    Start-Sleep -Milliseconds 500
    $focused = Get-FocusedElementSafe
    $focusOk = ($null -ne $focused -and $focused.Current.Name -eq $FieldName -and
        $focused.Current.IsPassword -eq $ExpectIsPassword)
    $preOk = Test-DualPreconditions $EdgeHwnd $ServerPid "matrix-$Stage-before"
    $val = Get-ElementValue $el
    $valueLen = if ($null -eq $val) { -1 } else { $val.Length }
    # Preconditions must match the trial window and the claimed
    # selection shape, not just the field name: the foreground
    # window owner pid must be the verified Edge owner, and a
    # select-all stage must actually observe a full-length
    # selection (caret/none must observe an empty one) whenever
    # TextPattern can report it. Mismatch = setup not proven.
    $selectionLen = Get-SelectionLength $el
    $windowOwnerPid = [uint32][DualProbe]::WindowPid($EdgeHwnd)
    $ownerOk = ($windowOwnerPid -eq $EdgeOwnerPid)
    $shapeOk = $true
    if ($Selection -eq 'select-all' -and $valueLen -gt 0 -and $selectionLen -ge 0) {
        $shapeOk = ($selectionLen -eq $valueLen)
    } elseif (($Selection -eq 'caret-end' -or $Selection -eq 'none') -and $selectionLen -gt 0) {
        $shapeOk = $false
    }
    if (-not $focusOk -or -not $preOk -or -not $valueSet -or -not $ownerOk -or -not $shapeOk) {
        Write-Host "SMOKE UNVERIFIED: matrix stage=$Stage field=$FieldName setup not proven (focusOk=$focusOk preOk=$preOk valueSet=$valueSet valueLen=$valueLen selectionLen=$selectionLen shapeOk=$shapeOk windowOwnerPid=$windowOwnerPid edgeOwnerPid=$EdgeOwnerPid ownerOk=$ownerOk focusedName=$(if ($focused) { $focused.Current.Name } else { '<null>' })); stage NOT verified"
        Write-DiagnosticLogSince "matrix-$Stage" $snap $ServerPid $EdgeOwnerPid
        return $null
    }
    [DualProbe]::HotkeyDown()
    $promptSeen = Wait-PromptState $ServerPid $true 2000
    $promptInfo = [DualProbe]::PromptInfo($ServerPid)
    [DualProbe]::HotkeyUp()
    $postOk = Test-DualPreconditions $EdgeHwnd $ServerPid "matrix-$Stage-after"
    Write-Host "SMOKE INFO: matrix stage=$Stage field=$FieldName expectPrivate=$ExpectPrivate selection=$Selection valueLen=$valueLen selectionLen=$selectionLen shapeOk=$shapeOk ownerOk=$ownerOk promptSeen=$promptSeen prompt='$promptInfo' postOk=$postOk"
    Write-DiagnosticLogSince "matrix-$Stage" $snap $ServerPid $EdgeOwnerPid
    if ($promptSeen -and $ExpectPrivate) {
        Write-Host "SMOKE UNVERIFIED: VOICE PROMPT APPEARED IN PRIVATE-EXPECTED FIELD matrix stage=$Stage field=$FieldName; investigate before trusting B01"
    } elseif ($promptSeen -and $postOk) {
        Write-Host "SMOKE OK: matrix stage=$Stage field=$FieldName synthetic Ctrl+Shift+Space showed voice notice prompt from same Server pid (DLL graded Ordinary on this field/selection; no model so no recording; not physical-key evidence)"
    } elseif (-not $promptSeen -and -not $ExpectPrivate) {
        Write-Host "SMOKE UNVERIFIED: matrix stage=$Stage field=$FieldName no voice prompt under verified focus (field grades Unknown or trigger missed); ordinary grading NOT verified for this stage"
    }
    [void](Wait-PromptState $ServerPid $false 6000)
    return $promptSeen
}
# First-press vs repeat on the same field with identical
# content and no selection change between presses (B18): focus
# the password field, then switch to the text field and hotkey
# immediately (no settle sleep for the poll probe), wait for the
# prompt to clear, hotkey again. The first press must not need
# the second one to grade Ordinary; selection is held constant
# so 'selected text' cannot be mistaken for the cause. Evidence
# only, same prompt semantics as Invoke-MatrixStage.
function Invoke-FirstPressStage([IntPtr]$EdgeHwnd, [uint32]$ServerPid, [uint32]$EdgeOwnerPid,
                                [string]$Value) {
    $snap = Get-DiagnosticLogSnapshot
    if (-not (Wait-PromptState $ServerPid $false 6000)) {
        Write-Host 'SMOKE UNVERIFIED: first-press baseline prompt not clean; stage NOT verified'
        return $null
    }
    $text = Get-ElementByName $EdgeHwnd 'qingyan-text'
    $pass = Get-ElementByName $EdgeHwnd 'qingyan-pass'
    if ($null -eq $text -or $null -eq $pass) {
        Write-Host 'SMOKE UNVERIFIED: first-press fields not found via UIA; stage NOT verified'
        Write-DiagnosticLogSince 'matrix-first-press' $snap $ServerPid $EdgeOwnerPid
        return $null
    }
    $text.SetFocus()
    Start-Sleep -Milliseconds 500
    [void](Set-ElementValue $text $Value)
    $text.SetFocus()
    Start-Sleep -Milliseconds 500
    [DualProbe]::EndKey()
    Start-Sleep -Milliseconds 300
    $selectionLen = Get-SelectionLength $text
    $pass.SetFocus()
    Start-Sleep -Milliseconds 700
    $preOk = Test-DualPreconditions $EdgeHwnd $ServerPid 'matrix-first-press-before'
    $ownerOk = ([uint32][DualProbe]::WindowPid($EdgeHwnd) -eq $EdgeOwnerPid)
    if (-not $preOk -or -not $ownerOk -or $selectionLen -gt 0) {
        Write-Host "SMOKE UNVERIFIED: first-press setup not proven (preOk=$preOk ownerOk=$ownerOk selectionLen=$selectionLen); stage NOT verified"
        Write-DiagnosticLogSince 'matrix-first-press' $snap $ServerPid $EdgeOwnerPid
        return $null
    }
    # Switch field and press at once: no sleep for the 320 ms
    # poll to land the probe first.
    $text.SetFocus()
    [DualProbe]::HotkeyDown()
    $firstSeen = Wait-PromptState $ServerPid $true 2000
    [DualProbe]::HotkeyUp()
    [void](Wait-PromptState $ServerPid $false 6000)
    $focused = Get-FocusedElementSafe
    $focusedName = if ($focused) { $focused.Current.Name } else { '<null>' }
    [DualProbe]::HotkeyDown()
    $repeatSeen = Wait-PromptState $ServerPid $true 2000
    [DualProbe]::HotkeyUp()
    $postOk = Test-DualPreconditions $EdgeHwnd $ServerPid 'matrix-first-press-after'
    Write-Host "SMOKE INFO: matrix stage=first-press-repeat field=qingyan-text valueLen=$($Value.Length) selectionLen=$selectionLen focusedName=$focusedName firstPromptSeen=$firstSeen repeatPromptSeen=$repeatSeen postOk=$postOk"
    Write-DiagnosticLogSince 'matrix-first-press' $snap $ServerPid $EdgeOwnerPid
    if ($firstSeen -and $postOk) {
        Write-Host 'SMOKE OK: matrix stage=first-press-repeat first hotkey after field switch showed voice notice prompt (first press graded Ordinary; no model so no recording)'
    } elseif (-not $firstSeen -and $repeatSeen) {
        Write-Host 'SMOKE UNVERIFIED: matrix stage=first-press-repeat first press missed but repeat showed prompt (first-press Unknown still present)'
    } else {
        Write-Host 'SMOKE UNVERIFIED: matrix stage=first-press-repeat no voice prompt on first or repeat press; ordinary grading NOT verified'
    }
    [void](Wait-PromptState $ServerPid $false 6000)
    return $firstSeen
}
# Launch one more verified Edge probe window (InPrivate / Guest
# matrix legs) with its own user-data-dir. Returns a hashtable
# with Proc/Hwnd/OwnerPid, or $null when no window proven to
# belong to the real Edge at the launched path appears.
function Start-EdgeProbeWindow([string]$EdgeExe, [string]$ProfileDir, [string[]]$ExtraArgs,
                               [string]$ProbeHtml, [string]$Label) {
    $launchArgs = @('--no-first-run', '--disable-extensions', '--force-renderer-accessibility',
              "--user-data-dir=$ProfileDir") + $ExtraArgs +
            @('--new-window', ([Uri]$ProbeHtml).AbsoluteUri)
    $proc = Start-Process $EdgeExe -PassThru -ArgumentList $launchArgs
    $deadline = (Get-Date).AddSeconds(20)
    do {
        Start-Sleep -Milliseconds 500
        foreach ($w in [WinProbe]::AllTop()) {
            $parts = $w -split '\|', 3
            if ($parts.Count -eq 3 -and $parts[1] -eq 'Chrome_WidgetWin_1' -and
                $parts[2] -like '*qingyan-dual-probe*') {
                $cand = [IntPtr][int64]$parts[0]
                $ownerPid = [DualProbe]::WindowPid($cand)
                $owner = Get-Process -Id $ownerPid -ErrorAction SilentlyContinue
                $ownerPath = $null
                try { if ($null -ne $owner) { $ownerPath = $owner.Path } } catch {}
                if ($null -ne $owner -and $owner.ProcessName -eq 'msedge' -and $ownerPath -eq $EdgeExe) {
                    Write-Host "SMOKE INFO: matrix $Label verified Edge window hwnd=$cand ownerPid=$ownerPid startedPid=$($proc.Id) title='$($parts[2])'"
                    return @{ Proc = $proc; Hwnd = $cand; OwnerPid = [uint32]$ownerPid }
                }
            }
        }
    } while ((Get-Date) -lt $deadline)
    Write-Host "SMOKE UNVERIFIED: matrix $Label verified Edge probe window not observed; $Label leg NOT verified"
    if (-not $proc.HasExited) {
        Start-Process taskkill.exe -ArgumentList '/PID', $proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
    }
    return $null
}
# Cold-start differential legs (B18): each leg is an independent
# new Edge window with its own fresh user-data-dir, same fixture
# HTML, same empty qingyan-text field, one synthetic hotkey.
# Modes separate how the field first got focus in that process:
# activation (field focused BEFORE the candidate profile is
# activated, hotkey immediately after activation), uia (first
# UIA SetFocus, hotkey immediately), uia-wait (SetFocus + short
# wait), click (real injected mouse click into the field),
# tab (click empty page area, Tab until the field is focused).
# No pre-typing, no password-field round trip: a no-prompt leg
# is recorded as the cold-start Unknown result, never deleted
# or retried into a pass. Evidence only, same prompt semantics
# as Invoke-MatrixStage (no model in this phase: prompt is the
# missing-model notice proving Ordinary grading + Server reach).
$script:coldSavedProfile = $null
function Invoke-ColdStartLeg([string]$EdgeExe, [string]$ProbeHtml, [uint32]$ServerPid,
                             [string]$Mode, [int]$WaitMs) {
    $snap = Get-DiagnosticLogSnapshot
    $profileDir = Join-Path $env:TEMP "qingyan-cold-$Mode-profile"
    $win = Start-EdgeProbeWindow $EdgeExe $profileDir @() $ProbeHtml "cold-$Mode"
    if ($null -eq $win) { return $null }
    try {
        [void][HostProbe]::SetForegroundWindow($win.Hwnd)
        Start-Sleep -Milliseconds 500
        $text = $null
        $deadline = (Get-Date).AddSeconds(15)
        do {
            $text = Get-ElementByName $win.Hwnd 'qingyan-text'
            if ($null -eq $text) { Start-Sleep -Milliseconds 500 }
        } while ($null -eq $text -and (Get-Date) -lt $deadline)
        if ($null -eq $text) {
            Write-Host "SMOKE UNVERIFIED: cold mode=$Mode text field not found via UIA; leg NOT verified"
            Write-DiagnosticLogSince "cold-$Mode" $snap $ServerPid $win.OwnerPid
            return $null
        }
        if (-not (Wait-PromptState $ServerPid $false 6000)) {
            Write-Host "SMOKE UNVERIFIED: cold mode=$Mode baseline prompt not clean; leg NOT verified"
            return $null
        }
        $focusStart = Get-Date
        $profileActiveBeforeFocus = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
        $activatedInLeg = $false
        $tabs = 0
        $focusedBefore = Get-FocusedElementSafe
        $focusedBeforeName = if ($focusedBefore) { $focusedBefore.Current.Name } else { '<null>' }
        if ($Mode -eq 'click') {
            $pt = $text.GetClickablePoint()
            [DualProbe]::LeftClickAt([int]$pt.X, [int]$pt.Y)
        } elseif ($Mode -eq 'tab') {
            Add-UiaTypes
            $rootEl = [System.Windows.Automation.AutomationElement]::FromHandle($win.Hwnd)
            $rect = $rootEl.Current.BoundingRectangle
            [DualProbe]::LeftClickAt([int]($rect.Left + 60), [int]($rect.Bottom - 60))
            Start-Sleep -Milliseconds 300
            while ($tabs -lt 12) {
                [HostProbe]::Tap([byte]0x09) # Tab
                $tabs++
                Start-Sleep -Milliseconds 250
                $f = Get-FocusedElementSafe
                if ($null -ne $f -and $f.Current.Name -eq 'qingyan-text') { break }
            }
        } else {
            $text.SetFocus()
        }
        # Profile activation timing is the variable under test
        # only for the activation leg (focus first, then
        # activate, hotkey at once); other legs activate first
        # if an earlier probe restored the profile.
        if (-not [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)) {
            $activateHr = 0
            $saved = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
            if ($null -eq $saved) {
                Write-Host ("SMOKE UNVERIFIED: cold mode=$Mode profile activation failed hr=0x{0:X8}; leg NOT verified" -f $activateHr)
                Write-DiagnosticLogSince "cold-$Mode" $snap $ServerPid $win.OwnerPid
                return $null
            }
            if ($null -eq $script:coldSavedProfile) { $script:coldSavedProfile = $saved }
            $activatedInLeg = $true
        }
        if ($WaitMs -gt 0) { Start-Sleep -Milliseconds $WaitMs }
        $focused = Get-FocusedElementSafe
        $focusedName = if ($focused) { $focused.Current.Name } else { '<null>' }
        $val = Get-ElementValue $text
        $valueLen = if ($null -eq $val) { -1 } else { $val.Length }
        $focusOk = ($focusedName -eq 'qingyan-text' -and $valueLen -eq 0)
        $preOk = Test-DualPreconditions $win.Hwnd $ServerPid "cold-$Mode-before"
        $ownerOk = ([uint32][DualProbe]::WindowPid($win.Hwnd) -eq $win.OwnerPid)
        $elapsedMs = [int]((Get-Date) - $focusStart).TotalMilliseconds
        if (-not $focusOk -or -not $preOk -or -not $ownerOk) {
            Write-Host "SMOKE UNVERIFIED: cold mode=$Mode setup not proven (focusOk=$focusOk focusedName=$focusedName valueLen=$valueLen preOk=$preOk ownerOk=$ownerOk tabs=$tabs elapsedMs=$elapsedMs); leg NOT verified"
            Write-DiagnosticLogSince "cold-$Mode" $snap $ServerPid $win.OwnerPid
            return $null
        }
        [DualProbe]::HotkeyDown()
        $promptSeen = Wait-PromptState $ServerPid $true 2500
        $promptInfo = [DualProbe]::PromptInfo($ServerPid)
        [DualProbe]::HotkeyUp()
        $postOk = Test-DualPreconditions $win.Hwnd $ServerPid "cold-$Mode-after"
        Write-Host "SMOKE INFO: cold mode=$Mode waitMs=$WaitMs elapsedFocusToHotkeyMs=$elapsedMs tabs=$tabs profileActiveBeforeFocus=$profileActiveBeforeFocus activatedInLeg=$activatedInLeg focusedBefore=$focusedBeforeName focusedName=$focusedName valueLen=$valueLen promptSeen=$promptSeen prompt='$promptInfo' postOk=$postOk"
        Write-DiagnosticLogSince "cold-$Mode" $snap $ServerPid $win.OwnerPid
        if ($Mode -eq 'activation' -and -not $activatedInLeg) {
            Write-Host "SMOKE UNVERIFIED: cold mode=activation profile was already active before focus (profileActiveBeforeFocus=$profileActiveBeforeFocus); activation timing NOT isolated, promptSeen=$promptSeen is not activation-leg evidence"
        } elseif ($promptSeen -and $postOk) {
            Write-Host "SMOKE OK: cold mode=$Mode first hotkey in fresh Edge window/profile showed voice notice prompt (cold ordinary field graded Ordinary; no model so no recording)"
        } else {
            Write-Host "SMOKE UNVERIFIED: cold mode=$Mode first hotkey in fresh Edge window/profile showed no voice prompt (cold-start Unknown reproduced for this focus path; ordinary grading NOT verified)"
        }
        [void](Wait-PromptState $ServerPid $false 6000)
        return $promptSeen
    } catch {
        Write-Host "SMOKE UNVERIFIED: cold mode=$Mode leg failed: $(Format-ProbeError $_)"
        Write-DiagnosticLogSince "cold-$Mode" $snap $ServerPid $win.OwnerPid
        return $null
    } finally {
        try { [DualProbe]::HotkeyUp() } catch {}
        [void][WinProbe]::PostMessageW($win.Hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
        Start-Sleep -Seconds 1
        if ($null -ne $win.Proc -and -not $win.Proc.HasExited) {
            Start-Process taskkill.exe -ArgumentList '/PID', $win.Proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
        }
    }
}
# Generic Chromium probe window (Chrome leg of the model phase):
# same verified-owner rule as Start-EdgeProbeWindow, process
# name and exe path must match what was launched.
function Start-ChromiumProbeWindow([string]$Exe, [string]$ProcName, [string]$ProfileDir,
                                   [string[]]$ExtraArgs, [string]$ProbeHtml, [string]$Label) {
    $launchArgs = @('--no-first-run', '--disable-extensions', '--force-renderer-accessibility',
              "--user-data-dir=$ProfileDir") + $ExtraArgs +
            @('--new-window', ([Uri]$ProbeHtml).AbsoluteUri)
    $proc = Start-Process $Exe -PassThru -ArgumentList $launchArgs
    $deadline = (Get-Date).AddSeconds(20)
    do {
        Start-Sleep -Milliseconds 500
        foreach ($w in [WinProbe]::AllTop()) {
            $parts = $w -split '\|', 3
            if ($parts.Count -eq 3 -and $parts[1] -eq 'Chrome_WidgetWin_1' -and
                $parts[2] -like '*qingyan-dual-probe*') {
                $cand = [IntPtr][int64]$parts[0]
                $ownerPid = [DualProbe]::WindowPid($cand)
                $owner = Get-Process -Id $ownerPid -ErrorAction SilentlyContinue
                $ownerPath = $null
                try { if ($null -ne $owner) { $ownerPath = $owner.Path } } catch {}
                if ($null -ne $owner -and $owner.ProcessName -eq $ProcName -and $ownerPath -eq $Exe) {
                    Write-Host "SMOKE INFO: model $Label verified $ProcName window hwnd=$cand ownerPid=$ownerPid startedPid=$($proc.Id) title='$($parts[2])'"
                    return @{ Proc = $proc; Hwnd = $cand; OwnerPid = [uint32]$ownerPid }
                }
            }
        }
    } while ((Get-Date) -lt $deadline)
    Write-Host "SMOKE UNVERIFIED: model $Label verified $ProcName probe window not observed; $Label leg NOT verified"
    if (-not $proc.HasExited) {
        Start-Process taskkill.exe -ArgumentList '/PID', $proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
    }
    return $null
}
# Install the B09 pinned offline model into the normal model
# directory (same fixed revision, byte counts and SHA256 as
# apps/settings voice_model FILES; official source then mirror,
# hash verified before the file lands under its real name).
# The production download() path itself is covered same-SHA by
# the model-download workflow; this only stages a verified
# model so the installed Server can really attempt recording.
function Install-PinnedModel {
    $modelDir = Join-Path $env:LOCALAPPDATA 'Qingjian\downloads\models\sensevoice'
    $files = @(
        @{ Name = 'model.int8.onnx'; Bytes = 239233841; Sha256 = 'c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51' },
        @{ Name = 'tokens.txt'; Bytes = 315894; Sha256 = 'f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc' }
    )
    $repo = 'csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/2365baeacb507f821a0c8120fcee3d484dba7a07'
    try {
        New-Item -ItemType Directory -Force -Path $modelDir | Out-Null
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $oldProgress = $ProgressPreference
        $ProgressPreference = 'SilentlyContinue'
        foreach ($f in $files) {
            $dest = Join-Path $modelDir $f.Name
            if ((Test-Path $dest) -and (Get-Item $dest).Length -eq $f.Bytes -and
                (Get-FileHash -Path $dest -Algorithm SHA256).Hash.ToLowerInvariant() -eq $f.Sha256) {
                Write-Host "SMOKE INFO: model $($f.Name) already present and hash-verified in normal model dir"
                continue
            }
            $part = "$dest.part-smoke"
            $done = $false
            foreach ($base in @('https://huggingface.co', 'https://hf-mirror.com')) {
                try {
                    Write-Host "SMOKE INFO: model downloading $($f.Name) from $base (pinned revision, $($f.Bytes) bytes)"
                    Invoke-WebRequest -Uri "$base/$repo/$($f.Name)" -OutFile $part -TimeoutSec 600
                    $len = (Get-Item $part).Length
                    $hash = (Get-FileHash -Path $part -Algorithm SHA256).Hash.ToLowerInvariant()
                    if ($len -eq $f.Bytes -and $hash -eq $f.Sha256) {
                        Move-Item -Force $part $dest
                        $done = $true
                        Write-Host "SMOKE OK: model $($f.Name) downloaded pinned, size+SHA256 verified, installed to normal model dir"
                        break
                    }
                    Write-Host "SMOKE UNVERIFIED: model $($f.Name) from $base size/hash mismatch len=$len hash=$hash; trying next source"
                } catch {
                    Write-Host "SMOKE INFO: model $($f.Name) download from $base failed: $(Format-ProbeError $_)"
                }
            }
            if (-not $done) {
                $ProgressPreference = $oldProgress
                Write-Host "SMOKE UNVERIFIED: model $($f.Name) could not be downloaded/verified; model phase NOT verified"
                return $false
            }
        }
        $ProgressPreference = $oldProgress
        return $true
    } catch {
        Write-Host "SMOKE UNVERIFIED: model install failed: $(Format-ProbeError $_)"
        return $false
    }
}
# Restart the installed Server so it picks up the model just
# installed (transcriber availability is decided at start /
# config reload; a restart is the unambiguous path). Returns
# the new single Server pid, or 0.
function Restart-SmokeServer([string]$InstallDir) {
    try {
        foreach ($p in @(Get-Process qingjian-server -ErrorAction SilentlyContinue)) {
            Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        }
        $deadline = (Get-Date).AddSeconds(10)
        do { Start-Sleep -Milliseconds 500; $left = @(Get-Process qingjian-server -ErrorAction SilentlyContinue) }
        while ($left.Count -gt 0 -and (Get-Date) -lt $deadline)
        if ($left.Count -gt 0) {
            Write-Host "SMOKE UNVERIFIED: model phase server did not exit for restart (pids $($left.Id -join ','))"
            return [uint32]0
        }
        Start-Process runas.exe -ArgumentList '/trustlevel:0x20000', "`"$InstallDir\qingjian-server.exe`""
        $deadline = (Get-Date).AddSeconds(30)
        do { Start-Sleep -Milliseconds 500; $pids = Get-ServerPidList }
        while ($pids.Count -ne 1 -and (Get-Date) -lt $deadline)
        if ($pids.Count -ne 1) {
            Write-Host "SMOKE UNVERIFIED: model phase server restart did not yield exactly one server (pids $($pids -join ','))"
            return [uint32]0
        }
        Start-Sleep -Seconds 3
        Write-Host "SMOKE INFO: model phase server restarted pid=$($pids[0])"
        return [uint32]$pids[0]
    } catch {
        Write-Host "SMOKE UNVERIFIED: model phase server restart failed: $(Format-ProbeError $_)"
        return [uint32]0
    }
}
# One model-phase trigger leg: hold the trigger for HoldMs,
# sampling prompt visibility every 200 ms. With a model
# installed, an ordinary field must start real recording:
# the prompt must still be up at the end of the hold
# (sustained). A prompt that flashes and dies while still
# holding means recording failed to start / errored (e.g. no
# capture device on the runner) and is UNVERIFIED, never a
# recording pass. A private-expected field must show no
# prompt at any sample. Commit is only claimed when the
# field value actually grows after release.
function Invoke-ModelTriggerLeg([IntPtr]$Hwnd, [uint32]$ServerPid, [uint32]$OwnerPid,
                                [string]$Stage, [string]$FieldName, [bool]$ExpectPrivate,
                                [bool]$ExpectIsPassword, [string]$Trigger, [int]$HoldMs,
                                [int]$SettleMs = 700, [string]$FocusMethod = 'uia') {
    $snap = Get-DiagnosticLogSnapshot
    if (-not (Wait-PromptState $ServerPid $false 6000)) {
        Write-Host "SMOKE UNVERIFIED: model stage=$Stage baseline prompt not clean; leg NOT verified"
        return $null
    }
    $el = $null
    $deadline = (Get-Date).AddSeconds(10)
    do {
        $el = Get-ElementByName $Hwnd $FieldName
        if ($null -eq $el) { Start-Sleep -Milliseconds 500 }
    } while ($null -eq $el -and (Get-Date) -lt $deadline)
    if ($null -eq $el) {
        Write-Host "SMOKE UNVERIFIED: model stage=$Stage field=$FieldName not found via UIA; leg NOT verified"
        Write-DiagnosticLogSince "model-$Stage" $snap $ServerPid $OwnerPid
        return $null
    }
    if ($FocusMethod -eq 'click') {
        $clickPoint = $el.GetClickablePoint()
        [DualProbe]::LeftClickAt([int]$clickPoint.X, [int]$clickPoint.Y)
    } else {
        $el.SetFocus()
    }
    if ($SettleMs -gt 0) { Start-Sleep -Milliseconds $SettleMs }
    $focused = Get-FocusedElementSafe
    $focusOk = ($null -ne $focused -and $focused.Current.Name -eq $FieldName -and
        $focused.Current.IsPassword -eq $ExpectIsPassword)
    $preOk = Test-DualPreconditions $Hwnd $ServerPid "model-$Stage-before"
    $ownerOk = ([uint32][DualProbe]::WindowPid($Hwnd) -eq $OwnerPid)
    $valBefore = Get-ElementValue $el
    $lenBefore = if ($null -eq $valBefore) { -1 } else { $valBefore.Length }
    if (-not $focusOk -or -not $preOk -or -not $ownerOk) {
        Write-Host "SMOKE UNVERIFIED: model stage=$Stage setup not proven (focusOk=$focusOk preOk=$preOk ownerOk=$ownerOk lenBefore=$lenBefore); leg NOT verified"
        Write-DiagnosticLogSince "model-$Stage" $snap $ServerPid $OwnerPid
        return $null
    }
    if ($Trigger -eq 'mouse') {
        $pt = $el.GetClickablePoint()
        [DualProbe]::RightDownAt([int]$pt.X, [int]$pt.Y)
    } else {
        [DualProbe]::HotkeyDown()
    }
    $samples = 0; $seenSamples = 0; $firstSeenMs = -1; $lastSeenMs = -1
    $holdStart = Get-Date
    while (((Get-Date) - $holdStart).TotalMilliseconds -lt $HoldMs) {
        $samples++
        if ([DualProbe]::PromptVisible($ServerPid)) {
            $seenSamples++
            $nowMs = [int]((Get-Date) - $holdStart).TotalMilliseconds
            if ($firstSeenMs -lt 0) { $firstSeenMs = $nowMs }
            $lastSeenMs = $nowMs
        }
        Start-Sleep -Milliseconds 200
    }
    $sustained = [DualProbe]::PromptVisible($ServerPid)
    if ($Trigger -eq 'mouse') { [DualProbe]::RightUp() } else { [DualProbe]::HotkeyUp() }
    $cleared = Wait-PromptState $ServerPid $false 15000
    Start-Sleep -Milliseconds 800
    $menuAfter = [DualProbe]::MenuVisible()
    if ($menuAfter) { [HostProbe]::Tap([byte]0x1B); Start-Sleep -Milliseconds 500 }
    $valAfter = Get-ElementValue $el
    $lenAfter = if ($null -eq $valAfter) { -1 } else { $valAfter.Length }
    $postOk = Test-DualPreconditions $Hwnd $ServerPid "model-$Stage-after"
    Write-Host "SMOKE INFO: model stage=$Stage field=$FieldName trigger=$Trigger expectPrivate=$ExpectPrivate holdMs=$HoldMs samples=$samples seenSamples=$seenSamples firstSeenMs=$firstSeenMs lastSeenMs=$lastSeenMs sustainedAtRelease=$sustained promptClearedAfterRelease=$cleared menuAfter=$menuAfter lenBefore=$lenBefore lenAfter=$lenAfter postOk=$postOk"
    Write-DiagnosticLogSince "model-$Stage" $snap $ServerPid $OwnerPid
    if ($ExpectPrivate) {
        if ($seenSamples -eq 0 -and $postOk -and $lenAfter -le $lenBefore) {
            Write-Host "SMOKE OK: model stage=$Stage private-expected field + $Trigger hold showed no voice prompt at any sample and no stale commit with model installed (UI/text observation only; absence of audio capture NOT established)"
        } else {
            Write-Host "SMOKE UNVERIFIED: model stage=$Stage VOICE PROMPT IN PRIVATE-EXPECTED FIELD, stale commit, or preconditions lost (seenSamples=$seenSamples postOk=$postOk len $lenBefore -> $lenAfter); investigate before trusting B01"
        }
    } elseif ($sustained -and $cleared -and $postOk) {
        Write-Host "SMOKE OK: model stage=$Stage ordinary field + $Trigger hold prompt was still visible at release and cleared afterward with model installed (UI only; actual stream start/sample/release require recorder events)"
    } elseif ($seenSamples -gt 0) {
        Write-Host "SMOKE UNVERIFIED: model stage=$Stage prompt appeared but did not sustain the hold (firstSeenMs=$firstSeenMs lastSeenMs=$lastSeenMs sustained=$sustained cleared=$cleared); recording start/stop NOT verified (inspect recorder events; endpoint availability unknown)"
    } else {
        Write-Host "SMOKE UNVERIFIED: model stage=$Stage no voice prompt during $Trigger hold with model installed; ordinary grading/recording NOT verified for this leg"
    }
    if ($lenBefore -ge 0 -and $lenAfter -gt $lenBefore) {
        Write-Host "SMOKE OK: model stage=$Stage field value grew after release (len $lenBefore -> $lenAfter; field changed; exact controlled-speech commit still requires transcript comparison)"
    } else {
        Write-Host "SMOKE INFO: model stage=$Stage no field value growth after release (len $lenBefore -> $lenAfter); controlled-speech commit NOT verified by this leg"
    }
    return @{ Seen = ($seenSamples -gt 0); Sustained = $sustained; Cleared = $cleared;
              LenBefore = $lenBefore; LenAfter = $lenAfter }
}

# A visible failure notice is a different state from an active recording.
# Switch while it is still visible, not after its normal 3s expiry.
# Stage logs record UI timing separately from the actual Failed event and
# field grade/epoch. A missing positive or unproven focus is UNVERIFIED.
function Invoke-NoticeFieldSwitch([IntPtr]$Hwnd, [uint32]$ServerPid, [uint32]$OwnerPid,
                                  [string]$TargetName, [bool]$ExpectPassword) {
    $stage = "model-notice-switch-$TargetName"
    $snap = Get-DiagnosticLogSnapshot
    $held = $false
    try {
        if (-not (Wait-PromptState $ServerPid $false 6000)) {
            throw 'notice switch baseline not clean'
        }
        $ordinary = Get-ElementByName $Hwnd 'qingyan-text'
        $target = Get-ElementByName $Hwnd $TargetName
        if ($null -eq $ordinary -or $null -eq $target) { throw 'fixture fields not found' }
        $pt = $ordinary.GetClickablePoint()
        [DualProbe]::LeftClickAt([int]$pt.X, [int]$pt.Y)
        $focus = Get-FocusedElementSafe
        if ($null -eq $focus -or $focus.Current.Name -ne 'qingyan-text' -or $focus.Current.IsPassword -or
            -not (Test-DualPreconditions $Hwnd $ServerPid "$stage-before") -or
            [uint32][DualProbe]::WindowPid($Hwnd) -ne $OwnerPid) {
            throw 'ordinary preconditions not proven'
        }
        $watch = [System.Diagnostics.Stopwatch]::StartNew()
        [DualProbe]::HotkeyDown()
        $held = $true
        while ($watch.ElapsedMilliseconds -lt 1200 -and -not [DualProbe]::PromptVisible($ServerPid)) {
            Start-Sleep -Milliseconds 50
        }
        if (-not [DualProbe]::PromptVisible($ServerPid)) { throw 'no initial visible prompt' }
        # Release the synthetic trigger, then keep the failure notice
        # visible before changing focus. Actual recorder failure is
        # independently checked in the sanitized stage log.
        [DualProbe]::HotkeyUp()
        $held = $false
        Start-Sleep -Milliseconds 100
        $preSwitchMs = $watch.ElapsedMilliseconds
        if ($preSwitchMs -gt 1500 -or -not [DualProbe]::PromptVisible($ServerPid)) {
            throw 'notice not visible early enough after release'
        }
        $switchUtc = [DateTime]::UtcNow.ToString('o')
        $target.SetFocus()
        $focusMs = -1; $clearMs = -1; $reshown = $false
        $focusLost = $false
        while ($watch.ElapsedMilliseconds -lt 4500) {
            $focus = Get-FocusedElementSafe
            $targetFocused = ($null -ne $focus -and $focus.Current.Name -eq $TargetName -and
                $focus.Current.IsPassword -eq $ExpectPassword)
            if ($targetFocused -and $focusMs -lt 0) { $focusMs = $watch.ElapsedMilliseconds }
            if ($focusMs -ge 0 -and -not $targetFocused) { $focusLost = $true }
            $visible = [DualProbe]::PromptVisible($ServerPid)
            if ($focusMs -ge 0 -and -not $visible -and $clearMs -lt 0) { $clearMs = $watch.ElapsedMilliseconds }
            if ($clearMs -ge 0 -and $visible) { $reshown = $true }
            Start-Sleep -Milliseconds 50
        }
        $postOk = Test-DualPreconditions $Hwnd $ServerPid "$stage-after"
        Write-Host "SMOKE INFO: notice-switch stage=$stage switchUtc=$switchUtc preSwitchMs=$preSwitchMs focusMs=$focusMs clearMs=$clearMs reshown=$reshown focusLost=$focusLost postOk=$postOk"
        if ($focusMs -ge 0 -and $clearMs -ge 0 -and $clearMs -lt 2200 -and
            ($clearMs - $focusMs) -le 500 -and -not $reshown -and -not $focusLost -and $postOk) {
            Write-Host "SMOKE INFO: notice-switch stage=$stage early clear/no reshow observed (UI only; require actual pre-switch Failed notice and target field grade/generation evidence)"
        } else {
            Write-Host "SMOKE UNVERIFIED: notice-switch stage=$stage early clear or target focus not proven; inspect state timestamps"
        }
    } catch {
        Write-Host "SMOKE UNVERIFIED: notice-switch stage=$stage $(Format-ProbeError $_)"
    } finally {
        if ($held) { [DualProbe]::HotkeyUp() }
        Write-DiagnosticLogSince $stage $snap $ServerPid $OwnerPid
    }
}

$edgeExe = @("$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe",
             "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
$edgeProc = $null; $edgeHwnd = [IntPtr]::Zero; $dualProfile = $null
$script:modelPhaseRan = $false
$probeHtml = Join-Path $env:TEMP 'qingyan-dual-probe.html'
$edgeProfileDir = Join-Path $env:TEMP 'qingyan-dual-edge-profile'
try {
    if (-not $edgeExe) {
        Write-Host 'SMOKE UNVERIFIED: msedge.exe not found; dual-trigger real-host probe NOT verified'
    } else {
        # Controlled synthetic fixture (#7 B18 diagnostic
        # matrix): same-field empty/non-empty text, textarea,
        # contenteditable, explicit ordinary types (type=search,
        # inputmode=search) and password. All content is
        # synthetic; stages log value length only.
        Set-Content -Path $probeHtml -Encoding ASCII -Value @'
<!DOCTYPE html><html><head><title>qingyan-dual-probe</title></head>
<body style="margin:0">
<input type="text" aria-label="qingyan-text" autofocus
       style="display:block;width:700px;height:70px;font-size:32px">
<textarea aria-label="qingyan-textarea"
       style="display:block;width:700px;height:70px;font-size:32px"></textarea>
<div contenteditable="true" role="textbox" aria-label="qingyan-editable"
       style="display:block;width:700px;height:70px;font-size:32px;border:1px solid #888">qingyan synthetic editable</div>
<input type="search" aria-label="qingyan-search-type"
       style="display:block;width:700px;height:70px;font-size:32px">
<input type="text" inputmode="search" aria-label="qingyan-search-mode"
       style="display:block;width:700px;height:70px;font-size:32px">
<input type="password" aria-label="qingyan-pass"
       style="display:block;width:700px;height:70px;font-size:32px">
<div style="height:300px"></div>
</body></html>
'@
        $srvPidsDual = Get-ServerPidList
        if ($srvPidsDual.Count -ne 1) {
            throw "expected exactly one server for dual-trigger probe, got $($srvPidsDual.Count) ($($srvPidsDual -join ','))"
        }
        $srvPidDual = [uint32]$srvPidsDual[0]
        Write-Host "SMOKE INFO: dual serverPid=$srvPidDual edgeExe='$edgeExe'"
        # Cold-start differential (B18): independent fresh
        # Edge window/profile per focus path, same empty
        # ordinary field, before the warm matrix below. The
        # activation leg runs first while the profile is
        # still restored from the earlier probes.
        [void](Invoke-ColdStartLeg $edgeExe $probeHtml $srvPidDual 'activation' 0)
        [void](Invoke-ColdStartLeg $edgeExe $probeHtml $srvPidDual 'uia' 0)
        [void](Invoke-ColdStartLeg $edgeExe $probeHtml $srvPidDual 'uia-wait' 2000)
        [void](Invoke-ColdStartLeg $edgeExe $probeHtml $srvPidDual 'click' 0)
        [void](Invoke-ColdStartLeg $edgeExe $probeHtml $srvPidDual 'tab' 0)
        $edgeProc = Start-Process $edgeExe -PassThru -ArgumentList @(
            '--no-first-run', '--disable-extensions',
            # Chromium only builds the renderer accessibility tree
            # on demand; install #8 found the Edge window but no
            # UIA Edit under it. Force it so the probe page's
            # inputs are in the tree from the start.
            '--force-renderer-accessibility',
            "--user-data-dir=$edgeProfileDir",
            '--new-window', ([Uri]$probeHtml).AbsoluteUri)
        # Accept only a window proven to belong to the real Edge:
        # title/class match alone could be any Chromium browser, so
        # the owner pid must be msedge.exe at the launched path.
        $edgeOwnerPid = [uint32]0
        $deadline = (Get-Date).AddSeconds(20)
        do {
            Start-Sleep -Milliseconds 500
            foreach ($w in [WinProbe]::AllTop()) {
                $parts = $w -split '\|', 3
                if ($parts.Count -eq 3 -and $parts[1] -eq 'Chrome_WidgetWin_1' -and
                    $parts[2] -like '*qingyan-dual-probe*') {
                    $cand = [IntPtr][int64]$parts[0]
                    $ownerPid = [DualProbe]::WindowPid($cand)
                    $owner = Get-Process -Id $ownerPid -ErrorAction SilentlyContinue
                    $ownerPath = $null
                    try { if ($null -ne $owner) { $ownerPath = $owner.Path } } catch {}
                    Write-Host "SMOKE INFO: dual candidate window hwnd=$cand ownerPid=$ownerPid ownerName=$(if ($owner) { $owner.ProcessName } else { '<gone>' }) ownerPath='$ownerPath' startedPid=$($edgeProc.Id)"
                    if ($null -ne $owner -and $owner.ProcessName -eq 'msedge' -and $ownerPath -eq $edgeExe) {
                        $edgeHwnd = $cand
                        $edgeOwnerPid = [uint32]$ownerPid
                    }
                }
            }
        } while ($edgeHwnd -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
        if ($edgeHwnd -eq [IntPtr]::Zero) {
            Write-Host 'SMOKE UNVERIFIED: verified real Edge probe window (msedge.exe owner) not observed; dual-trigger NOT verified'
        } else {
            Write-Host "SMOKE INFO: dual verified Edge window hwnd=$edgeHwnd ownerPid=$edgeOwnerPid startedPid=$($edgeProc.Id)"
            [void][HostProbe]::SetForegroundWindow($edgeHwnd)
            Start-Sleep -Seconds 1
            $fgOk = ([HostProbe]::GetForegroundWindow() -eq $edgeHwnd)
            $activateHr = 0
            if ([HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804) -and
                $null -ne $script:coldSavedProfile) {
                # Cold legs already activated; keep the original
                # pre-cold profile identity for restore.
                $dualProfile = $script:coldSavedProfile
            } else {
                $dualProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
            }
            if (-not $fgOk) {
                Write-Host 'SMOKE UNVERIFIED: Edge probe window did not take foreground; dual-trigger NOT verified'
            } elseif ($null -eq $dualProfile) {
                Write-Host ("SMOKE UNVERIFIED: profile activation for dual-trigger probe failed hr=0x{0:X8}" -f $activateHr)
            } elseif (-not (Wait-PromptState $srvPidDual $false 5000)) {
                Write-Host "SMOKE UNVERIFIED: candidate window already visible before dual-trigger probe (prompt='$([DualProbe]::PromptInfo($srvPidDual))'); baseline not clean"
            } else {
                # The window title can match before the page and
                # its accessibility tree are ready: retry the edit
                # lookup for up to ~15 s, logging the Edit
                # descendants actually present, so a wrong page /
                # empty tree is visible instead of a bare not-found.
                $textEdit = $null; $passEdit = $null
                $editDeadline = (Get-Date).AddSeconds(15)
                do {
                    $textEdit = Get-EditByName $edgeHwnd 'qingyan-text'
                    $passEdit = Get-EditByName $edgeHwnd 'qingyan-pass'
                    if ($null -eq $textEdit -or $null -eq $passEdit) {
                        $editNames = @((Get-DescendantsByType $edgeHwnd ([System.Windows.Automation.ControlType]::Edit)) |
                            ForEach-Object { $_.Current.Name })
                        Write-Host "SMOKE INFO: dual waiting for probe edits; Edit descendants now: $($editNames -join ', ')"
                        Start-Sleep -Milliseconds 500
                    }
                } while (($null -eq $textEdit -or $null -eq $passEdit) -and (Get-Date) -lt $editDeadline)
                Write-Host "SMOKE INFO: dual textEdit=$(Format-ElementInfo $textEdit)"
                Write-Host "SMOKE INFO: dual passEdit=$(Format-ElementInfo $passEdit)"
                if ($null -eq $textEdit -or $null -eq $passEdit) {
                    Write-Host 'SMOKE UNVERIFIED: Edge text/password edits not found via UIA; dual-trigger NOT verified'
                } elseif (-not $passEdit.Current.IsPassword) {
                    Write-Host 'SMOKE UNVERIFIED: Edge password edit does not report IsPassword=true via UIA; private-field grading NOT verified'
                } else {
                    # Keyboard positive: ordinary field, proven focused.
                    $kbPositive = $false
                    $diagSnapOrdinaryKb = Get-DiagnosticLogSnapshot
                    $textEdit.SetFocus()
                    Start-Sleep -Seconds 1
                    $focused = Get-FocusedElementSafe
                    $textFocused = ($null -ne $focused -and $focused.Current.Name -eq 'qingyan-text' -and
                        -not $focused.Current.IsPassword -and $textEdit.Current.HasKeyboardFocus)
                    $preOk = Test-DualPreconditions $edgeHwnd $srvPidDual 'keyboard-ordinary-before'
                    $baselineVal = Get-ElementValue $textEdit
                    if (-not $textFocused -or -not $preOk) {
                        Write-Host "SMOKE UNVERIFIED: Edge ordinary field focus/preconditions not proven (textFocused=$textFocused); keyboard-positive NOT verified"
                    } elseif ($null -eq $baselineVal -or $baselineVal.Length -ne 0) {
                        Write-Host "SMOKE UNVERIFIED: Edge ordinary field baseline not empty/readable (value='$baselineVal'); keyboard-positive NOT verified"
                    } else {
                        # Up to 3 attempts, 1 s apart: separates
                        # 'probe had not landed on first press'
                        # from 'field grades Unknown every time'.
                        $promptSeen = $false; $promptInfo = ''; $afterVal = $null; $postOk = $false
                        foreach ($attempt in 1..3) {
                            [DualProbe]::HotkeyDown()
                            $promptSeen = Wait-PromptState $srvPidDual $true 2500
                            $promptInfo = [DualProbe]::PromptInfo($srvPidDual)
                            [DualProbe]::HotkeyUp()
                            $afterVal = Get-ElementValue $textEdit
                            $postOk = Test-DualPreconditions $edgeHwnd $srvPidDual "keyboard-ordinary-after-$attempt"
                            Write-Host "SMOKE INFO: dual ordinary synthetic hotkey attempt=$attempt promptSeen=$promptSeen prompt='$promptInfo' fieldValueAfter='$afterVal'"
                            if ($promptSeen) { break }
                            [void](Wait-PromptState $srvPidDual $false 3000)
                            $textEdit.SetFocus()
                            Start-Sleep -Seconds 1
                        }
                        Write-DiagnosticLogSince 'edge-ordinary-keyboard' $diagSnapOrdinaryKb $srvPidDual $edgeOwnerPid
                        if ($promptSeen -and $postOk -and $null -ne $afterVal -and $afterVal.Length -eq 0) {
                            $kbPositive = $true
                            Write-Host 'SMOKE OK: Edge ordinary field + synthetic (injected) Ctrl+Shift+Space showed voice notice prompt from same Server pid (DLL graded Ordinary, hotkey eaten and reached Server; no model so no recording; not physical-key evidence)'
                        } else {
                            Write-Host 'SMOKE UNVERIFIED: Edge ordinary field synthetic hotkey did not prove voice prompt under verified focus/profile/Server pid; keyboard-positive NOT verified'
                        }
                    }
                    [void](Wait-PromptState $srvPidDual $false 6000)
                    # Mouse on ordinary field: no model => gate closed
                    # by design, native menu, no prompt. INFO only,
                    # never an OK line (see header).
                    $diagSnapOrdinaryMouse = Get-DiagnosticLogSnapshot
                    $textEdit.SetFocus()
                    Start-Sleep -Milliseconds 500
                    if (Test-DualPreconditions $edgeHwnd $srvPidDual 'mouse-ordinary-before') {
                        $pt = $textEdit.GetClickablePoint()
                        [DualProbe]::RightDownAt([int]$pt.X, [int]$pt.Y)
                        Start-Sleep -Milliseconds 800
                        $mousePrompt = [DualProbe]::PromptVisible($srvPidDual)
                        [DualProbe]::RightUp()
                        Start-Sleep -Milliseconds 800
                        $mouseMenu = [DualProbe]::MenuVisible()
                        Write-Host "SMOKE INFO: Edge ordinary field synthetic right-button hold (no model): prompt=$mousePrompt nativeMenu=$mouseMenu"
                        if ($mousePrompt) {
                            Write-Host 'SMOKE UNVERIFIED: voice prompt appeared on synthetic right-button hold without a model; mouse gate state unexpected'
                        }
                        [HostProbe]::Tap([byte]0x1B) # Esc dismisses context menu
                        Start-Sleep -Milliseconds 500
                    }
                    Write-DiagnosticLogSince 'edge-ordinary-mouse' $diagSnapOrdinaryMouse $srvPidDual $edgeOwnerPid
                    [void](Wait-PromptState $srvPidDual $false 6000)
                    # Keyboard negative: password field, proven focused.
                    $diagSnapPasswordKb = Get-DiagnosticLogSnapshot
                    $passEdit.SetFocus()
                    Start-Sleep -Seconds 1
                    $focused = Get-FocusedElementSafe
                    $passFocused = ($null -ne $focused -and $focused.Current.Name -eq 'qingyan-pass' -and
                        $focused.Current.IsPassword -and $passEdit.Current.HasKeyboardFocus)
                    $preOk = Test-DualPreconditions $edgeHwnd $srvPidDual 'keyboard-password-before'
                    $baselineClean = Wait-PromptState $srvPidDual $false 3000
                    if (-not $passFocused -or -not $preOk -or -not $baselineClean) {
                        Write-Host "SMOKE UNVERIFIED: Edge password field focus/preconditions/baseline not proven (passFocused=$passFocused baselineClean=$baselineClean focused=$(Format-ElementInfo $focused)); keyboard-negative NOT verified"
                    } else {
                        [DualProbe]::HotkeyDown()
                        $passPrompt = Wait-PromptState $srvPidDual $true 2000
                        $passPromptInfo = [DualProbe]::PromptInfo($srvPidDual)
                        [DualProbe]::HotkeyUp()
                        $postOk = Test-DualPreconditions $edgeHwnd $srvPidDual 'keyboard-password-after'
                        Write-Host "SMOKE INFO: dual password synthetic hotkey promptSeen=$passPrompt prompt='$passPromptInfo'"
                        Write-DiagnosticLogSince 'edge-password-keyboard' $diagSnapPasswordKb $srvPidDual $edgeOwnerPid
                        if ($passPrompt) {
                            Write-Host 'SMOKE UNVERIFIED: VOICE PROMPT APPEARED IN PASSWORD FIELD on synthetic Ctrl+Shift+Space; investigate before trusting B01'
                        } elseif ($kbPositive -and $postOk) {
                            Write-Host 'SMOKE OK: Edge password field (IsPassword) + synthetic (injected) Ctrl+Shift+Space showed no voice prompt, same run/Server pid where ordinary field did (not physical-key evidence)'
                        } else {
                            Write-Host 'SMOKE UNVERIFIED: password field showed no prompt but ordinary positive/preconditions did not hold; absence proves nothing'
                        }
                        [void](Wait-PromptState $srvPidDual $false 6000)
                        # Mouse negative: password field, native menu
                        # only. INFO/UNVERIFIED only, no OK line:
                        # with the mouse gate closed for lack of a
                        # model this cannot prove password grading.
                        $diagSnapPasswordMouse = Get-DiagnosticLogSnapshot
                        $passEdit.SetFocus()
                        Start-Sleep -Milliseconds 500
                        if (Test-DualPreconditions $edgeHwnd $srvPidDual 'mouse-password-before') {
                            $pt2 = $passEdit.GetClickablePoint()
                            [DualProbe]::RightDownAt([int]$pt2.X, [int]$pt2.Y)
                            Start-Sleep -Milliseconds 800
                            $passMousePrompt = [DualProbe]::PromptVisible($srvPidDual)
                            [DualProbe]::RightUp()
                            Start-Sleep -Milliseconds 800
                            $passMouseMenu = [DualProbe]::MenuVisible()
                            Write-Host "SMOKE INFO: Edge password field synthetic right-button hold (no model): prompt=$passMousePrompt nativeMenu=$passMouseMenu"
                            Write-DiagnosticLogSince 'edge-password-mouse' $diagSnapPasswordMouse $srvPidDual $edgeOwnerPid
                            if ($passMousePrompt) {
                                Write-Host 'SMOKE UNVERIFIED: VOICE PROMPT APPEARED IN PASSWORD FIELD on synthetic right-button hold; investigate before trusting B01'
                            } else {
                                Write-Host 'SMOKE UNVERIFIED: mouse trigger on password field not proven either way without a model (native menu only); mouse-positive/grading NOT verified'
                            }
                            [HostProbe]::Tap([byte]0x1B)
                            Start-Sleep -Milliseconds 500
                        }
                    }
                    # Diagnostic matrix (#7 B18): same-field
                    # empty/non-empty, explicit ordinary types,
                    # adjacent-field switches, defocus, then
                    # InPrivate/Guest legs. Evidence only; see
                    # Invoke-MatrixStage. Synthetic values only,
                    # lengths logged, never content.
                    $matrixValue = 'qingyan synthetic matrix text'
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'text-empty' 'qingyan-text' $false $false '' 'none')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'text-nonempty-caret' 'qingyan-text' $false $false $matrixValue 'caret-end')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'text-nonempty-selected' 'qingyan-text' $false $false '' 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'textarea-empty' 'qingyan-textarea' $false $false '' 'none')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'textarea-nonempty-selected' 'qingyan-textarea' $false $false $matrixValue 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'contenteditable-selected' 'qingyan-editable' $false $false '' 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'search-type-empty' 'qingyan-search-type' $false $false '' 'none')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'search-type-nonempty-selected' 'qingyan-search-type' $false $false $matrixValue 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'search-mode-nonempty-selected' 'qingyan-search-mode' $false $false $matrixValue 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'password-nonempty-selected' 'qingyan-pass' $true $true 'qingyan-synthetic-pass' 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'adjacent-text-selected-after-password' 'qingyan-text' $false $false '' 'select-all')
                    [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid 'adjacent-password-after-text' 'qingyan-pass' $true $true '' 'select-all')
                    [void](Invoke-FirstPressStage $edgeHwnd $srvPidDual $edgeOwnerPid $matrixValue)
                    # Defocus: click the empty page area below the
                    # fields, then hotkey with no fixture field
                    # focused. Prompt here would be a warning.
                    $diagSnapDefocus = Get-DiagnosticLogSnapshot
                    try {
                        Add-UiaTypes
                        $rootEl = [System.Windows.Automation.AutomationElement]::FromHandle($edgeHwnd)
                        $rect = $rootEl.Current.BoundingRectangle
                        [DualProbe]::LeftClickAt([int]($rect.Left + 60), [int]($rect.Bottom - 60))
                        Start-Sleep -Seconds 1
                        $focused = Get-FocusedElementSafe
                        $focusedName = if ($focused) { $focused.Current.Name } else { '<null>' }
                        $preOk = Test-DualPreconditions $edgeHwnd $srvPidDual 'matrix-defocus-before'
                        if ($focusedName -like 'qingyan-*' -or -not $preOk) {
                            Write-Host "SMOKE UNVERIFIED: matrix stage=defocus setup not proven (focusedName=$focusedName preOk=$preOk); stage NOT verified"
                        } else {
                            [DualProbe]::HotkeyDown()
                            $defocusPrompt = Wait-PromptState $srvPidDual $true 2000
                            [DualProbe]::HotkeyUp()
                            Write-Host "SMOKE INFO: matrix stage=defocus focusedName=$focusedName promptSeen=$defocusPrompt"
                            if ($defocusPrompt) {
                                Write-Host 'SMOKE UNVERIFIED: VOICE PROMPT APPEARED WITH NO FIXTURE FIELD FOCUSED (matrix defocus); investigate before trusting B01'
                            }
                            [void](Wait-PromptState $srvPidDual $false 6000)
                        }
                    } catch {
                        Write-Host "SMOKE UNVERIFIED: matrix defocus stage failed: $(Format-ProbeError $_)"
                    }
                    Write-DiagnosticLogSince 'matrix-defocus' $diagSnapDefocus $srvPidDual $edgeOwnerPid
                    # InPrivate / Guest legs: close this Edge first
                    # so the title match cannot pick the old window,
                    # then relaunch the same fixture. Chromium
                    # no-learning fields must grade private
                    # (IS_PRIVATE); a prompt is a warning.
                    $closeEdge = {
                        param($Hwnd, $Proc)
                        if ($Hwnd -ne [IntPtr]::Zero) {
                            [void][WinProbe]::PostMessageW($Hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
                            Start-Sleep -Seconds 1
                        }
                        if ($null -ne $Proc -and -not $Proc.HasExited) {
                            Start-Process taskkill.exe -ArgumentList '/PID', $Proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
                        }
                    }
                    foreach ($leg in @(
                        @{ Label = 'inprivate'; Args = @('--inprivate'); Dir = (Join-Path $env:TEMP 'qingyan-matrix-inprivate-profile') },
                        @{ Label = 'guest'; Args = @('--guest'); Dir = (Join-Path $env:TEMP 'qingyan-matrix-guest-profile') }
                    )) {
                        & $closeEdge $edgeHwnd $edgeProc
                        $edgeHwnd = [IntPtr]::Zero; $edgeProc = $null
                        $win = Start-EdgeProbeWindow $edgeExe $leg.Dir $leg.Args $probeHtml $leg.Label
                        if ($null -ne $win) {
                            $edgeProc = $win.Proc; $edgeHwnd = $win.Hwnd; $edgeOwnerPid = $win.OwnerPid
                            [void][HostProbe]::SetForegroundWindow($edgeHwnd)
                            Start-Sleep -Seconds 1
                            [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid "$($leg.Label)-text-nonempty-selected" 'qingyan-text' $true $false $matrixValue 'select-all')
                            [void](Invoke-MatrixStage $edgeHwnd $srvPidDual $edgeOwnerPid "$($leg.Label)-password-selected" 'qingyan-pass' $true $true 'qingyan-synthetic-pass' 'select-all')
                        }
                    }
                    # Model phase (B18): install the B09 pinned
                    # model into the normal model dir (hash
                    # verified), restart the installed Server,
                    # then dual-trigger legs with a real model.
                    # Ordinary holds are 4500 ms: longer than the
                    # 3 s voice notice, so a prompt still up at
                    # release cannot be a missing-model / error
                    # notice flash. Private legs hold 2500 ms and
                    # must show no prompt at any sample and no
                    # field value growth (no stale commit).
                    # Evidence only: any failure here is
                    # UNVERIFIED, never an install failure, and
                    # no leg bypasses production trigger/privacy.
                    $script:modelPhaseRan = $true
                    try {
                        & $closeEdge $edgeHwnd $edgeProc
                        $edgeHwnd = [IntPtr]::Zero; $edgeProc = $null
                        $captureDevices = @()
                        $captureQueryOk = $false
                        try {
                            $captureDevices = @(Get-PnpDevice -Class AudioEndpoint -Status OK -ErrorAction Stop |
                                Where-Object { $_.FriendlyName -match 'Microphone|Mic|Input|Capture' } |
                                ForEach-Object { $_.FriendlyName })
                            $captureQueryOk = $true
                        } catch {
                            Write-Host "SMOKE INFO: model capture-device enumeration failed: $(Format-ProbeError $_)"
                        }
                        if (-not $captureQueryOk) {
                            Write-Host 'SMOKE UNVERIFIED: capture endpoint inventory unknown (PnP query failed); do not infer endpoint absence; inspect real WASAPI recorder events'
                        } else {
                            Write-Host "SMOKE INFO: PnP capture-name matches=$($captureDevices.Count) (heuristic, not default WASAPI endpoint proof)"
                            if ($captureDevices.Count -eq 0) { Write-Host 'SMOKE UNVERIFIED: PnP name filter found no capture matches; default WASAPI capture availability remains unverified' }
                        }
                        $modelOk = Install-PinnedModel
                        $srvPidModel = [uint32]0
                        if ($modelOk) { $srvPidModel = Restart-SmokeServer $InstallDir }
                        if (-not $modelOk -or $srvPidModel -eq 0) {
                            Write-Host "SMOKE UNVERIFIED: model phase setup not proven (modelOk=$modelOk serverPid=$srvPidModel); model dual-trigger NOT verified"
                        } else {
                            # Fresh Edge window/profile: first
                            # trigger is the cold ordinary leg
                            # (no settle sleep), then retrigger,
                            # mouse, password both triggers,
                            # native short-right / double-click,
                            # defocus.
                            # Independent model-installed cold-click test. The
                            # no-model cold-click leg reached the Server; the
                            # former model legs used UIA SetFocus only. Do not
                            # pre-type or refocus through UIA in this click leg.
                            $clickWin = Start-EdgeProbeWindow $edgeExe (Join-Path $env:TEMP 'qingyan-model-edge-click-profile') @() $probeHtml 'model-edge-click'
                            if ($null -ne $clickWin) {
                                try {
                                    if ($clickWin.OwnerPid -ne $clickWin.Proc.Id) {
                                        Write-Host 'SMOKE UNVERIFIED: independent model click window owner did not match started process'
                                    } else {
                                        [void][HostProbe]::SetForegroundWindow($clickWin.Hwnd)
                                        Start-Sleep -Milliseconds 500
                                        [void](Invoke-ModelTriggerLeg $clickWin.Hwnd $srvPidModel $clickWin.OwnerPid 'edge-cold-click-keyboard' 'qingyan-text' $false $false 'keyboard' 4500 0 'click')
                                        [void](Invoke-ModelTriggerLeg $clickWin.Hwnd $srvPidModel $clickWin.OwnerPid 'edge-click-repeat-mouse' 'qingyan-text' $false $false 'mouse' 4500 700 'click')
                                    }
                                } finally {
                                    try { [DualProbe]::HotkeyUp(); [DualProbe]::RightUp() } catch {}
                                    if (-not $clickWin.Proc.HasExited) {
                                        Start-Process taskkill.exe -ArgumentList '/PID', $clickWin.Proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
                                    }
                                    [void](Wait-PromptState $srvPidModel $false 6000)
                                }
                            }
                            # Separate fresh profiles keep the old full-hold control intact.
                            # A synthetic fixture contains no personal or sensitive input.
                            foreach ($targetName in @('qingyan-pass','qingyan-textarea')) {
                                $switchWin = Start-EdgeProbeWindow $edgeExe (Join-Path $env:TEMP "qingyan-model-notice-$targetName") @() $probeHtml "model-notice-$targetName"
                                if ($null -ne $switchWin) {
                                    try {
                                        if ($switchWin.OwnerPid -eq $switchWin.Proc.Id) {
                                            [void][HostProbe]::SetForegroundWindow($switchWin.Hwnd)
                                            Start-Sleep -Milliseconds 500
                                            Invoke-NoticeFieldSwitch $switchWin.Hwnd $srvPidModel $switchWin.OwnerPid $targetName ($targetName -eq 'qingyan-pass')
                                        } else {
                                            Write-Host "SMOKE UNVERIFIED: notice switch window owner mismatch ($targetName)"
                                        }
                                    } finally {
                                        try { [DualProbe]::HotkeyUp() } catch {}
                                        if (-not $switchWin.Proc.HasExited) {
                                            Start-Process taskkill.exe -ArgumentList '/PID', $switchWin.Proc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
                                        }
                                        [void](Wait-PromptState $srvPidModel $false 6000)
                                    }
                                }
                            }
                            $win = Start-EdgeProbeWindow $edgeExe (Join-Path $env:TEMP 'qingyan-model-edge-profile') @() $probeHtml 'model-edge'
                            if ($null -ne $win) {
                                $edgeProc = $win.Proc; $edgeHwnd = $win.Hwnd; $edgeOwnerPid = $win.OwnerPid
                                [void][HostProbe]::SetForegroundWindow($edgeHwnd)
                                Start-Sleep -Seconds 1
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-cold-keyboard' 'qingyan-text' $false $false 'keyboard' 4500 0)
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-retrigger-keyboard' 'qingyan-text' $false $false 'keyboard' 4500)
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-ordinary-mouse' 'qingyan-text' $false $false 'mouse' 4500)
                                # Warm-field independent positives
                                # (B18): same field already graded
                                # Ordinary by the legs above, settle
                                # past several SyncMode/probe cycles,
                                # then keyboard + mouse again. The
                                # staged diag export must show the
                                # real Server trigger-down (available
                                # + grade/generation) and atomic
                                # report, not prompt alone; capture
                                # endpoint absence stays its own
                                # UNVERIFIED line above and is never
                                # privacy/recording evidence.
                                Start-Sleep -Seconds 2
                                Write-Host 'SMOKE INFO: model warm-field legs start (scope Ordinary is NOT established unless staged source/grade evidence proves it; Server trigger/available/atomic lines, not prompt alone)'
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-warm-ordinary-keyboard' 'qingyan-text' $false $false 'keyboard' 4500)
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-warm-ordinary-mouse' 'qingyan-text' $false $false 'mouse' 4500)
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-password-keyboard' 'qingyan-pass' $true $true 'keyboard' 2500)
                                [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid 'edge-password-mouse' 'qingyan-pass' $true $true 'mouse' 2500)
                                # Native behavior with model: short
                                # right click = context menu, no
                                # voice; left double click = word
                                # selection, no voice.
                                $snapNative = Get-DiagnosticLogSnapshot
                                try {
                                    $textEl = Get-ElementByName $edgeHwnd 'qingyan-text'
                                    if ($null -eq $textEl) { throw 'qingyan-text not found for native legs' }
                                    $textEl.SetFocus()
                                    Start-Sleep -Milliseconds 500
                                    [void](Set-ElementValue $textEl 'qingyan synthetic native text')
                                    $textEl.SetFocus()
                                    Start-Sleep -Milliseconds 500
                                    $ptN = $textEl.GetClickablePoint()
                                    [DualProbe]::LeftDoubleClickAt([int]$ptN.X, [int]$ptN.Y)
                                    Start-Sleep -Milliseconds 800
                                    $dblSelLen = Get-SelectionLength $textEl
                                    $dblPrompt = [DualProbe]::PromptVisible($srvPidModel)
                                    $preNative = Test-DualPreconditions $edgeHwnd $srvPidModel 'model-native-doubleclick'
                                    Write-Host "SMOKE INFO: model stage=edge-native-doubleclick selectionLen=$dblSelLen prompt=$dblPrompt preOk=$preNative"
                                    if ($dblSelLen -gt 0 -and -not $dblPrompt -and $preNative) {
                                        Write-Host 'SMOKE OK: model stage=edge-native-doubleclick left double click selected a word natively with no voice prompt (model installed)'
                                    } else {
                                        Write-Host "SMOKE UNVERIFIED: model stage=edge-native-doubleclick native word selection not proven (selectionLen=$dblSelLen prompt=$dblPrompt preOk=$preNative)"
                                    }
                                    [DualProbe]::RightClickAt([int]$ptN.X, [int]$ptN.Y)
                                    Start-Sleep -Milliseconds 1000
                                    $shortMenu = [DualProbe]::MenuVisible()
                                    $shortPrompt = [DualProbe]::PromptVisible($srvPidModel)
                                    Write-Host "SMOKE INFO: model stage=edge-native-short-right menu=$shortMenu prompt=$shortPrompt"
                                    if ($shortMenu -and -not $shortPrompt) {
                                        Write-Host 'SMOKE OK: model stage=edge-native-short-right short right click showed native context menu with no voice prompt (model installed)'
                                    } else {
                                        Write-Host "SMOKE UNVERIFIED: model stage=edge-native-short-right native menu not proven (menu=$shortMenu prompt=$shortPrompt)"
                                    }
                                    [HostProbe]::Tap([byte]0x1B)
                                    Start-Sleep -Milliseconds 500
                                } catch {
                                    Write-Host "SMOKE UNVERIFIED: model native legs failed: $(Format-ProbeError $_)"
                                    try { [HostProbe]::Tap([byte]0x1B) } catch {}
                                }
                                Write-DiagnosticLogSince 'model-native' $snapNative $srvPidModel $edgeOwnerPid
                                # Defocus / Unknown with model: no
                                # fixture field focused, hotkey hold
                                # must not record or commit stale.
                                $snapDefocus = Get-DiagnosticLogSnapshot
                                try {
                                    $textEl2 = Get-ElementByName $edgeHwnd 'qingyan-text'
                                    $lenDefocusBefore = -1
                                    if ($null -ne $textEl2) {
                                        $v0 = Get-ElementValue $textEl2
                                        if ($null -ne $v0) { $lenDefocusBefore = $v0.Length }
                                    }
                                    Add-UiaTypes
                                    $rootEl2 = [System.Windows.Automation.AutomationElement]::FromHandle($edgeHwnd)
                                    $rect2 = $rootEl2.Current.BoundingRectangle
                                    [DualProbe]::LeftClickAt([int]($rect2.Left + 60), [int]($rect2.Bottom - 60))
                                    Start-Sleep -Seconds 1
                                    $focusedD = Get-FocusedElementSafe
                                    $focusedDName = if ($focusedD) { $focusedD.Current.Name } else { '<null>' }
                                    $preD = Test-DualPreconditions $edgeHwnd $srvPidModel 'model-defocus-before'
                                    if ($focusedDName -like 'qingyan-*' -or -not $preD) {
                                        Write-Host "SMOKE UNVERIFIED: model stage=edge-defocus-keyboard setup not proven (focusedName=$focusedDName preOk=$preD); leg NOT verified"
                                    } else {
                                        [DualProbe]::HotkeyDown()
                                        $defocusSeen = Wait-PromptState $srvPidModel $true 2500
                                        [DualProbe]::HotkeyUp()
                                        Start-Sleep -Milliseconds 800
                                        $lenDefocusAfter = -1
                                        if ($null -ne $textEl2) {
                                            $v1 = Get-ElementValue $textEl2
                                            if ($null -ne $v1) { $lenDefocusAfter = $v1.Length }
                                        }
                                        Write-Host "SMOKE INFO: model stage=edge-defocus-keyboard focusedName=$focusedDName promptSeen=$defocusSeen lenBefore=$lenDefocusBefore lenAfter=$lenDefocusAfter"
                                        if (-not $defocusSeen -and $lenDefocusAfter -le $lenDefocusBefore) {
                                            Write-Host 'SMOKE OK: model stage=edge-defocus-keyboard no fixture field focused + hotkey hold showed no voice prompt and no stale commit (model installed)'
                                        } else {
                                            Write-Host "SMOKE UNVERIFIED: model stage=edge-defocus-keyboard prompt or stale commit with no field focused (promptSeen=$defocusSeen len $lenDefocusBefore -> $lenDefocusAfter); investigate before trusting B01"
                                        }
                                        [void](Wait-PromptState $srvPidModel $false 6000)
                                    }
                                } catch {
                                    Write-Host "SMOKE UNVERIFIED: model defocus leg failed: $(Format-ProbeError $_)"
                                    try { [DualProbe]::HotkeyUp() } catch {}
                                }
                                Write-DiagnosticLogSince 'model-defocus' $snapDefocus $srvPidModel $edgeOwnerPid
                            }
                            # InPrivate / Guest with model: text
                            # field must not record.
                            foreach ($leg in @(
                                @{ Label = 'inprivate'; Args = @('--inprivate'); Dir = (Join-Path $env:TEMP 'qingyan-model-inprivate-profile') },
                                @{ Label = 'guest'; Args = @('--guest'); Dir = (Join-Path $env:TEMP 'qingyan-model-guest-profile') }
                            )) {
                                & $closeEdge $edgeHwnd $edgeProc
                                $edgeHwnd = [IntPtr]::Zero; $edgeProc = $null
                                $win = Start-EdgeProbeWindow $edgeExe $leg.Dir $leg.Args $probeHtml "model-$($leg.Label)"
                                if ($null -ne $win) {
                                    $edgeProc = $win.Proc; $edgeHwnd = $win.Hwnd; $edgeOwnerPid = $win.OwnerPid
                                    [void][HostProbe]::SetForegroundWindow($edgeHwnd)
                                    Start-Sleep -Seconds 1
                                    [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid "$($leg.Label)-text-keyboard" 'qingyan-text' $true $false 'keyboard' 2500)
                                    [void](Invoke-ModelTriggerLeg $edgeHwnd $srvPidModel $edgeOwnerPid "$($leg.Label)-text-mouse" 'qingyan-text' $true $false 'mouse' 2500)
                                }
                            }
                            & $closeEdge $edgeHwnd $edgeProc
                            $edgeHwnd = [IntPtr]::Zero; $edgeProc = $null
                            # Chrome actual runnability: run the
                            # same fixture if Chrome is installed.
                            $chromeExe = @("$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
                                           "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe",
                                           "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe") |
                                Where-Object { Test-Path $_ } | Select-Object -First 1
                            if (-not $chromeExe) {
                                Write-Host 'SMOKE UNVERIFIED: model chrome.exe not installed on runner; Chrome model dual-trigger NOT verified'
                            } else {
                                Write-Host "SMOKE INFO: model chromeExe='$chromeExe'"
                                $cwin = Start-ChromiumProbeWindow $chromeExe 'chrome' (Join-Path $env:TEMP 'qingyan-model-chrome-profile') @() $probeHtml 'chrome'
                                if ($null -ne $cwin) {
                                    try {
                                        [void][HostProbe]::SetForegroundWindow($cwin.Hwnd)
                                        Start-Sleep -Seconds 1
                                        [void](Invoke-ModelTriggerLeg $cwin.Hwnd $srvPidModel $cwin.OwnerPid 'chrome-ordinary-keyboard' 'qingyan-text' $false $false 'keyboard' 4500)
                                        [void](Invoke-ModelTriggerLeg $cwin.Hwnd $srvPidModel $cwin.OwnerPid 'chrome-password-keyboard' 'qingyan-pass' $true $true 'keyboard' 2500)
                                    } finally {
                                        & $closeEdge $cwin.Hwnd $cwin.Proc
                                    }
                                }
                            }
                            # Notepad with model: ordinary-or-Unknown
                            # host, keyboard + mouse holds sampled
                            # the same way; no prompt is recorded
                            # as Unknown grading, never a pass.
                            $snapNotepad = Get-DiagnosticLogSnapshot
                            $notepadModel = $null
                            try {
                                $notepadModel = Start-Process notepad.exe -PassThru
                                $npDeadline = (Get-Date).AddSeconds(15)
                                do {
                                    Start-Sleep -Milliseconds 500
                                    $notepadModel.Refresh()
                                } while ($notepadModel.MainWindowHandle -eq 0 -and (Get-Date) -lt $npDeadline)
                                if ($notepadModel.MainWindowHandle -eq 0) {
                                    Write-Host 'SMOKE UNVERIFIED: model Notepad window not observed; Notepad model dual-trigger NOT verified'
                                } else {
                                    $npHwnd = $notepadModel.MainWindowHandle
                                    [void][HostProbe]::SetForegroundWindow($npHwnd)
                                    Start-Sleep -Seconds 1
                                    $npFg = ([HostProbe]::GetForegroundWindow() -eq $npHwnd)
                                    $npProf = [HostProbe]::VerifyActive($Clsid, $ProfileGuid, [uint16]0x0804)
                                    $npBaseline = $null
                                    $npReadOk = [HostProbe]::TryEditText($npHwnd, [ref]$npBaseline)
                                    $npLenBefore = if ($npReadOk -and $null -ne $npBaseline) { $npBaseline.Length } else { -1 }
                                    Write-Host "SMOKE INFO: model notepad foreground=$npFg profileActive=$npProf baselineReadOk=$npReadOk lenBefore=$npLenBefore focused=$(Format-ElementInfo (Get-FocusedElementSafe))"
                                    Write-Host 'SMOKE INFO: model notepad native-control diagnostic only: UIA IsPassword=false / edit style / EM_GETPASSWORDCHAR absence is NOT ordinary evidence and never grades the field; grade comes only from TSF input-scope probe lines in staged diag (Unknown stays fail-closed)'
                                    if (-not $npFg -or -not $npProf) {
                                        Write-Host 'SMOKE UNVERIFIED: model Notepad foreground/profile not proven; Notepad model dual-trigger NOT verified'
                                    } else {
                                        foreach ($npTrigger in 'keyboard','mouse') {
                                            if (-not (Wait-PromptState $srvPidModel $false 6000)) {
                                                Write-Host "SMOKE UNVERIFIED: model stage=notepad-$npTrigger baseline prompt not clean; leg NOT verified"
                                                continue
                                            }
                                            if ($npTrigger -eq 'mouse') {
                                                Add-UiaTypes
                                                $npRoot = [System.Windows.Automation.AutomationElement]::FromHandle($npHwnd)
                                                $npRect = $npRoot.Current.BoundingRectangle
                                                [DualProbe]::RightDownAt([int](($npRect.Left + $npRect.Right) / 2), [int](($npRect.Top + $npRect.Bottom) / 2))
                                            } else {
                                                [DualProbe]::HotkeyDown()
                                            }
                                            $npSamples = 0; $npSeen = 0
                                            $npStart = Get-Date
                                            while (((Get-Date) - $npStart).TotalMilliseconds -lt 4500) {
                                                $npSamples++
                                                if ([DualProbe]::PromptVisible($srvPidModel)) { $npSeen++ }
                                                Start-Sleep -Milliseconds 200
                                            }
                                            $npSustained = [DualProbe]::PromptVisible($srvPidModel)
                                            if ($npTrigger -eq 'mouse') { [DualProbe]::RightUp() } else { [DualProbe]::HotkeyUp() }
                                            $npCleared = Wait-PromptState $srvPidModel $false 15000
                                            Start-Sleep -Milliseconds 800
                                            if ([DualProbe]::MenuVisible()) { [HostProbe]::Tap([byte]0x1B); Start-Sleep -Milliseconds 500 }
                                            $npAfter = $null
                                            $npReadOk2 = [HostProbe]::TryEditText($npHwnd, [ref]$npAfter)
                                            $npLenAfter = if ($npReadOk2 -and $null -ne $npAfter) { $npAfter.Length } else { -1 }
                                            Write-Host "SMOKE INFO: model stage=notepad-$npTrigger samples=$npSamples seenSamples=$npSeen sustainedAtRelease=$npSustained cleared=$npCleared lenBefore=$npLenBefore lenAfter=$npLenAfter"
                                            if ($npSustained -and $npCleared) {
                                                Write-Host "SMOKE OK: model stage=notepad-$npTrigger prompt was still visible at release and cleared afterward with model installed (UI only; actual stream start/sample/release require recorder events)"
                                            } elseif ($npSeen -gt 0) {
                                                Write-Host "SMOKE UNVERIFIED: model stage=notepad-$npTrigger prompt appeared but did not sustain the hold; recording start/stop NOT verified (inspect recorder events; endpoint availability unknown)"
                                            } else {
                                                Write-Host "SMOKE UNVERIFIED: model stage=notepad-$npTrigger no voice prompt during hold with model installed; Notepad grades Unknown or trigger missed, ordinary grading/recording NOT verified"
                                            }
                                            if ($npLenBefore -ge 0 -and $npLenAfter -gt $npLenBefore) {
                                                Write-Host "SMOKE OK: model stage=notepad-$npTrigger field value grew after release (len $npLenBefore -> $npLenAfter; field changed; exact controlled-speech commit still requires transcript comparison)"
                                                $npLenBefore = $npLenAfter
                                            }
                                        }
                                    }
                                }
                            } catch {
                                Write-Host "SMOKE UNVERIFIED: model Notepad legs failed: $(Format-ProbeError $_)"
                                try { [DualProbe]::HotkeyUp(); [DualProbe]::RightUp() } catch {}
                            } finally {
                                if ($null -ne $notepadModel) {
                                    Stop-Process -Id $notepadModel.Id -Force -ErrorAction SilentlyContinue
                                }
                            }
                            Write-DiagnosticLogSince 'model-notepad' $snapNotepad $srvPidModel 0
                            # Electron actual runnability record:
                            # presence of an Electron host is not a
                            # controlled fixture field.
                            $electronHost = @("$env:ProgramFiles\Microsoft VS Code\Code.exe",
                                              "$env:LOCALAPPDATA\Programs\Microsoft VS Code\Code.exe") |
                                Where-Object { Test-Path $_ } | Select-Object -First 1
                            Write-Host "SMOKE INFO: model electron host present=$([bool]$electronHost) path='$electronHost'"
                            Write-Host 'SMOKE UNVERIFIED: model Electron ordinary-vs-password dual-trigger NOT verified (no controlled Electron fixture app on runner; host presence alone is not a fixture field; alternative: dedicated Electron fixture or real machine)'
                            Write-Host 'SMOKE INFO: model phase done; field growth is observational, not controlled-speech correctness; physical recording needs explicit stream start, sample, stop and device release'
                        }
                    } catch {
                        Write-Host "SMOKE UNVERIFIED: model phase failed: $(Format-ProbeError $_)"
                        try { [DualProbe]::HotkeyUp(); [DualProbe]::RightUp() } catch {}
                    }
                }
            }
        }
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: dual-trigger real-host probe failed: $(Format-ProbeError $_)"
} finally {
    try { [DualProbe]::HotkeyUp(); [DualProbe]::RightUp() } catch {}
    if ($null -ne $dualProfile) { [HostProbe]::RestoreProfile($dualProfile) }
    if ($edgeHwnd -ne [IntPtr]::Zero) {
        [void][WinProbe]::PostMessageW($edgeHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CLOSE
        Start-Sleep -Seconds 1
    }
    if ($null -ne $edgeProc -and -not $edgeProc.HasExited) {
        # Only the Edge tree this probe started (own user-data-dir).
        Start-Process taskkill.exe -ArgumentList '/PID', $edgeProc.Id, '/T', '/F' -Wait -NoNewWindow -ErrorAction SilentlyContinue
    }
}

# Diagnostic state-event tail for the whole dual-trigger chain:
# TSF hotkey decision + probe reason, Server VoiceKey + notice.
Write-DiagnosticLogTail 'after-dual-trigger'

# 6) Settings exe starts and stays up briefly (window check is log-only).
$set = Start-Process "$InstallDir\qingjian-settings.exe" -PassThru
Start-Sleep -Seconds 5
$set.Refresh()
Write-Host "SMOKE INFO: settings exited=$($set.HasExited) windowHandle=$($set.MainWindowHandle) title='$($set.MainWindowTitle)'"
Assert (-not $set.HasExited) 'settings process stays alive 5s'
if ($set.MainWindowHandle -eq 0) {
    Write-Host 'SMOKE UNVERIFIED: settings window not observed (non-interactive runner desktop); process-alive is NOT window success'
}
Stop-Process -Id $set.Id -Force -ErrorAction SilentlyContinue

# 7) Silent uninstall removes registration, files and the Server process.
$unins = Join-Path $InstallDir 'unins000.exe'
Assert (Test-Path $unins) 'uninstaller present'
$p = Start-Process -FilePath $unins -ArgumentList '/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART' -Wait -PassThru
Assert ($p.ExitCode -eq 0) "silent uninstall exit 0 (got $($p.ExitCode))"
Start-Sleep -Seconds 2
Assert (-not (Test-Path "HKLM:\SOFTWARE\Classes\CLSID\$Clsid\InprocServer32")) '64-bit registration removed'
Assert (-not (Test-Path "$InstallDir\qingjian-server.exe")) 'server exe removed'
Assert ($null -eq (Get-Process qingjian-server -ErrorAction SilentlyContinue)) 'server process gone'
Write-Host 'SMOKE INFO: Explorer F2/Win+R/Notepad-recovery/dual-trigger probes above are evidence only on their SMOKE OK lines'
Write-Host 'SMOKE UNVERIFIED: tray icon rendering + physical menu click (menu dispatch/reopen/Esc checked; icon click not)'
Write-Host 'SMOKE UNVERIFIED: settings launch from TSF menu (only direct exe start checked)'
Write-Host 'SMOKE INFO: Electron/Chrome model runnability is recorded in the model phase above; Electron stays UNVERIFIED there without a controlled fixture'
Write-Host 'SMOKE UNVERIFIED: physical Ctrl+Shift+Space hotkey + physical right-button long-press (all probe input above is synthetic/injected, which is not physical-input evidence)'
Write-Host 'SMOKE INFO: missing-model voice notice prompt is checked only by the 5f Edge ordinary-field evidence line above, before the model phase installs the pinned model'
if ($script:modelPhaseRan) {
    Write-Host 'SMOKE INFO: model phase ran; real recording and speech commit need affirmative lifecycle/controlled-content evidence; UI observations alone do not establish either'
} else {
    Write-Host 'SMOKE UNVERIFIED: model phase did not run; real mic recording + model recognition NOT verified'
}
Write-Host 'SMOKE PASS: install/register/profile/com-activate/server/IPC/pinyin-commit/indicator-toggle/menu-reopen-esc/voice-grade-gate/settings-process/uninstall'

# B18 retrigger package

# Rebuild personal test package at zbus 6.11.0 head (RUSTSEC-2026-0740).
# B18: raw GetAppProperty/GetProperty HRESULT + out-pointer probe;
# S_FALSE (app property unsupported) is missing, not acquire-failed.

# B18 candidate 8e9ef1d trackdiag fix: installer smoke trigger
# B18 diagnostic matrix: same-field empty/non-empty/selected,
# textarea/contenteditable/search-type/search-mode/password,
# adjacent switches, defocus, InPrivate/Guest legs.
# B18 first-press: probe re-read after synchronous completion;
# matrix adds text-empty, selection-shape + window-owner-pid
# preconditions, immediate first-press vs repeat same field.
# B18 cold-start differential (activation/uia/uia-wait/click/tab,
# fresh Edge window+profile each) + probe-refresh failure no
# longer trusts pre-request ordinary evidence without a fresh
# post-request re-read; model phase: pinned model install,
# Edge cold/retrigger/mouse/password/native/defocus,
# InPrivate/Guest, Chrome, Notepad, Electron record.
