# M5 门槛：一次跑完测试、内存预算、导出一致性与可选吞吐基准。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\ci-gates.ps1 [-Perf]
param(
  [switch]$Perf,
  [string]$Root = "target\release"
)

# 无论成功失败，结束时自动回收编译缓存旧哈希与测试残留（失败也不留堆积垃圾）
try {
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
$exe = Join-Path $Root "itm-workben.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe，先跑 cargo build --release -p itm-webui" }
# 在 target/test-tmp 的隔离副本里运行，避免读写 dist 里的真实数据。
$runDir = Join-Path $ProjectRoot "target\test-tmp\ci-gates-run"
if (Test-Path $runDir) { Remove-Item -Recurse -Force $runDir }
New-Item -ItemType Directory -Path $runDir -Force | Out-Null
$runExe = Join-Path $runDir "itm-workben.exe"
Copy-Item $exe $runExe
Copy-Item (Join-Path $ProjectRoot "crates\itm-webui\assets\WebView2Loader.dll") (Join-Path $runDir "WebView2Loader.dll")
$dataRoot = Join-Path $runDir "data"
$importDir = Join-Path $dataRoot "import"
# 用 dev_gc.py 永久保护的只读测试基线，不依赖易变的 dist 目录；缺基线直接报错，绝不静默用空库测内存预算。
$realImport = Join-Path $ProjectRoot ".runtime\webui-test-data\import"
if (-not (Test-Path (Join-Path $realImport "entities.ndjson"))) {
  throw "找不到受保护的测试基线 $realImport（缺少 entities.ndjson），拒绝用空库运行内存预算门槛"
}
New-Item -ItemType Directory -Path $importDir -Force | Out-Null
# 注意：先建目标目录后 Copy-Item -Recurse 整个源目录会多套一层 import\import，导致程序读不到基线而跑空库；
# 这里直接拷贝源目录内容并复核 entities.ndjson 就位。
Copy-Item (Join-Path $realImport '*') $importDir -Recurse -Force
if (-not (Test-Path (Join-Path $importDir "entities.ndjson"))) {
  throw "基线拷贝校验失败：$importDir 下未找到 entities.ndjson（禁止嵌套目录导致空库过门槛）"
}
# 现行界面是 itm-webui：数据目录走环境变量，离屏 + 托盘测试钩子，绝不把窗口弹到用户屏幕。
$env:ITM_DATA_DIR = $dataRoot
$env:ITM_OFFSCREEN = "1"
$env:ITM_TEST_TRAY = "1"
$env:ITM_TRACE_OUT = Join-Path $runDir "trace.txt"
# 门槛测试绝不向真实局域网广播/自动配对，避免打扰正在使用的两台电脑。
$env:ITM_NO_AUTODISCOVER = "1"

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Win32Gate {
  [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
}
"@

function Sample($proc, $seconds) {
  $peak = 0; $ws = 0; $private = 0; $threads = 0
  for ($i = 0; $i -lt ($seconds * 10); $i++) {
    $proc.Refresh()
    if (Test-Exited $proc) { break }
    $currentWs = $proc.WorkingSet64 / 1MB
    $currentPeak = $proc.PeakWorkingSet64 / 1MB
    if ($currentPeak -gt $peak) { $peak = $currentPeak }
    if ($currentWs -gt $ws) { $ws = $currentWs }
    if ($proc.PrivateMemorySize64 / 1MB -gt $private) { $private = [math]::Round($proc.PrivateMemorySize64 / 1MB, 1) }
    $threads = [math]::Max($threads, $proc.Threads.Count)
    Start-Sleep -Milliseconds 100
  }
  return @{ peak = [math]::Round($peak, 1); ws = [math]::Round($ws, 1); private = $private; threads = $threads }
}

# 托盘态：先关窗释放 WebView2，再取稳定工作集（PeakWorkingSet 含开窗阶段峰值，不适合衡量常驻）。
$tray = Start-Process -FilePath $runExe -ArgumentList "--offscreen" -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 1200
$hwnd = $tray.MainWindowHandle
if ($hwnd -ne [IntPtr]::Zero) {
  # 必须同步发送 WM_CLOSE；异步 PostMessage 不会触发 tao 的 CloseRequested。
  [void][Win32Gate]::SendMessageW($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
}
Start-Sleep -Milliseconds 800
$t = Sample $tray 6
Write-Host "托盘：稳定 WS $($t.ws) MB / 历史峰值 $($t.peak) MB / 私有 $($t.private) MB / 线程 $($t.threads)"
if ($t.ws -gt 25) { $tray | Stop-Process -Force; throw "托盘常驻内存超预算：$($t.ws) MB > 25 MB" }
$tray | Stop-Process -Force
Start-Sleep -Milliseconds 800   # 等单实例锁释放，避免下一个进程被当成多开拦掉

$win = Start-Process -FilePath $runExe -ArgumentList "--offscreen" -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 500
$s = Sample $win 6
Write-Host "开窗：WS 峰值 $($s.ws) MB / PeakWorkingSet $($s.peak) MB / 私有 $($s.private) MB / 线程 $($s.threads)"
if ($s.peak -gt 70) { $win | Stop-Process -Force; throw "开窗内存峰值超预算：$($s.peak) MB > 70 MB" }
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
} finally {
  try { & python (Join-Path $PSScriptRoot 'dev_gc.py') } catch { }
}
