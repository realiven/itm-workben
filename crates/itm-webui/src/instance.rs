//! 单实例锁：同一份数据目录只允许一个工作台进程运行。
//!
//! 用 Win32 命名 Mutex 在加载数据/绑定同步端口之前抢占，避免第二个进程并发写库；
//! 检测到已有实例时通过托盘隐藏消息窗口唤起已有页面，然后安静退出。

use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

use crate::tray::{TRAY_CLASS_NAME, WM_APP_TRAY_ACTIVATE};

/// 当前进程持有的单实例锁；drop 即释放。
pub struct SingleInstance {
    handle: Option<HANDLE>,
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe { let _ = CloseHandle(h); }
        }
    }
}

pub enum Acquire {
    First(SingleInstance),
    AlreadyRunning,
}

/// 按数据目录生成互斥体名：不同测试隔离目录互不影响，同一份数据绝不双开。
pub fn mutex_name(data_dir: &Path) -> String {
    let canonical = data_dir.to_string_lossy().to_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in canonical.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    format!("Local\\ITMWorkbench.SingleInstance.{hash:016x}")
}

/// 尝试抢占单实例锁；已有实例时向托盘窗口发消息唤起已有页面。
pub fn acquire(data_dir: &Path) -> Result<Acquire, String> {
    acquire_inner(data_dir, Duration::ZERO)
}

/// 自动更新/重启拉起的新进程：先等旧进程释放锁，最多等 3 秒。
pub fn acquire_after_restart(data_dir: &Path) -> Result<Acquire, String> {
    acquire_inner(data_dir, Duration::from_secs(3))
}

fn acquire_inner(data_dir: &Path, retry: Duration) -> Result<Acquire, String> {
    // 自动化测试需要同时起多个隔离实例时显式放行；正常启动永不设置。
    if std::env::var("ITM_NO_SINGLE_INSTANCE").map(|v| v == "1").unwrap_or(false) {
        return Ok(Acquire::First(SingleInstance { handle: None }));
    }
    let name = mutex_name(data_dir);
    let name_wide = windows::core::HSTRING::from(name);
    let deadline = Instant::now() + retry;
    loop {
        let handle = unsafe { CreateMutexW(None, false, &name_wide) }
            .map_err(|e| format!("创建单实例互斥体失败：{e}"))?;
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return Ok(Acquire::First(SingleInstance { handle: Some(handle) }));
        }
        unsafe { let _ = CloseHandle(handle); }
        if Instant::now() >= deadline {
            activate_existing();
            return Ok(Acquire::AlreadyRunning);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 通知已有实例显示页面（不会新开窗口）。
fn activate_existing() {
    unsafe {
        let hwnd = FindWindowW(&windows::core::HSTRING::from(TRAY_CLASS_NAME), None);
        if hwnd.0 != 0 {
            let _ = PostMessageW(hwnd, WM_APP_TRAY_ACTIVATE, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_name_is_stable_and_scoped_to_data_dir() {
        let a = Path::new(r"D:\Apps\itm-workben\data");
        let b = Path::new(r"D:\Apps\itm-workben\data");
        let c = Path::new(r"D:\Apps\itm-workben-copy\data");
        assert_eq!(mutex_name(a), mutex_name(b));
        assert_ne!(mutex_name(a), mutex_name(c));
        assert!(mutex_name(a).starts_with("Local\\ITMWorkbench.SingleInstance."));
    }
}
