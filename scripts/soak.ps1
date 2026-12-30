# 长跑监测：按小时记录托盘进程的工作集、私有内存、线程数、CPU。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\soak.ps1 -Root target\release -Hours 72
param(
  [string]$Root = "target\release",
  [int]$Hours = 72,
  [int]$IntervalSeconds = 3600
)

$ErrorActionPreference = "Stop"
$ProjectRoot = Split-Path -Parent $PSScriptRoot
$Root = (Resolve-Path $Root).Path
$exe = Join-Path $Root "itm-workben.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe，先跑 cargo build --release -p itm-webui" }

# 长跑在 target/test-tmp 的隔离副本里跑，避免写用户数据目录、触发同步端口占用。
$runDir = Join-Path $ProjectRoot "target\test-tmp\soak-run"
if (Test-Path $runDir) { Remove-Item -Recurse -Force $runDir }
New-Item -ItemType Directory -Path $runDir -Force | Out-Null
$runExe = Join-Path $runDir "itm-workben.exe"
Copy-Item $exe $runExe
$importDir = Join-Path $runDir "data\import"
$realImport = Join-Path $ProjectRoot ".runtime\webui-test-data\import"
New-Item -ItemType Directory -Path $importDir -Force | Out-Null
if (Test-Path (Join-Path $realImport 'entities.ndjson')) {
  Copy-Item (Join-Path $realImport '*') $importDir -Recurse -Force
}

$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$csv = Join-Path $Root "soak-$stamp.csv"
"timestamp,working_set_mb,private_mb,threads,cpu_seconds,handles" | Out-File -Encoding utf8 $csv

$proc = Start-Process -FilePath $runExe -ArgumentList "--tray", '--data', "`"$importDir`"" -PassThru -WindowStyle Hidden
Write-Output "started pid=$($proc.Id) exe=$runExe"
Start-Sleep -Seconds 5

$deadline = (Get-Date).AddHours($Hours)
while ((Get-Date) -lt $deadline) {
  if ($proc.HasExited) {
    "deadline,EXITED,$($proc.ExitCode)" | Out-File -Append -Encoding utf8 $csv
    Write-Output "process exited early: $($proc.ExitCode)"
    exit 2
  }
  $proc.Refresh()
  $mb = [math]::Round($proc.WorkingSet64 / 1MB, 1)
  $private = [math]::Round($proc.PrivateMemorySize64 / 1MB, 1)
  $cpu = [math]::Round($proc.TotalProcessorTime.TotalSeconds, 1)
  $line = "{0},{1},{2},{3},{4},{5}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $mb, $private, $proc.Threads.Count, $cpu, $proc.HandleCount
  $line | Out-File -Append -Encoding utf8 $csv
  Write-Output $line
  Start-Sleep -Seconds $IntervalSeconds
}

# 结束后保留进程继续运行（不杀），只记录一行结束标记。
"deadline,OK" | Out-File -Append -Encoding utf8 $csv
Write-Output "soak finished: $csv"
