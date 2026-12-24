# 兼容入口：旧自绘界面 crate itm-ui 已于 2026-12-24 经用户确认移除。
# 现行发版统一走网页版打包脚本 release-web.ps1（参数与本脚本一致，直接转发）。
param(
  [string]$Version = "",
  [string]$Key = "build\keys\update-signing.key",
  [string]$ExeName = "itm-workben.exe",
  [string]$OutRoot = "build\release"
)
$ErrorActionPreference = "Stop"
& (Join-Path $PSScriptRoot "release-web.ps1") -Version $Version -Key $Key -ExeName $ExeName -OutRoot $OutRoot
exit $LASTEXITCODE
