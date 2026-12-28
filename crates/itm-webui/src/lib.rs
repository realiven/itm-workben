//! 联齐消防工作台 · 网页界面（旧版前端 + 天花板内核）。
//! 库部分供集成测试与未来的其他宿主复用。
#![recursion_limit = "256"]

pub mod adapter;
pub mod builtin_library;
pub mod bridge;
pub mod clipboard;
pub mod daily;
pub mod daily_link;
pub mod export;
pub mod sync_service;
pub mod tasks;
pub mod upload_batch;
pub mod video_upload;
pub mod update_service;
pub mod photo_store;
pub mod xlsx_reader;
pub mod tray;
pub mod instance;
pub mod shortcut;

/// 统一运行日志：无控制台窗口（windows_subsystem=windows），日志落程序目录 data/logs/YYYYMMDD.log。
/// 设置 ITM_TRACE_OUT 时额外写一份到指定文件，便于离屏自动化取证。
pub fn trace(msg: &str) {
    use std::io::Write;
    // 进程内互斥锁串行化整行写入：高并发协议请求日志与业务 trace 同时写时不会按片段交错撕裂。
    static TRACE_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    let lock = TRACE_LOCK.get_or_init(|| std::sync::Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let line = format!("[{}] {}\n", local_time_stamp(), msg);
    if let Ok(path) = std::env::var("ITM_TRACE_OUT") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    let dir = crate::bridge::data_dir().join("logs");
    if std::fs::create_dir_all(&dir).is_ok() {
        let path = dir.join(format!("{}.log", local_date()));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[cfg(windows)]
fn local_time() -> (String, String) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let now = GetLocalTime();
        (
            format!("{:04}{:02}{:02}", now.wYear, now.wMonth, now.wDay),
            format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond),
        )
    }
}

#[cfg(not(windows))]
fn local_time() -> (String, String) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (format!("{secs}"), format!("{secs}"))
}

fn local_date() -> String { local_time().0 }
fn local_time_stamp() -> String { local_time().1 }
