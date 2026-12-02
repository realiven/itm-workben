#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! 消防维保实测记录工作台（Rust 单文件版）
//!
//! 设计：
//! - 本地 HTTP 服务（tiny_http）+ 浏览器界面，双击 exe 自动打开浏览器
//! - 数据全部存 JSON 文件（data/），与 Python 版结构一致，可直接复用
//! - 所有前端资源（HTML/CSS/JS）编译进 exe（include_str!），单文件分发
//! - 无任何外部运行时依赖（静态链接）
//! - Windows 下隐藏控制台，常驻托盘；自动单实例与桌面快捷方式

mod api;
mod assets;
mod auth;
#[cfg(windows)]
mod browser;
mod docgen;
#[cfg(windows)]
mod instance;
mod ledger_docgen;
mod pdf;
mod schema;
mod store;
mod sync;
mod tenant_docgen;
mod updater;
#[cfg(windows)]
mod tray;
mod web;

use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // --port 8501 指定端口（默认自动挑空闲端口）
    let mut port: u16 = 0;
    let mut no_browser = false;
    let mut no_tray = false;
    let mut no_shortcut = false;
    let mut restart_wait = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                port = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--no-browser" => {
                no_browser = true;
                i += 1;
            }
            "--no-tray" => {
                no_tray = true;
                i += 1;
            }
            "--no-shortcut" => {
                no_shortcut = true;
                i += 1;
            }
            "--restart-wait" => {
                restart_wait = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let root = app_root();
    println!("联齐消防工作台 v{}", env!("CARGO_PKG_VERSION"));
    println!("数据目录：{}", root.display());

    // 单实例：若已有旧实例，先请求它保存/释放写锁后退出，再接管启动新实例。
    #[cfg(windows)]
    let _instance = match instance::acquire_or_takeover(&root, restart_wait) {
        instance::Startup::Primary(guard) => guard,
        instance::Startup::Existing(url) => {
            if let Some(url) = url {
                if !no_browser {
                    let _ = open::that(&url);
                }
            } else {
                instance::message_box(
                    "工作台已在运行，但无法获取它的地址。\n请从托盘图标打开，或关闭旧进程后重试。",
                );
            }
            return;
        }
    };

    let state = Arc::new(store::AppState::new(root.clone()));

    // 数据版本化：把旧数据升级到当前结构版本。失败只记日志，不阻断启动，
    // 保证用户始终能把工作台打开并自己导出/备份数据。
    let migration = schema::ensure_current(&root);
    if migration.changed() {
        api::log(
            &state,
            &format!(
                "数据已从 v{} 升级到 v{}：{}",
                migration.original,
                migration.current,
                migration.applied.join("；")
            ),
        );
    }
    for w in &migration.warnings {
        api::log(&state, &format!("数据版本迁移警告：{w}"));
    }

    // 首次启动自动建立默认管理员 admin
    if let Err(e) = auth::ensure_default_admin(&root) {
        api::log(&state, &format!("建立默认管理员失败：{e}"));
    }

    // 先绑定端口，避免“检查后又被占用”的竞态
    let listener = match pick_listener(port) {
        Some(l) => l,
        None => {
            #[cfg(windows)]
            instance::message_box("无法绑定端口：8501-8600 均被占用，请关闭占用程序后重试。");
            return;
        }
    };
    let addr = listener
        .local_addr()
        .unwrap_or_else(|_| "127.0.0.1:8501".parse().unwrap());
    let url = format!("http://127.0.0.1:{}", addr.port());

    #[cfg(windows)]
    {
        if let Err(e) = instance::write_info(&root, addr.port(), &state.token, &url) {
            api::log(&state, &format!("写入实例信息失败：{e}"));
        }
        let icon_path = instance::write_icon(&root);
        // 桌面快捷方式：首次运行创建；更新版本后首次运行重建（指向新程序）。
        // 用原生 COM 实现，不再调用 PowerShell（避免杀软误判脚本宿主行为）。
        if !no_shortcut {
            instance::ensure_desktop_shortcut(
                &root,
                icon_path.as_deref(),
                env!("CARGO_PKG_VERSION"),
            );
        }
        if !no_tray {
            match icon_path {
                Some(p) => tray::start(url.clone(), state.clone(), p),
                None => tray::start(url.clone(), state.clone(), std::path::PathBuf::new()),
            }
        }
    }

    api::log(
        &state,
        &format!("启动 v{}：{url}", env!("CARGO_PKG_VERSION")),
    );

    println!("\n============================================");
    println!("  联齐消防工作台已启动：{url}");
    println!("  托盘图标可打开、重启或彻底关闭");
    println!("============================================\n");

    if !no_browser {
        // 稍等服务器起来再开浏览器。
        // 用独立配置目录启动我们自己的浏览器实例：这样退出时能精确关掉它，
        // 又不会影响用户已打开的其它浏览器窗口（同一个浏览器进程会复用，所以必须隔离）。
        let u = url.clone();
        let root2 = root.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            #[cfg(windows)]
            {
                if let Some(pid) = crate::browser::spawn_isolated(&u, &root2) {
                    crate::browser::remember(pid, root2.clone());
                    return;
                }
            }
            let _ = open::that(&u);
        });
    }

    web::serve(listener, state);
}

/// 程序所在目录（exe 旁边 / 开发时项目根）
fn app_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 时间戳（备份文件名用）：YYYYMMDD_HHMMSS
pub fn api_now_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 8 * 3600;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil(days as i64);
    format!("{y:04}{mo:02}{d:02}_{h:02}{mi:02}{s:02}")
}

fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 绑定一个可用端口：优先用户指定端口，其次 8501-8600。
fn pick_listener(prefer: u16) -> Option<TcpListener> {
    let mut ports: Vec<u16> = Vec::new();
    if prefer > 0 {
        ports.push(prefer);
    }
    ports.extend(8501..=8600);
    for p in ports {
        if let Ok(l) = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 1), p)) {
            return Some(l);
        }
    }
    None
}