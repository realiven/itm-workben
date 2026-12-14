#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! 消防维保实测记录工作台（Rust 单文件版）
//!
//! 设计：
//! - 本地 HTTP 服务（tiny_http）+ 内嵌 WebView2 窗口，双击 exe 即开独立窗口
//! - 数据全部存 JSON 文件（data/），与 Python 版结构一致，可直接复用
//! - 所有前端资源（HTML/CSS/JS）编译进 exe（include_str!）
//! - 依赖系统 WebView2 运行时（Win10 1803+ / Win11 自带）；缺失时自动退回浏览器
//! - exe 同目录需带 WebView2Loader.dll（构建脚本自动复制）
//! - Windows 下隐藏控制台，常驻托盘；单实例，桌面快捷方式按需创建

mod api;
mod assets;
mod auth;
#[cfg(windows)]
mod browser;
mod docgen;
mod filedlg;
#[cfg(windows)]
mod instance;
mod ledger;
mod ledger_docgen;
mod ledger_xlsx;
mod netdirect;
mod pdf;
mod photos;
mod runtime;
mod schema;
mod store;
mod sync2;
mod tenant_docgen;
#[cfg(test)]
mod testutil;
#[cfg(windows)]
mod tray;
mod updater;
mod web;
#[cfg(windows)]
mod window;
mod xlsx;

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
    let mut create_shortcut = false;
    let mut no_window = false;
    let mut no_sync = false;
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
            // 测试/隔离实例不写桌面；正常启动仍自动创建/更新快捷方式。
            "--no-shortcut" => {
                no_shortcut = true;
                i += 1;
            }
            // 强制重建桌面快捷方式（帮助页按钮也走这条逻辑）。
            "--shortcut" => {
                create_shortcut = true;
                i += 1;
            }
            // 仍用系统浏览器打开，不用内嵌窗口。给老机器和排障留的口子。
            "--no-window" => {
                no_window = true;
                i += 1;
            }
            // 测试/排障专用：彻底不启动自动同步（不监听同步端口、不广播发现、不配对）。
            // 手工起的临时实例如果忘了写隔离 .sync 配置，会按局域网自动配对到真实电脑，
            // 把真实数据拉进来、甚至把测试数据推过去；这个开关从根上避免。
            "--no-sync" => {
                no_sync = true;
                i += 1;
            }
            "--restart-wait" => {
                restart_wait = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    // 开发/测试版（exe 名含 -dev / -test）一律不启动自动同步。
    // 以前手工起测试实例时忘了加 --no-sync，测试项目会通过局域网自动配对
    // 同步到真实电脑的数据里；这里按文件名兜底，不依赖启动命令写对。
    let test_build = store::is_test_build();
    if test_build {
        no_sync = true;
    }

    let root = app_root();
    println!("联齐消防工作台 v{}", env!("CARGO_PKG_VERSION"));
    println!("数据目录：{}", root.display());

    // 单实例：已有实例在跑时只把它的窗口叫到前台，绝不再开第二个网页。
    #[cfg(windows)]
    let _instance = match instance::acquire_or_takeover(&root, restart_wait) {
        instance::Startup::Primary(guard) => guard,
        instance::Startup::Existing(url) => {
            if let Some(_url) = url {
                if !no_browser {
                    // 旧窗口可能还在启动中，稍等重试几次再放弃。
                    let mut shown = false;
                    for _ in 0..6 {
                        if instance::request_show(&root) {
                            shown = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    if !shown {
                        instance::message_box(
                            "工作台已在运行，但窗口暂时叫不出来。\n请点任务栏或托盘里的工作台图标。",
                        );
                    }
                }
            } else {
                instance::message_box(
                    "工作台已在运行，但无法获取它的地址。\n请从托盘图标打开，或关闭旧进程后重试。",
                );
            }
            return;
        }
    };

    // 只有拿到单实例锁的进程才做清理，避免第二个实例把正在恢复/导出的
    // 临时目录当成垃圾删掉。运行产物全部锁定在程序目录内。
    runtime::ensure_layout(&root);
    runtime::cleanup_startup(&root);

    let state = Arc::new(store::AppState::new(root.clone()));

    if let Some((ws, private)) = runtime::memory_snapshot() {
        api::log(
            &state,
            &format!(
                "启动内存：工作集 {} MB，私有 {} MB",
                runtime::mb(ws),
                runtime::mb(private)
            ),
        );
    }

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

    // 修复旧版同步留下的“实测记录停在旧文本、台账已是新文本”。
    // 只在异常条目还没有修改时间时按台账回填，升级后新保存的数据不会被覆盖。
    let repaired = ledger::repair_records_from_ledger(&state);
    if repaired > 0 {
        api::log(
            &state,
            &format!("已按隐患台账回填 {repaired} 条被旧同步覆盖的实测异常描述"),
        );
    }

    // 旧迁移的「来源ID」是内容哈希，不含楼栋/单位，不同单位同一句话会撞车；
    // 这里按月份+楼栋重新绑定、合并重复行、补回缺失行。只改台账，不动源记录。
    let link_fix = ledger::repair_source_links(&state);
    if link_fix.changed() {
        for d in &link_fix.details {
            api::log(&state, &format!("台账来源修复：{d}"));
        }
        api::log(&state, &link_fix.summary());
    }

    // 测试残留自检：历次自动化测试留下的项目/孤儿目录直接移入回收站。
    // 只认固定测试命名，真实数据不动；删除会写同步墓碑，另一台电脑也会跟着清掉。
    let (residue_projects, residue_orphans) = state.cleanup_test_residue();
    if !residue_projects.is_empty() || !residue_orphans.is_empty() {
        api::log(
            &state,
            &format!(
                "启动清理：测试遗留项目 {} 个、残留目录/文件 {} 个已移入回收站（可恢复）",
                residue_projects.len(),
                residue_orphans.len()
            ),
        );
    }

    // 先绑定端口，避免“检查后又被占用”的竞态
    let (listener, port_fallback) = match pick_listener(port) {
        Some(x) => x,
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
    // 指定端口被占用时不能悄悄换端口：日志留下明确记录，有界面时再弹框说明。
    // 程序自身重启（--restart-wait）时端口可能短暂处于释放中，只记日志不弹框，避免误报。
    if let Some(want) = port_fallback {
        api::log(
            &state,
            &format!(
                "警告：指定端口 {want} 已被占用，本次改用 {}。如需固定端口，请先关闭占用 {want} 的程序。",
                addr.port()
            ),
        );
    }

    #[cfg(windows)]
    if let Some(want) = port_fallback {
        if !no_browser && !restart_wait {
            instance::message_box(&format!(
                "指定的端口 {want} 已被占用。\n工作台已改用 {} 端口启动。\n如需固定使用 {want} 端口，请先关闭占用它的程序。",
                addr.port()
            ));
        }
    }
    #[cfg(windows)]
    {
        if let Err(e) = instance::write_info(&root, addr.port(), &state.token, &url) {
            api::log(&state, &format!("写入实例信息失败：{e}"));
        }
        let icon_path = instance::write_icon(&root);
        // 正常启动保证桌面快捷方式存在并指向当前程序；--no-shortcut 只给
        // 隔离测试用。帮助页的「创建桌面快捷方式」随时可强制重建。
        if !no_shortcut || create_shortcut {
            instance::ensure_desktop_shortcut(
                &root,
                icon_path.as_deref(),
                env!("CARGO_PKG_VERSION"),
                create_shortcut,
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

    // 服务让出主线程：Windows 的窗口事件循环只能在主线程创建。
    let server = {
        let st = state.clone();
        std::thread::spawn(move || web::serve(listener, st))
    };

    // 常驻内存守护：这个程序本来就是长期开着的，除了各功能不攒数据，
// 再在“确实没人用”的时候把工作集还给系统，避免任务管理器里越跑越大。
    start_memory_guard(state.clone());

    // 常驻自动同步：独立端口 + 共享密钥。即使本机没开「自动拉取」，
    // 也启动监听，方便另一台电脑来拉；不配置对端就不会主动连别人。
    // --no-sync 时完全跳过：测试实例绝不能和真实电脑自动配对。
    if no_sync {
        if test_build {
            println!("自动同步：开发/测试版已强制禁用");
        } else {
            println!("自动同步：已通过 --no-sync 禁用");
        }
    } else {
        sync2::start(state.clone());
    }

    // 默认内嵌窗口：
    //   --no-browser  完全不出界面（测试/服务模式）
    //   --no-window   仍用系统浏览器
    //   WebView2 缺失  自动回退系统浏览器
    #[cfg(windows)]
    let window_ok = if !no_browser && !no_window {
        window::run(&url, window::load_icon(), !no_tray, root.clone())
    } else {
        false
    };
    #[cfg(not(windows))]
    let window_ok = {
        let _ = no_window;
        false
    };

    // 正常关窗由 tao 内部直接结束进程，走不到这里；
    // 只有窗口/WebView2 创建失败才会返回 false，此时退回系统浏览器。
    if !no_browser && !window_ok {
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

    // 没有窗口时，主线程在这里等服务器结束（退出由 /api/admin/quit 触发）。
    let _ = server.join();
}

/// 内存守护：每 5 分钟看一次。空闲超过 15 分钟且工作集超过 200MB 时，
/// 让 Windows 把暂时不用的页换出去；每 6 小时记一条内存日志，方便回看
/// 长期运行到底有没有真涨。
///
/// 只整理“工作集”，不动正在用的数据；用户回来点一下会按需换入，
/// 不会丢状态、不会影响草稿和正在进行的同步。
fn start_memory_guard(st: Arc<store::AppState>) {
    std::thread::spawn(move || {
        let mut last_report = std::time::Instant::now();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5 * 60));
            if st.idle_secs() >= 15 * 60 && !st.heavy_task_running() {
                if let Some((ws, _)) = runtime::memory_snapshot() {
                    if runtime::mb(ws) >= 200 {
                        if let Some((before, after)) = runtime::trim_working_set() {
                            api::log(
                                &st,
                                &format!(
                                    "空闲整理内存：工作集 {} MB → {} MB",
                                    runtime::mb(before),
                                    runtime::mb(after)
                                ),
                            );
                        }
                    }
                }
            }
            if last_report.elapsed() >= std::time::Duration::from_secs(6 * 60 * 60) {
                if let Some((ws, private)) = runtime::memory_snapshot() {
                    api::log(
                        &st,
                        &format!(
                            "运行内存：工作集 {} MB，私有 {} MB",
                            runtime::mb(ws),
                            runtime::mb(private)
                        ),
                    );
                }
                last_report = std::time::Instant::now();
            }
        }
    });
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
/// 依次尝试端口：优先用户指定端口，其次 8501-8600。
/// 返回 (监听器, 指定端口失败时的端口号)，供调用方给出明确提示而不是静默换端口。
fn pick_listener(prefer: u16) -> Option<(TcpListener, Option<u16>)> {
    let mut prefer_failed = None;
    if prefer > 0 {
        match TcpListener::bind((Ipv4Addr::new(127, 0, 0, 1), prefer)) {
            Ok(l) => return Some((l, None)),
            Err(_) => prefer_failed = Some(prefer),
        }
    }
    for p in 8501..=8600 {
        if let Ok(l) = TcpListener::bind((Ipv4Addr::new(127, 0, 0, 1), p)) {
            return Some((l, prefer_failed));
        }
    }
    None
}
