//! 文件夹选择器：用 Windows 自带的 FolderBrowserDialog 让用户挑保存位置。
//! 通过 PowerShell 调用，避免在服务端引入一大坨 COM 互操作代码；
//! 命令是固定字符串，不拼接用户输入，不存在注入风险。

#[cfg(windows)]
pub fn pick_folder() -> Result<String, String> {
    use std::process::Command;

    let script = "Add-Type -AssemblyName System.Windows.Forms; \
                  $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
                  $d.Description = '选择保存位置'; \
                  $d.ShowNewFolderButton = $true; \
                  if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { \
                    [Console]::Write($d.SelectedPath) \
                  }";
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| format!("无法打开文件夹选择器：{e}"))?;
    if !out.status.success() {
        return Err("文件夹选择器已取消或失败".to_string());
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if dir.is_empty() {
        return Err("已取消".to_string());
    }
    Ok(dir)
}

#[cfg(not(windows))]
pub fn pick_folder() -> Result<String, String> {
    Err("只有 Windows 支持文件夹选择".to_string())
}
