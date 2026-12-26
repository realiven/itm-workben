# 发布打包脚本（网页界面版 itm-webui）：构建 release、生成便携目录与已签名更新包。
# 用法：powershell -ExecutionPolicy Bypass -File scripts\release-web.ps1 [-Version 1.0.0]
# 私钥默认在 build\keys\update-signing.key（build/ 被 git 忽略，请离线备份，勿提交）。
param(
  [string]$Version = "",
  [string]$Key = "build\keys\update-signing.key",
  [string]$ExeName = "itm-workben.exe",
  [string]$OutRoot = "build\release"
)

# 无论成功失败，结束时自动回收编译缓存旧哈希与测试残留（失败也不留堆积垃圾）
try {
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root
$env:PATH = "D:\tools\mingw\mingw64\bin;$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin;" + $env:PATH

$cargo = Get-Content Cargo.toml -Raw
$m = [regex]::Match($cargo, '(?ms)\[workspace\.package\].*?^version\s*=\s*"([^"]+)"')
if (-not $m.Success) { throw "无法从 Cargo.toml 读取版本号" }
$cargoVersion = $m.Groups[1].Value
if (-not $Version) { $Version = $cargoVersion }
elseif ($Version -ne $cargoVersion) {
  throw "版本号不一致：-Version $Version 与 Cargo.toml ($cargoVersion) 不同（红线 11）"
}
if (-not (Test-Path $Key)) { throw "找不到签名私钥 $Key（请先从离线备份恢复）" }
if (-not (Get-Command python -ErrorAction SilentlyContinue)) { throw "需要 python 来签名（依赖 cryptography）" }

Write-Host "1/5 构建 release ($Version)..." -ForegroundColor Cyan
cargo build --offline --release -p itm-webui
if ($LASTEXITCODE -ne 0) { throw "release 构建失败" }
$builtExe = "target\release\itm-workben.exe"
if (-not (Test-Path $builtExe)) { throw "找不到 $builtExe" }

$installDir = Join-Path (Join-Path $OutRoot "install") "itm-workben-$Version"
$pkgDir = Join-Path (Join-Path $OutRoot "updates") "itm-update-$Version"
New-Item -ItemType Directory -Force -Path $installDir, $pkgDir | Out-Null

Write-Host "2/5 复制程序文件（exe + WebView2Loader + 图标）..." -ForegroundColor Cyan
Copy-Item $builtExe (Join-Path $installDir $ExeName) -Force
Copy-Item $builtExe (Join-Path $pkgDir $ExeName) -Force
$wv2 = "crates\itm-webui\assets\WebView2Loader.dll"
if (-not (Test-Path $wv2)) { throw "找不到 $wv2" }
Copy-Item $wv2 (Join-Path $installDir "WebView2Loader.dll") -Force
Copy-Item $wv2 (Join-Path $pkgDir "WebView2Loader.dll") -Force
$icon = "assets\icons\itm-workben.ico"
if (-not (Test-Path $icon)) { throw "找不到程序图标 $icon" }
Copy-Item $icon (Join-Path $installDir "itm-workben.ico") -Force
Copy-Item $icon (Join-Path $pkgDir "itm-workben.ico") -Force

Write-Host "3/5 生成并签名更新清单..." -ForegroundColor Cyan
# 按文件名字节序（Ordinal）排序，与 Rust 端 UpdateManifest::encode 的规范顺序一致。
$fileNames = @([System.IO.Directory]::GetFiles($pkgDir) |
  ForEach-Object { [System.IO.Path]::GetFileName($_) } |
  Where-Object { $_ -notin @("manifest.txt", "manifest.sig") })
[Array]::Sort($fileNames, [System.StringComparer]::Ordinal)
if ($fileNames.Count -eq 0) { throw "更新包没有文件" }
$lines = @("ITMUPDATE1", "version $Version", "channel stable")
foreach ($name in $fileNames) {
  $f = Get-Item -LiteralPath (Join-Path $pkgDir $name)
  $hash = (Get-FileHash -Algorithm SHA256 -Path $f.FullName).Hash.ToLowerInvariant()
  $rel = $name.Replace('\', '/')
  $lines += "file $($f.Length) $hash $rel"
}
$manifestPath = Join-Path $pkgDir "manifest.txt"
[System.IO.File]::WriteAllText($manifestPath, ($lines -join "`n") + "`n", (New-Object System.Text.UTF8Encoding($false)))
$sigPath = Join-Path $pkgDir "manifest.sig"
python scripts\sign_manifest.py $manifestPath $Key $sigPath
if ($LASTEXITCODE -ne 0) { throw "更新清单签名失败" }

Write-Host "4/5 生成便携目录..." -ForegroundColor Cyan
$portableDir = Join-Path (Join-Path $OutRoot "portable") "itm-workben-$Version"
New-Item -ItemType Directory -Force -Path $portableDir | Out-Null
Copy-Item $builtExe (Join-Path $portableDir $ExeName) -Force
Copy-Item $wv2 (Join-Path $portableDir "WebView2Loader.dll") -Force
Copy-Item $icon (Join-Path $portableDir "itm-workben.ico") -Force
$readme = @"
联齐消防工作台 v$Version（便携版）

双击 $ExeName 启动。WebView2Loader.dll 必须与 exe 同目录，不要单独移动 exe。
数据全部保存在本目录的 data\ 下；同时只能运行一个工作台，关窗只释放界面内存，后台同步继续，托盘「关闭」才全关。
"@
[System.IO.File]::WriteAllText((Join-Path $portableDir "使用说明.txt"), $readme, (New-Object System.Text.UTF8Encoding($true)))

Write-Host "5/5 打包便携 zip..." -ForegroundColor Cyan
$zipPath = Join-Path $OutRoot "itm-workben-portable-$Version.zip"
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
Compress-Archive -Path (Join-Path $portableDir "*") -DestinationPath $zipPath -CompressionLevel Optimal

Write-Host "完成" -ForegroundColor Green
Write-Host "便携 zip： $zipPath"
Write-Host "安装目录：$installDir"
Write-Host "更新包：  $pkgDir"
Write-Host "Release 必须上传的文件（缺一个在线更新就会失败）：" -ForegroundColor Yellow
Get-ChildItem -Path $pkgDir -File | Sort-Object Name | ForEach-Object { Write-Host ("  " + $_.FullName) }
Write-Host "  $zipPath"
} finally {
  try { & python (Join-Path $PSScriptRoot 'dev_gc.py') } catch { }
}
