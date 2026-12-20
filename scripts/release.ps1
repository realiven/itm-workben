# 发布打包脚本：构建 release、生成安装目录与已签名更新包。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\release.ps1 [-Version 1.0.0] [-Key build\keys\update-signing.key] [-ExeName itm-workbench.exe]
# 私钥默认在 build\keys\update-signing.key（build/ 被 git 忽略，请离线备份，勿提交）。
param(
  [string]$Version = "",
  [string]$Key = "build\keys\update-signing.key",
  [string]$ExeName = "itm-workbench.exe",
  [string]$OutRoot = "build\release"
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root
$env:PATH = "D:\tools\mingw\mingw64\bin;$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin;" + $env:PATH

$cargo = Get-Content Cargo.toml -Raw
$m = [regex]::Match($cargo, '(?ms)\[workspace\.package\].*?^version\s*=\s*"([^"]+)"')
if (-not $m.Success) { $m = [regex]::Match($cargo, '(?m)^version\s*=\s*"([^"]+)"') }
if (-not $m.Success) { throw "无法从 Cargo.toml 读取版本号" }
$cargoVersion = $m.Groups[1].Value
if (-not $Version) {
  $Version = $cargoVersion
} elseif ($Version -ne $cargoVersion) {
  throw "版本号不一致：-Version $Version 与 Cargo.toml ($cargoVersion) 不同（红线 11：各处版本必须一致）"
}
if (-not (Test-Path $Key)) { throw "找不到签名私钥 $Key（请先从离线备份恢复）" }
if (-not (Get-Command python -ErrorAction SilentlyContinue)) { throw "需要 python 来签名（依赖 cryptography）" }

Write-Host "1/4 构建 release ($Version)..." -ForegroundColor Cyan
cargo build --offline --release -p itm-ui
if ($LASTEXITCODE -ne 0) { throw "release 构建失败" }

$builtExe = "target\release\itm-workbench-dev.exe"
if (-not (Test-Path $builtExe)) { throw "找不到 $builtExe" }

$installDir = Join-Path (Join-Path $OutRoot "install") "itm-workbench-$Version"
$pkgDir = Join-Path (Join-Path $OutRoot "updates") "itm-update-$Version"
New-Item -ItemType Directory -Force -Path $installDir, $pkgDir | Out-Null

Write-Host "2/4 复制安装文件..." -ForegroundColor Cyan
Copy-Item $builtExe (Join-Path $installDir $ExeName) -Force
Copy-Item $builtExe (Join-Path $pkgDir $ExeName) -Force
$icon = "assets\icons\itm-workbench.ico"
if (-not (Test-Path $icon)) { throw "找不到程序图标 $icon" }
Copy-Item $icon (Join-Path $installDir "itm-workbench.ico") -Force
Copy-Item $icon (Join-Path $pkgDir "itm-workbench.ico") -Force

Write-Host "3/4 生成并签名更新清单..." -ForegroundColor Cyan
$files = Get-ChildItem -Path $pkgDir -File |
  Where-Object { $_.Name -notin @("manifest.txt", "manifest.sig") } |
  Sort-Object Name
if ($files.Count -eq 0) { throw "更新包没有文件" }
$lines = @("ITMUPDATE1", "version $Version", "channel stable")
foreach ($f in $files) {
  $hash = (Get-FileHash -Algorithm SHA256 -Path $f.FullName).Hash.ToLowerInvariant()
  $rel = $f.Name.Replace('\', '/')
  $lines += "file $($f.Length) $hash $rel"
}
$manifestPath = Join-Path $pkgDir "manifest.txt"
[System.IO.File]::WriteAllText($manifestPath, ($lines -join "`n") + "`n", (New-Object System.Text.UTF8Encoding($false)))
$sigPath = Join-Path $pkgDir "manifest.sig"
python scripts\sign_manifest.py $manifestPath $Key $sigPath
if ($LASTEXITCODE -ne 0) { throw "更新清单签名失败" }

Write-Host "4/4 完成" -ForegroundColor Green
Write-Host "安装目录：$installDir"
Write-Host "更新包：  $pkgDir"
Write-Host "把更新包文件夹复制到目标程序目录的 updates\ 下，然后在「设置 → 软件更新」里点「安装更新包」即可。"
