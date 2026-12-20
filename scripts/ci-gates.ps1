# M5 门槛：一次跑完测试、内存预算、导出一致性与可选吞吐基准。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\ci-gates.ps1 [-Perf]
param(
  [switch]$Perf,
  [string]$Root = "target\release"
)

$ErrorActionPreference = "Stop"
$MinGwBin = "D:\tools\mingw\mingw64\bin"
$RustBin = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin"
if ((Test-Path $MinGwBin) -and (Test-Path $RustBin)) {
  $env:PATH = "$MinGwBin;$RustBin;" + $env:PATH
}

function Step($name) { Write-Host "`n=== $name ===" -ForegroundColor Cyan }
function Test-Exited($proc) {
  try { $proc.Refresh(); return $proc.HasExited } catch { return $true }
}

Step "1/4 全量测试"
cargo test --offline --workspace
if ($LASTEXITCODE -ne 0) { throw "测试失败" }

Step "2/4 内存预算（托盘 / 开窗）"
$ProjectRoot = Split-Path -Parent $PSScriptRoot
$Root = (Resolve-Path $Root).Path
$exe = Join-Path $Root "itm-workbench-dev.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe，先跑 cargo build --release -p itm-ui" }
# 在 target/test-tmp 的隔离副本里运行，避免读写 dist 里的真实数据。
$runDir = Join-Path $ProjectRoot "target\test-tmp\ci-gates-run"
if (Test-Path $runDir) { Remove-Item -Recurse -Force $runDir }
New-Item -ItemType Directory -Path $runDir -Force | Out-Null
$runExe = Join-Path $runDir "itm-workbench-dev.exe"
Copy-Item $exe $runExe
$importDir = Join-Path $runDir "data\import"
$realImport = Join-Path $ProjectRoot "dist\data\import"
if (Test-Path $realImport) {
  Copy-Item -Recurse $realImport $importDir
} else {
  New-Item -ItemType Directory -Path $importDir -Force | Out-Null
}
$tray = Start-Process -FilePath $runExe -ArgumentList "--tray", "--data", "`"$importDir`"" -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 300
$trayPeak = 0
$trayWs = 0
$trayPrivate = 0
$trayThreads = 0
# 从启动到 6 秒内每 100ms 采样一次，取峰值；否则程序主动回收工作集后红线形同虚设。
for ($i = 0; $i -lt 60; $i++) {
  $tray.Refresh()
  if (Test-Exited $tray) { break }
  $ws = $tray.WorkingSet64 / 1MB
  $peak = $tray.PeakWorkingSet64 / 1MB
  if ($peak -gt $trayPeak) { $trayPeak = $peak }
  if ($ws -gt $trayWs) { $trayWs = $ws }
  if ($tray.PrivateMemorySize64 / 1MB -gt $trayPrivate) { $trayPrivate = [math]::Round($tray.PrivateMemorySize64 / 1MB, 1) }
  $trayThreads = [math]::Max($trayThreads, $tray.Threads.Count)
  Start-Sleep -Milliseconds 100
}
$trayPeak = [math]::Round($trayPeak, 1)
$trayWs = [math]::Round($trayWs, 1)
Write-Host "托盘：WS 峰值 $trayWs MB / PeakWorkingSet $trayPeak MB / 私有 $trayPrivate MB / 线程 $trayThreads"
if ($trayPeak -gt 25) { $tray | Stop-Process -Force; throw "托盘内存峰值超预算：$trayPeak MB > 25 MB" }
$tray | Stop-Process -Force

$win = Start-Process -FilePath $runExe -ArgumentList "--offscreen", "--data", "`"$importDir`"" -PassThru
Start-Sleep -Milliseconds 300
$winPeak = 0
$winWs = 0
$winPrivate = 0
$winThreads = 0
for ($i = 0; $i -lt 60; $i++) {
  $win.Refresh()
  if (Test-Exited $win) { break }
  $ws = $win.WorkingSet64 / 1MB
  $peak = $win.PeakWorkingSet64 / 1MB
  if ($peak -gt $winPeak) { $winPeak = $peak }
  if ($ws -gt $winWs) { $winWs = $ws }
  if ($win.PrivateMemorySize64 / 1MB -gt $winPrivate) { $winPrivate = [math]::Round($win.PrivateMemorySize64 / 1MB, 1) }
  $winThreads = [math]::Max($winThreads, $win.Threads.Count)
  Start-Sleep -Milliseconds 100
}
$winPeak = [math]::Round($winPeak, 1)
$winWs = [math]::Round($winWs, 1)
Write-Host "开窗：WS 峰值 $winWs MB / PeakWorkingSet $winPeak MB / 私有 $winPrivate MB / 线程 $winThreads"
if ($winPeak -gt 70) { $win | Stop-Process -Force; throw "开窗内存峰值超预算：$winPeak MB > 70 MB" }
$win | Stop-Process -Force

Step "3/4 导出字节一致（golden）"
cargo test --offline -p itm-docs
if ($LASTEXITCODE -ne 0) { throw "导出 golden 测试失败" }

if ($Perf) {
  Step "4/4 624 MB 首传基准（release）"
  cargo test --release --offline -p itm-sync --test blob_sync -- --ignored --nocapture
  if ($LASTEXITCODE -ne 0) { throw "624MB 吞吐未达标" }
} else {
  Write-Host "`n4/4 跳过 624 MB 基准（加 -Perf 运行）"
}

Write-Host "`n全部门槛通过" -ForegroundColor Green
