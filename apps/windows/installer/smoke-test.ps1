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
$opened = Read-Frame $pipe
Assert ($opened -match 'SessionOpened') 'OpenSession round-trip'
Start-Sleep -Seconds 2
Send-Frame $pipe '{"SyncMode":{"session":4242,"editable":true,"grade":"Ordinary","generation":1}}'
$sync = Read-Frame $pipe
Assert ($sync -match 'ModeSync') 'second request after 2s idle'
foreach ($k in @(@(0x4E,'n'), @(0x49,'i'))) {
    Send-Frame $pipe ('{"Key":{"session":4242,"event":{"virtual_key":' + $k[0] +
        ',"character":"' + $k[1] + '","modifiers":{}}}}')
    $res = Read-Frame $pipe
    Assert ($res -match 'KeyResult') "pinyin key '$($k[1])' KeyResult"
    Write-Host "SMOKE INFO: key $($k[1]) reply bytes $($res.Length)"
}
$pipe.Dispose()
Assert ($null -ne (Get-Process qingjian-server -ErrorAction SilentlyContinue)) `
    'server alive after IPC (no voice model on runner, typing unaffected)'

# 6) Settings exe starts and stays up briefly (window check is log-only).
$set = Start-Process "$InstallDir\qingjian-settings.exe" -PassThru
Start-Sleep -Seconds 5
$set.Refresh()
Write-Host "SMOKE INFO: settings exited=$($set.HasExited) windowHandle=$($set.MainWindowHandle) title='$($set.MainWindowTitle)'"
Assert (-not $set.HasExited) 'settings process stays alive 5s'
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
Write-Host 'SMOKE PASS: install/register/server/IPC/pinyin/settings/uninstall'
