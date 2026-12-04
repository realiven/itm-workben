param(
    [int]$Port = 8599,
    [switch]$Keep,
    [switch]$SkipWord
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$release = Join-Path $root 'target\release'
$exe = Get-ChildItem $release -Filter '*.exe' -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending |
    Select-Object -First 1 -ExpandProperty FullName

if (-not $exe) {
    Push-Location $root
    try { cargo build --release } finally { Pop-Location }
    $exe = Get-ChildItem $release -Filter '*.exe' |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1 -ExpandProperty FullName
}
if (-not $exe) { throw "exe not found under $release" }

$stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
$tmp = Join-Path $env:TEMP ("itm-e2e-" + $stamp)
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
$app = Join-Path $tmp 'app.exe'
Copy-Item $exe $app -Force
# exe 运行时需要同目录的 WebView2Loader.dll；漏拷会在端口监听前就退出。
$dll = "$root\assets\WebView2Loader.dll"
if (Test-Path $dll) { Copy-Item $dll $tmp -Force }

# 隔离：临时目录 + --no-sync，绝不自动配对局域网真实电脑。
$proc = Start-Process -FilePath $app -ArgumentList '--no-browser', '--no-tray', '--no-shortcut', '--no-sync', '--port', $Port -WorkingDirectory $tmp -PassThru
try {
    $ready = $false
    for ($i = 0; $i -lt 60; $i++) {
        try {
            $resp = Invoke-WebRequest -Uri ("http://127.0.0.1:$Port/api/version") -UseBasicParsing -TimeoutSec 1
            if ($resp.StatusCode -eq 200) { $ready = $true; break }
        } catch { }
        Start-Sleep -Milliseconds 200
    }
    if (-not $ready) { throw "workbench did not start on port $Port" }

    Write-Host "Running API E2E tests..."
    Push-Location $tmp
    try {
        node (Join-Path $PSScriptRoot 'e2e_test.js') ("http://127.0.0.1:$Port")
        if ($LASTEXITCODE -ne 0) { throw "API E2E tests failed" }
    } finally {
        Pop-Location
    }

    $reportTxt = Join-Path $tmp 'e2e-report.txt'
    if (Test-Path $reportTxt) {
        $name = [System.IO.File]::ReadAllText($reportTxt, [System.Text.Encoding]::UTF8).Trim()
        $docx = Join-Path $tmp (Join-Path 'outputs' $name)
        if (Test-Path $docx) {
            if ($SkipWord) {
                Write-Host "Word check skipped."
            } elseif (Get-Process WINWORD -ErrorAction SilentlyContinue | Where-Object { -not [string]::IsNullOrEmpty($_.MainWindowTitle) } | Select-Object -First 1) {
                Write-Host "Word is currently open; skipping Word check to avoid disturbing the user's document."
            } else {
                Write-Host "Opening report with Word..."
                $word = $null
                try {
                    $word = New-Object -ComObject Word.Application
                    $word.Visible = $false
                    $word.DisplayAlerts = 0
                    $doc = $word.Documents.Open($docx, $false, $true, $false)
                    $pages = $doc.ComputeStatistics(2)
                    if ($pages -lt 1) { throw "Word page count is 0" }
                    Write-Host "Word opened report: $pages pages"
                    $doc.Close($false)
                } catch {
                    Write-Warning ("Word check failed: " + $_.Exception.Message)
                    throw
                } finally {
                    if ($word -ne $null) {
                        $word.Quit()
                        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($word) | Out-Null
                    }
                }
            }
        }
    }

    Write-Host "E2E OK"
} finally {
    if ($proc -and -not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 500
    if ($Keep) {
        Write-Host "Kept test directory: $tmp"
    } else {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}