//! 用独立配置目录启动工作台浏览器，并在退出时精确关闭它。
//!
//! 为什么要独立配置目录：
//! Chrome / Edge 默认会把新窗口并入“已经在运行的那个进程”。如果直接调起，
//! 用户自己的浏览器窗口也会在同一个进程里，关掉就等于把用户所有网页一起关掉。
//! 用独立 --user-data-dir 启动会得到一个单独的进程，关它只影响工作台页面。

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// 本程序编译为 GUI 子系统，直接 spawn 控制台程序（taskkill/curl/powershell）
/// 会闪一下黑框；统一加 CREATE_NO_WINDOW。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Serialize, Deserialize)]
struct BrowserInfo {
    pid: u32,
}

static CHILD: Mutex<Option<Child>> = Mutex::new(None);

fn info_path(root: &Path) -> PathBuf {
    root.join(".browser.json")
}

/// 浏览器配置目录放在数据目录**外面**（安装目录下），原因有两个：
/// 1. 它几十上百 MB 的缓存不属于业务数据，不该进备份 zip；
/// 2. 恢复备份时要整体替换 data/，浏览器正开着会锁住里面的文件，放外面就不会冲突。
fn profile_dir(root: &Path) -> PathBuf {
    let new_path = root.join(".browser-profile");
    let old_path = root.join("data").join(".browser-profile");
    // 老版本把它放在 data/ 下：如果能挪就挪一次，挪不动就算了（不影响使用）。
    if !new_path.exists() && old_path.is_dir() {
        let _ = std::fs::rename(&old_path, &new_path);
    }
    new_path
}

fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let keys = [
        (
            "PROGRAMFILES(X86)",
            r"Microsoft\Edge\Application\msedge.exe",
        ),
        ("PROGRAMFILES", r"Microsoft\Edge\Application\msedge.exe"),
        ("PROGRAMFILES", r"Google\Chrome\Application\chrome.exe"),
        ("PROGRAMFILES(X86)", r"Google\Chrome\Application\chrome.exe"),
        ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
    ];
    for (env_key, rel) in keys {
        if let Ok(base) = std::env::var(env_key) {
            let p = Path::new(&base).join(rel);
            if p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// 启动独立浏览器实例；成功返回 PID。
pub fn spawn_isolated(url: &str, root: &Path) -> Option<u32> {
    let exe = candidates().into_iter().next()?;
    let profile = profile_dir(root);
    if std::fs::create_dir_all(&profile).is_err() {
        return None;
    }
    let child = Command::new(&exe)
        .args([
            &format!("--user-data-dir={}", profile.display()),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-features=Translate",
            url,
        ])
        // 不接管标准输出，避免浏览器日志污染工作台日志
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pid = child.id();
    if let Ok(mut guard) = CHILD.lock() {
        *guard = Some(child);
    }
    Some(pid)
}

/// 记录 PID 到文件（进程重启后仍能清理残留浏览器）。
pub fn remember(pid: u32, root: PathBuf) {
    let value = match serde_json::to_value(BrowserInfo { pid }) {
        Ok(v) => v,
        Err(_) => return,
    };
    let _ = crate::store::AppState::write_json_atomic(&info_path(&root), &value);
}

/// 关闭工作台浏览器。只关我们自己启动的那个实例：
/// - 优先优雅关闭（Windows 下向该 PID 的窗口发 WM_CLOSE）
/// - 残留则只结束该 PID 的进程树
pub fn close_workbench_browser(root: &Path) {
    // 1) 本进程内的直接句柄
    if let Ok(mut guard) = CHILD.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    // 2) 上次运行残留：按记录的 PID 关闭
    if let Ok(text) = std::fs::read_to_string(info_path(root)) {
        if let Ok(info) = serde_json::from_str::<BrowserInfo>(&text) {
            terminate_pid(info.pid);
        }
    }
    let _ = std::fs::remove_file(info_path(root));
}

/// 只结束指定 PID 本身（不按镜像名批量杀，避免误关用户自己的浏览器）。
#[cfg(windows)]
fn terminate_pid(pid: u32) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

#[cfg(not(windows))]
fn terminate_pid(_pid: u32) {}
