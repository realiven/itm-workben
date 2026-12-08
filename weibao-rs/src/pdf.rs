//! 把已导出的 Word 报告转换成 PDF。
//!
//! 本程序不内置排版/渲染引擎，转 PDF 借用本机的 Microsoft Word 或 WPS：
//! 先试 Word，再试 WPS；都没有就明确报错。
//! 页面质量按「打印」导出（图片约 220ppi），配合文档里 1200px 的缩略图，打印清晰度足够。
//!
//! 注意：不要通过命令行把中文路径传给 PowerShell——Windows PowerShell 5.1 会按
//! 系统 ANSI 代码页解析 -File 的参数，中文会变乱码（Word 会把 PDF 写到乱码文件名下）。
//! 这里把路径直接写进脚本文件（UTF-8 BOM），脚本里只引用变量。

use crate::store::AppState;
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 把 outputs 目录下的 `docx_name` 转成同名 pdf。
/// 返回 (pdf 文件名, 字节数)。
pub fn convert(
    st: &AppState,
    docx_name: &str,
    task: Option<&str>,
) -> Result<(String, u64), String> {
    st.export_task_report(task, 10, "正在准备转换");
    let name = docx_name.trim();
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
    {
        return Err("文件名不合法".into());
    }
    if !name.to_ascii_lowercase().ends_with(".docx") {
        return Err("只能转换 .docx 文件".into());
    }
    let dir = st.outputs_dir();
    let src = dir.join(name);
    if !src.is_file() {
        return Err("要转换的 Word 文件不存在（可能已被删除，请重新导出）".into());
    }
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "report".to_string());
    let pdf_name = format!("{stem}.pdf");
    let pdf = dir.join(&pdf_name);

    let script = st.root.join(".convert_pdf.ps1");
    let body = format!(
        "$Docx = '{}'\n$Pdf = '{}'\n{}",
        ps_quote(&src.to_string_lossy()),
        ps_quote(&pdf.to_string_lossy()),
        SCRIPT_BODY
    );
    // 带 BOM，保证 PowerShell 5.1 按 UTF-8 读取脚本里的中文路径
    let mut bytes = Vec::with_capacity(body.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(body.as_bytes());
    std::fs::write(&script, bytes).map_err(|e| format!("写入转换脚本失败：{e}"))?;

    st.export_task_report(task, 25, "正在启动 Word / WPS");
    let result = run_powershell(&script, &st.root.join(".convert_pdf.log"));
    let _ = std::fs::remove_file(&script);
    result?;

    st.export_task_report(task, 92, "正在完成 PDF 文件");
    let meta = std::fs::metadata(&pdf).map_err(|_| "转换没有生成 PDF".to_string())?;
    if meta.len() == 0 {
        let _ = std::fs::remove_file(&pdf);
        return Err("转换出的 PDF 是空文件".into());
    }
    Ok((pdf_name, meta.len()))
}

/// PowerShell 单引号字符串里，单引号本身要写成两个。
fn ps_quote(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(windows)]
fn run_powershell(script: &Path, log: &Path) -> Result<(), String> {
    let child = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("调用 PowerShell 失败：{e}"))?;

    let out = child
        .wait_with_output()
        .map_err(|e| format!("等待转换进程失败：{e}"))?;
    // 保留转换日志（失败时排障用；成功也留着，便于确认用的是 Word 还是 WPS）
    let _ = std::fs::write(
        log,
        format!(
            "exit={:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    );
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let msg = err.trim();
    if msg.contains("NO_OFFICE") {
        return Err("这台电脑没有检测到 Microsoft Word 或 WPS，无法转换 PDF。".into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Err(format!(
        "PDF 转换失败：{}",
        if !msg.is_empty() {
            msg
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "未知原因"
        }
    ))
}

#[cfg(not(windows))]
fn run_powershell(_s: &Path, _l: &Path) -> Result<(), String> {
    Err("只有 Windows 支持 PDF 转换".into())
}

/// 脚本主体：$Docx / $Pdf 已在上方赋值。
const SCRIPT_BODY: &str = r#"$ErrorActionPreference = 'Stop'
Write-Output ("DOCX=" + $Docx)
Write-Output ("PDF=" + $Pdf)

function Export-WithWord {
  $app = New-Object -ComObject Word.Application
  $app.Visible = $false
  $app.DisplayAlerts = 0
  Write-Output ("WORD_VER=" + $app.Version)
  $doc = $app.Documents.Open($Docx, $false, $true, $false)
  try {
    # 17 = PDF, OptimizeFor 0 = 打印质量（图片清晰度更高）
    $doc.ExportAsFixedFormat($Pdf, 17, $false, 0, 0, 0, 0, 0, $true, $true, 0, $true, $true, $false)
    Write-Output "WORD_OK"
  } finally {
    $doc.Close($false)
    $app.Quit()
  }
}

function Export-WithWps {
  $app = New-Object -ComObject KWps.Application
  $app.Visible = $false
  $doc = $app.Documents.Open($Docx)
  try {
    $doc.ExportAsFixedFormat($Pdf, 17)
    Write-Output "WPS_OK"
  } finally {
    $doc.Close(0)
    $app.Quit()
  }
}

try {
  Export-WithWord
  exit 0
} catch {
  $wordErr = $_.Exception.Message
  Write-Output ("WORD_ERR: " + $wordErr)
}

try {
  Export-WithWps
  exit 0
} catch {
  Write-Output ("WPS_ERR: " + $_.Exception.Message)
}

Write-Error ("NO_OFFICE: " + $wordErr)
exit 1
"#;
