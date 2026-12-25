# 轻言 Windows 自动化验收一键入口（第一阶段）。
# 跑 Windows 必需项：fmt / clippy / test（Server、TSF DLL、Settings、platform），
# 输出机器可读 JSON 报告（report-schema.json）。GUI/宿主级用例没有交互会话时
# 标 SKIP，不假报。只用仓库代码与受控 fixture，不采集真实输入/密钥/录音。
param(
    [string]$ReportPath = "acceptance-report.json"
)

$ErrorActionPreference = "Continue"
$repoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Push-Location $repoRoot

$cases = @()
function Invoke-Case {
    param([string]$Id, [scriptblock]$Body)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $status = "PASS"
    $errorText = $null
    try {
        & $Body
        if ($LASTEXITCODE -ne 0) {
            $status = "FAIL"
            $errorText = "exit code $LASTEXITCODE"
        }
    } catch {
        $status = "FAIL"
        $errorText = $_.Exception.Message
    }
    $sw.Stop()
    $case = [ordered]@{
        id          = $Id
        status      = $status
        duration_ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
    }
    if ($errorText) { $case.error = $errorText }
    $script:cases += $case
    Write-Host "[$status] $Id ($($case.duration_ms) ms)"
}

$env:QINGJIAN_UIACCESS = "0"
$windowsPkgs = @(
    "-p", "qingjian-platform",
    "-p", "qingjian-windows-server",
    "-p", "qingjian-windows-tsf",
    "-p", "qingjian-windows-settings",
    "-p", "qingjian-settings",
    "-p", "qingjian-clipboard-app"
)

Invoke-Case "FMT" { cargo fmt --all --check }
Invoke-Case "CLIPPY-WINDOWS" { cargo clippy @windowsPkgs --all-targets --locked -- -D warnings }
Invoke-Case "TEST-WINDOWS" { cargo test @windowsPkgs --locked }
Invoke-Case "CLIPPY-TSF-32BIT" {
    cargo clippy -p qingjian-windows-tsf --target i686-pc-windows-msvc --locked -- -D warnings
}

# GUI/宿主级用例（HOST-1/HOST-2）需要专用测试宿主与交互会话，第一阶段未落地。
foreach ($id in @("HOST-1", "HOST-2")) {
    $cases += [ordered]@{
        id          = $id
        status      = "SKIP"
        duration_ms = 0
        note        = "not implemented in stage 1; requires interactive GUI session"
    }
    Write-Host "[SKIP] $id"
}

$gitSha = ""
try { $gitSha = (git rev-parse HEAD).Trim() } catch { $gitSha = "unknown" }
$report = [ordered]@{
    schema_version = 1
    generated_at   = (Get-Date).ToUniversalTime().ToString("o")
    git_sha        = $gitSha
    environment    = [ordered]@{
        os                  = [System.Environment]::OSVersion.VersionString
        arch                = $env:PROCESSOR_ARCHITECTURE
        interactive_session = [System.Environment]::UserInteractive
        rustc               = (rustc --version)
        cargo               = (cargo --version)
    }
    cases          = $cases
}
$report | ConvertTo-Json -Depth 6 | Set-Content -Encoding utf8 $ReportPath
Write-Host "report: $ReportPath"
Pop-Location

if ($cases | Where-Object { $_.status -eq "FAIL" }) { exit 1 }
exit 0
