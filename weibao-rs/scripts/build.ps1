# 本地构建脚本（Windows PowerShell）
#
# 为什么需要它：本机是 GNU 工具链（x86_64-pc-windows-gnu），但系统 PATH 里没有
# binutils 的 dlltool.exe，直接 cargo build 会在链接阶段报
# "error calling dlltool 'dlltool.exe': program not found"。
# Rust 的 rust-mingw 组件自带一份 dlltool，这个脚本把它临时加进 PATH 再构建，
# 不修改系统环境、不需要装额外工具。
#
# 用法：在 dev/weibao-rs 目录运行
#   powershell -ExecutionPolicy Bypass -File scripts\build.ps1
#
# 注意：本文件必须保存成「UTF-8 带 BOM」。PowerShell 5.1 读不带 BOM 的 UTF-8
# 会按 ANSI 解码，中文注释一乱，脚本直接解析失败（提示 Unexpected token '$h'）。
# 用编辑器改完后确认首字节是 EF BB BF。
# 产物输出到项目根 dist/（exe + WebView2Loader.dll + 图标 + SHA256SUMS.txt），
# dist/ 是完整可运行包，已写入 .gitignore。

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$toolchain = Join-Path $env:USERPROFILE '.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained'
if (Test-Path $toolchain) {
  $env:PATH = "$toolchain;$env:PATH"
  Write-Host "已加入自带 binutils：$toolchain"
} else {
  Write-Host "未找到 GNU 自带的 binutils（可能用的是 MSVC 工具链），直接构建。"
}

Push-Location $root
try {
  Write-Host "正在构建（release）…"
  cargo build --release
  if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }

  $exe = Join-Path $root 'target\release\itm-workben.exe'
  # 项目根 = dev/weibao-rs 的上两级；构建产物集中放在根 dist/，
  # 不再和源码混在一起。
  $projectRoot = Split-Path -Parent (Split-Path -Parent $root)
  $distDir = Join-Path $projectRoot 'dist'
  if (-not (Test-Path $distDir)) { New-Item -ItemType Directory -Path $distDir | Out-Null }

  # 先清空 dist/：以前残留的旧文件会被一起算进 SHA256SUMS.txt 并随包发布，
  # 用户会下载到和本次构建无关的东西（也容易以为更新没生效）。
  Get-ChildItem -LiteralPath $distDir -Force | Remove-Item -Recurse -Force

  $dest = Join-Path $distDir 'itm-workben-dev.exe'
  Copy-Item $exe $dest -Force
  # 运行依赖必须和 exe 放在同一目录，漏拷会导致启动即失败。
  Copy-Item (Join-Path $root 'assets\WebView2Loader.dll') (Join-Path $distDir 'WebView2Loader.dll') -Force
  Copy-Item (Join-Path $root 'assets\app.ico') (Join-Path $distDir 'itm-workben.ico') -Force

  # 校验文件：格式与 lan-sync 一致（小写 SHA256 + 两个空格 + 文件名）。
  $hashes = Get-ChildItem -LiteralPath $distDir -File |
    Where-Object { $_.Name -ne 'SHA256SUMS.txt' } |
    Sort-Object Name |
    ForEach-Object {
      $h = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLower()
      "$h  $($_.Name)"
    }
  $sumFile = Join-Path $distDir 'SHA256SUMS.txt'
  # 用 LF 换行，保证 Linux/git 环境里的 sha256sum -c 也能直接校验。
  $content = (($hashes -join "`n") + "`n")
  [System.IO.File]::WriteAllText($sumFile, $content, [System.Text.Encoding]::ASCII)

  Write-Host "构建完成：$distDir"
  Get-ChildItem -LiteralPath $distDir -File | ForEach-Object {
    Write-Host ("  " + $_.Name)
  }
} finally {
  Pop-Location
}
