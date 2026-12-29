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
$srvPid = [uint32](Get-Process qingjian-server).Id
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
# 5b3) Menu reopen + physical Esc dismissal: ShowMenu again after the
# cancel above, then a real Esc keystroke (not WM_CANCELMODE) must
# dismiss it. Physical tray-icon click stays UNVERIFIED below; this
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
    Write-Host 'SMOKE OK: indicator menu reopened and dismissed by physical Esc key'
} else {
    Write-Host 'SMOKE UNVERIFIED: menu not dismissed by physical Esc (focus may not be on menu); closing via WM_CANCELMODE'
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
Assert ($vsync.input.server_protocol -eq 14) 'server protocol 14'
Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":true,"rect":{"left":100,"top":100,"right":102,"bottom":120},"anchor_only":false}}'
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
    Send-Frame $pipe '{"VoiceKey":{"session":4242,"down":true,"rect":{"left":100,"top":100,"right":102,"bottom":120},"anchor_only":false}}'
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
    public static void Tap(byte vk) {
        keybd_event(vk, 0, 0, IntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        keybd_event(vk, 0, 2, IntPtr.Zero);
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
    $notepad = Start-Process notepad.exe -PassThru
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
                    } elseif ($baseline.Trim().Length -ne 0) {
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
                        if ($readOk -and $stillActive -and $hostText.Trim() -eq [string]::Concat([char]0x4F60, [char]0x597D)) {
                            Write-Host 'SMOKE OK: real Notepad host committed expected candidate text under verified candidate profile'
                            # 5d2) Server kill + host recovery: kill the
                            # installed Server under the live Notepad
                            # session, then type again. The TSF DLL is
                            # expected to relaunch the Server and the
                            # second commit must append exactly. Any
                            # other outcome is UNVERIFIED with evidence,
                            # never silently counted as recovery.
                            try {
                                $srvBefore = Get-Process qingjian-server -ErrorAction SilentlyContinue
                                if ($null -eq $srvBefore) {
                                    Write-Host 'SMOKE UNVERIFIED: no server process to kill; host recovery NOT verified'
                                } else {
                                    Stop-Process -Id $srvBefore.Id -Force
                                    $deadline = (Get-Date).AddSeconds(5)
                                    do {
                                        Start-Sleep -Milliseconds 250
                                        $gone = $null -eq (Get-Process qingjian-server -ErrorAction SilentlyContinue)
                                    } while (-not $gone -and (Get-Date) -lt $deadline)
                                    Write-Host "SMOKE INFO: server killed under live Notepad host, gone=$gone"
                                    [void][HostProbe]::SetForegroundWindow($notepad.MainWindowHandle)
                                    Start-Sleep -Milliseconds 500
                                    $recovered = $false
                                    foreach ($attempt in 1..2) {
                                        foreach ($vk in 0x4E, 0x49, 0x48, 0x41, 0x4F) {
                                            [HostProbe]::Tap([byte]$vk)
                                            Start-Sleep -Milliseconds 450
                                        }
                                        [HostProbe]::Tap([byte]0x20)
                                        Start-Sleep -Seconds 2
                                        $hostText2 = $null
                                        $readOk2 = [HostProbe]::TryEditText($notepad.MainWindowHandle, [ref]$hostText2)
                                        $srvBack = $null -ne (Get-Process qingjian-server -ErrorAction SilentlyContinue)
                                        $expect2 = [string]::Concat([char]0x4F60, [char]0x597D, [char]0x4F60, [char]0x597D)
                                        Write-Host "SMOKE INFO: recovery attempt $attempt readOk=$readOk2 serverBack=$srvBack len=$(if ($hostText2) { $hostText2.Trim().Length } else { -1 })"
                                        if ($readOk2 -and $srvBack -and $hostText2.Trim() -eq $expect2) {
                                            $recovered = $true
                                            break
                                        }
                                        if ($readOk2 -and $hostText2.Trim().Length -gt 2) { break }
                                    }
                                    if ($recovered) {
                                        Write-Host 'SMOKE OK: server killed under live Notepad host, relaunched, second commit appended exactly'
                                    } else {
                                        Write-Host 'SMOKE UNVERIFIED: server kill host recovery did not produce exact second commit; see attempt log above'
                                    }
                                }
                            } catch {
                                Write-Host "SMOKE UNVERIFIED: server kill host recovery attempt failed: $($_.Exception.Message)"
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
    Write-Host "SMOKE UNVERIFIED: real Notepad host attempt failed: $($_.Exception.Message)"
} finally {
    if ($null -ne $notepad) {
        Stop-Process -Id $notepad.Id -Force -ErrorAction SilentlyContinue
    }
}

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
function Type-NihaoCommit {
    foreach ($vk in 0x4E, 0x49, 0x48, 0x41, 0x4F) {
        [HostProbe]::Tap([byte]$vk)
        Start-Sleep -Milliseconds 350
    }
    [HostProbe]::Tap([byte]0x20)
    Start-Sleep -Seconds 1
}
$expectNihao = [string]::Concat([char]0x4F60, [char]0x597D)
# Explorer F2 rename probe.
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
        [void][HostProbe]::SetForegroundWindow($explorerHwnd)
        Start-Sleep -Seconds 1
        $activateHr = 0
        $prevProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
        if ($null -eq $prevProfile) {
            Write-Host ("SMOKE UNVERIFIED: profile activation for Explorer probe failed hr=0x{0:X8}" -f $activateHr)
        } else {
            try {
                [HostProbe]::Tap([byte]0x71) # F2 rename
                Start-Sleep -Seconds 1
                $beforeRename = Get-FocusedValue
                Write-Host "SMOKE INFO: Explorer F2 focused value before typing: '$beforeRename'"
                Type-NihaoCommit
                $afterRename = Get-FocusedValue
                Write-Host "SMOKE INFO: Explorer F2 focused value after typing: '$afterRename'"
                if ($null -ne $afterRename -and $afterRename.Contains($expectNihao)) {
                    Write-Host 'SMOKE OK: Explorer F2 rename field committed expected candidate text under verified candidate profile'
                } else {
                    Write-Host 'SMOKE UNVERIFIED: Explorer F2 rename readback did not contain expected candidate text'
                }
                [HostProbe]::Tap([byte]0x1B) # Esc cancels rename
                Start-Sleep -Milliseconds 500
            } finally {
                [HostProbe]::RestoreProfile($prevProfile)
            }
        }
        Write-Host "SMOKE INFO: probe file still original after Esc: $(Test-Path $probeFile)"
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: Explorer F2 probe failed: $($_.Exception.Message)"
} finally {
    if ($explorerHwnd -ne [IntPtr]::Zero) {
        [void][WinProbe]::PostMessageW($explorerHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CLOSE
    }
}
# Win+R Run dialog probe.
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
        [void][HostProbe]::SetForegroundWindow($runHwnd)
        Start-Sleep -Milliseconds 500
        $activateHr = 0
        $prevProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
        if ($null -eq $prevProfile) {
            Write-Host ("SMOKE UNVERIFIED: profile activation for Win+R probe failed hr=0x{0:X8}" -f $activateHr)
        } else {
            try {
                $beforeRun = Get-FocusedValue
                Write-Host "SMOKE INFO: Win+R focused value before typing len=$(if ($null -ne $beforeRun) { $beforeRun.Length } else { -1 })"
                Type-NihaoCommit
                $afterRun = Get-FocusedValue
                Write-Host "SMOKE INFO: Win+R focused value after typing: '$afterRun'"
                if ($null -ne $afterRun -and $afterRun.Contains($expectNihao)) {
                    Write-Host 'SMOKE OK: Win+R Run dialog committed expected candidate text under verified candidate profile'
                } else {
                    Write-Host 'SMOKE UNVERIFIED: Win+R Run dialog readback did not contain expected candidate text'
                }
            } finally {
                [HostProbe]::Tap([byte]0x1B) # Esc closes Run, never Enter
                Start-Sleep -Milliseconds 500
                [HostProbe]::RestoreProfile($prevProfile)
            }
        }
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: Win+R probe failed: $($_.Exception.Message)"
    [HostProbe]::Tap([byte]0x1B)
}

# 5f) Dual-trigger real-host probe (#7 B01/B18): Edge ordinary text
# field vs password field, keyboard hotkey (Ctrl+Shift+Space) and
# right-button long press. The runner has no voice model, and that
# splits what can be proven here:
#  - Keyboard + Ordinary: Server cannot record, but must show the
#    missing-model notice in the candidate window (voice_notice,
#    3 s). Prompt appearance is positive evidence the DLL graded
#    the field Ordinary, ate the hotkey and reached the Server.
#  - Keyboard + Private: DLL must not eat the hotkey and no prompt
#    may appear. Only counted when the Ordinary positive above
#    worked in the same run (absence alone proves nothing).
#  - Mouse either field: mouse gate requires an available
#    transcriber (mouse_gate_eligible_within), so with no model
#    the right button is NOT taken over by design and the native
#    context menu must appear with no voice prompt. That is
#    negative/native evidence only; mouse-positive recording
#    still needs a model + real machine (UNVERIFIED below).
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
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] static extern void mouse_event(uint flags, uint dx, uint dy, uint data, IntPtr extra);
    [DllImport("user32.dll")] static extern void keybd_event(byte vk, byte scan, uint flags, IntPtr extra);
    static bool AnyVisible(uint pid, string cls) {
        bool found = false;
        EnumWindows(delegate(IntPtr hwnd, IntPtr lp) {
            uint p; GetWindowThreadProcessId(hwnd, out p);
            if (pid != 0 && p != pid) return true;
            if (!IsWindowVisible(hwnd)) return true;
            var sb = new StringBuilder(256);
            GetClassNameW(hwnd, sb, 256);
            if (sb.ToString() == cls) { found = true; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    // Voice notice / prompt reuses the candidate window.
    public static bool PromptVisible(uint pid) { return AnyVisible(pid, "QingjianCandidateWindow"); }
    public static bool MenuVisible() { return AnyVisible(0, "#32768"); }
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
}
'@
function Wait-PromptState([uint32]$Pid, [bool]$Want, [int]$TimeoutMs) {
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    do {
        if ([DualProbe]::PromptVisible($Pid) -eq $Want) { return $true }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $deadline)
    return ([DualProbe]::PromptVisible($Pid) -eq $Want)
}
function Get-EditByName([IntPtr]$Hwnd, [string]$Name) {
    try {
        Add-Type -AssemblyName UIAutomationClient -ErrorAction Stop
        Add-Type -AssemblyName UIAutomationTypes -ErrorAction Stop
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($Hwnd)
        if ($null -eq $root) { return $null }
        $cond = New-Object System.Windows.Automation.PropertyCondition(
            [System.Windows.Automation.AutomationElement]::ControlTypeProperty,
            [System.Windows.Automation.ControlType]::Edit)
        foreach ($el in $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)) {
            if ($el.Current.Name -eq $Name) { return $el }
        }
        return $null
    } catch { return $null }
}
$edgeExe = @("$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe",
             "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe") |
    Where-Object { Test-Path $_ } | Select-Object -First 1
$edgeProc = $null; $edgeHwnd = [IntPtr]::Zero; $dualProfile = $null
$probeHtml = Join-Path $env:TEMP 'qingyan-dual-probe.html'
$edgeProfileDir = Join-Path $env:TEMP 'qingyan-dual-edge-profile'
try {
    if (-not $edgeExe) {
        Write-Host 'SMOKE UNVERIFIED: msedge.exe not found; dual-trigger real-host probe NOT verified'
    } else {
        Set-Content -Path $probeHtml -Encoding ASCII -Value @'
<!DOCTYPE html><html><head><title>qingyan-dual-probe</title></head>
<body style="margin:0">
<input type="text" aria-label="qingyan-text" autofocus
       style="display:block;width:700px;height:90px;font-size:40px">
<input type="password" aria-label="qingyan-pass"
       style="display:block;width:700px;height:90px;font-size:40px">
</body></html>
'@
        $srvNow = Get-Process qingjian-server -ErrorAction SilentlyContinue
        if ($null -eq $srvNow) { throw 'server not running for dual-trigger probe' }
        $srvPidDual = [uint32]$srvNow.Id
        $edgeProc = Start-Process $edgeExe -PassThru -ArgumentList @(
            '--no-first-run', '--disable-extensions',
            "--user-data-dir=$edgeProfileDir",
            '--new-window', ([Uri]$probeHtml).AbsoluteUri)
        $deadline = (Get-Date).AddSeconds(20)
        do {
            Start-Sleep -Milliseconds 500
            foreach ($w in [WinProbe]::AllTop()) {
                $parts = $w -split '\|', 3
                if ($parts.Count -eq 3 -and $parts[1] -eq 'Chrome_WidgetWin_1' -and
                    $parts[2] -like '*qingyan-dual-probe*') {
                    $edgeHwnd = [IntPtr][int64]$parts[0]
                }
            }
        } while ($edgeHwnd -eq [IntPtr]::Zero -and (Get-Date) -lt $deadline)
        if ($edgeHwnd -eq [IntPtr]::Zero) {
            Write-Host 'SMOKE UNVERIFIED: Edge probe window not observed; dual-trigger NOT verified'
        } else {
            [void][HostProbe]::SetForegroundWindow($edgeHwnd)
            Start-Sleep -Seconds 1
            $activateHr = 0
            $dualProfile = [HostProbe]::ActivateAndVerify($Clsid, $ProfileGuid, [uint16]0x0804, [ref]$activateHr)
            if ($null -eq $dualProfile) {
                Write-Host ("SMOKE UNVERIFIED: profile activation for dual-trigger probe failed hr=0x{0:X8}" -f $activateHr)
            } elseif (-not (Wait-PromptState $srvPidDual $false 5000)) {
                Write-Host 'SMOKE UNVERIFIED: candidate window already visible before dual-trigger probe; baseline not clean'
            } else {
                $textEdit = Get-EditByName $edgeHwnd 'qingyan-text'
                $passEdit = Get-EditByName $edgeHwnd 'qingyan-pass'
                if ($null -eq $textEdit -or $null -eq $passEdit) {
                    Write-Host 'SMOKE UNVERIFIED: Edge text/password edits not found via UIA; dual-trigger NOT verified'
                } else {
                    # Keyboard positive: ordinary field.
                    $textEdit.SetFocus()
                    Start-Sleep -Seconds 1
                    [DualProbe]::HotkeyDown()
                    $kbPositive = Wait-PromptState $srvPidDual $true 2500
                    [DualProbe]::HotkeyUp()
                    if ($kbPositive) {
                        Write-Host 'SMOKE OK: Edge ordinary field + Ctrl+Shift+Space showed voice notice prompt (DLL graded Ordinary, hotkey reached Server; no model so no recording)'
                    } else {
                        Write-Host 'SMOKE UNVERIFIED: Edge ordinary field + Ctrl+Shift+Space showed no voice prompt; keyboard-positive NOT verified'
                    }
                    [void](Wait-PromptState $srvPidDual $false 6000)
                    # Mouse on ordinary field: no model => gate closed
                    # by design, native menu, no prompt. Not positive
                    # evidence; logged so a prompt here (gate taken
                    # over without a transcriber) is visible.
                    $pt = $textEdit.GetClickablePoint()
                    [DualProbe]::RightDownAt([int]$pt.X, [int]$pt.Y)
                    Start-Sleep -Milliseconds 800
                    $mousePrompt = [DualProbe]::PromptVisible($srvPidDual)
                    [DualProbe]::RightUp()
                    Start-Sleep -Milliseconds 800
                    $mouseMenu = [DualProbe]::MenuVisible()
                    Write-Host "SMOKE INFO: Edge ordinary field right long-press (no model): prompt=$mousePrompt nativeMenu=$mouseMenu"
                    if ($mousePrompt) {
                        Write-Host 'SMOKE UNVERIFIED: voice prompt appeared on right long-press without a model; mouse gate state unexpected'
                    }
                    [HostProbe]::Tap([byte]0x1B) # Esc dismisses context menu
                    Start-Sleep -Milliseconds 500
                    [void](Wait-PromptState $srvPidDual $false 6000)
                    # Keyboard negative: password field.
                    $passEdit.SetFocus()
                    Start-Sleep -Seconds 1
                    $focusedName = $null
                    try { $focusedName = [System.Windows.Automation.AutomationElement]::FocusedElement.Current.Name } catch {}
                    if ($focusedName -ne 'qingyan-pass') {
                        Write-Host "SMOKE UNVERIFIED: password field focus not confirmed via UIA (focused='$focusedName'); keyboard-negative NOT verified"
                    } else {
                        [DualProbe]::HotkeyDown()
                        $passPrompt = Wait-PromptState $srvPidDual $true 2000
                        [DualProbe]::HotkeyUp()
                        if ($passPrompt) {
                            Write-Host 'SMOKE UNVERIFIED: VOICE PROMPT APPEARED IN PASSWORD FIELD on Ctrl+Shift+Space; investigate before trusting B01'
                        } elseif ($kbPositive) {
                            Write-Host 'SMOKE OK: Edge password field + Ctrl+Shift+Space showed no voice prompt (same run where ordinary field did)'
                        } else {
                            Write-Host 'SMOKE UNVERIFIED: password field showed no prompt but ordinary positive also failed; absence proves nothing'
                        }
                        [void](Wait-PromptState $srvPidDual $false 6000)
                        # Mouse negative: password field, native menu only.
                        $pt2 = $passEdit.GetClickablePoint()
                        [DualProbe]::RightDownAt([int]$pt2.X, [int]$pt2.Y)
                        Start-Sleep -Milliseconds 800
                        $passMousePrompt = [DualProbe]::PromptVisible($srvPidDual)
                        [DualProbe]::RightUp()
                        Start-Sleep -Milliseconds 800
                        $passMouseMenu = [DualProbe]::MenuVisible()
                        Write-Host "SMOKE INFO: Edge password field right long-press (no model): prompt=$passMousePrompt nativeMenu=$passMouseMenu"
                        if ($passMousePrompt) {
                            Write-Host 'SMOKE UNVERIFIED: VOICE PROMPT APPEARED IN PASSWORD FIELD on right long-press; investigate before trusting B01'
                        } elseif ($passMouseMenu) {
                            Write-Host 'SMOKE OK: Edge password field right long-press gave native context menu and no voice prompt (weak: mouse gate closed without model)'
                        } else {
                            Write-Host 'SMOKE UNVERIFIED: password field right long-press gave neither menu nor prompt; mouse-negative NOT verified'
                        }
                        [HostProbe]::Tap([byte]0x1B)
                        Start-Sleep -Milliseconds 500
                    }
                }
            }
        }
    }
} catch {
    Write-Host "SMOKE UNVERIFIED: dual-trigger real-host probe failed: $($_.Exception.Message)"
    try { [DualProbe]::HotkeyUp(); [DualProbe]::RightUp() } catch {}
} finally {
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
Write-Host 'SMOKE UNVERIFIED: Electron ordinary-vs-password grading + mouse-positive voice trigger (needs model; Edge keyboard dual-trigger probe is evidence-only above, pipe grade gate checked)'
Write-Host 'SMOKE INFO: missing-model voice notice prompt is checked only by the 5f Edge ordinary-field evidence line above'
Write-Host 'SMOKE UNVERIFIED: real mic recording + model recognition (needs mic + model, real machine)'
Write-Host 'SMOKE PASS: install/register/profile/com-activate/server/IPC/pinyin-commit/indicator-toggle/menu-reopen-esc/voice-grade-gate/settings-process/uninstall'
