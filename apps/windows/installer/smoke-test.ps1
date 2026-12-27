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
    The runner has no offline voice model: typing must still work and the
    Server must stay alive; that is the missing-model regression check.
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
Send-Frame $pipe '{"OpenSession":{"session":4242,"app":"smoke.exe","protocol":14}}'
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
$pipe.Dispose()
Assert ($null -ne (Get-Process qingjian-server -ErrorAction SilentlyContinue)) `
    'server alive after IPC (no voice model on runner, typing unaffected)'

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
Write-Host 'SMOKE UNVERIFIED: installed TSF DLL typing inside Notepad (needs interactive desktop + IME activation)'
Write-Host 'SMOKE UNVERIFIED: settings launch from TSF menu (only direct exe start checked)'
Write-Host 'SMOKE UNVERIFIED: missing-model voice feedback UI (no mic/model on runner; only typing-unaffected checked)'
Write-Host 'SMOKE PASS: install/register/server/IPC/pinyin-preedit-candidates-commit/settings-process/uninstall'
