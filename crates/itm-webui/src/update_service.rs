//! 程序内自动更新：状态快照、检查线上版本、下载→验签→安装→重启。
//!
//! 底层复用 `itm_sync::update` 的签名清单与回滚原语：
//! - 清单与签名用内置发布公钥（Ed25519）校验；
//! - 每个文件按清单里的 SHA-256 校验后才落盘；
//! - 安装后写「待确认」标记，新版本启动并确认后才删除回滚备份；
//!   新版本起不来或启动后很快异常退出，看门狗会自动回滚旧文件。

use itm_sync::update::{self, RELEASE_PUBLIC_KEY};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 默认更新源：每次发版把 manifest.txt / manifest.sig / exe / ico / dll 上传到 Release。
pub const DEFAULT_UPDATE_URL: &str =
    "https://github.com/realiven/itm-workben/releases/latest/download/";

/// 检查版本结果缓存时长：避免手动连点反复打网络（旧版曾把 GitHub 限流打满）。
const CHECK_CACHE: Duration = Duration::from_secs(120);
/// 刚查完的失败结论保留一小会儿，让前端轮询能拿到“失败”而不是立刻又触发新一轮联网。
const CHECK_RESULT_GRACE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct UpdateStatus {
    running: bool,
    phase: String,
    percent: u8,
    details: Vec<String>,
    error: String,
    latest: String,
    /// 更新包已下载安装到磁盘，但旧进程为等其他后台任务（导出/上传等）收尾而尚未退出重启。
    ready_to_restart: bool,
}

impl UpdateStatus {
    fn snapshot(&self) -> Value {
        json!({
            "running": self.running,
            "phase": self.phase,
            "percent": self.percent,
            "details": self.details,
            "error": self.error,
            "latest": self.latest,
            "ready_to_restart": self.ready_to_restart,
        })
    }
}

/// 联网查版本的即时结果：要么已有结果（Some=可达版本，None=不可达），
/// 要么已丢到后台线程继续查（界面先返回，之后轮询取结果）。
pub enum VersionCheck {
    Ready(Option<String>),
    Pending,
}

pub struct UpdateService {
    status: Mutex<Option<UpdateStatus>>,
    check_cache: Arc<Mutex<Option<(Instant, String)>>>,
    /// 最近一次后台检查完成的结果（None=失败）与完成时间。
    last_check: Arc<Mutex<Option<(Instant, Option<String>)>>>,
    /// 后台联网检查是否正在进行：防止轮询期间重复起线程。
    checking: Arc<AtomicBool>,
    update_url: String,
    /// 已经安装完成、正在等进程退出重启：防止重复点击再次下载/拉起第二个新进程。
    restarting: AtomicBool,
    /// 用户点击「取消下载」：下载循环/子进程看门立即中止并清理未完成临时文件。
    cancel: Arc<AtomicBool>,
}

impl Default for UpdateService {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateService {
    pub fn new() -> Self {
        // 测试/私有部署可用 ITM_UPDATE_URL 覆盖更新源（必须 https，本机回环例外）。
        let update_url = std::env::var("ITM_UPDATE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_UPDATE_URL.to_string());
        Self::with_url(&update_url)
    }

    pub fn with_url(update_url: &str) -> Self {
        Self {
            status: Mutex::new(None),
            check_cache: Arc::new(Mutex::new(None)),
            last_check: Arc::new(Mutex::new(None)),
            checking: Arc::new(AtomicBool::new(false)),
            update_url: update_url.trim().to_string(),
            restarting: AtomicBool::new(false),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 请求取消正在进行的更新下载（不中断已校验文件的保留；若已进入安装替换阶段则无法取消）。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 拉起新进程失败时调用：清掉“正在重启”标记，允许用户重试。
    pub fn clear_restarting(&self) {
        self.restarting
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn update_url(&self) -> &str {
        &self.update_url
    }

    /// 状态快照（前端每 500ms 轮询 `/api/update/status`）。
    pub fn status_snapshot(&self) -> Value {
        let guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            None => json!({
                "running": false,
                "phase": "",
                "percent": 0,
                "details": [],
                "error": "",
                "latest": "",
            }),
            Some(st) => st.snapshot(),
        }
    }

    /// 异步查线上版本：绝不阻塞请求线程。
    /// 有未过期的成功缓存直接返回结果；否则丢到后台线程联网，立即返回 Pending，
    /// 前端稍后再调本接口取结果（后台线程完成后写入缓存与最近结果）。
    pub fn latest_version_async(&self) -> VersionCheck {
        if let Ok(guard) = self.check_cache.lock() {
            if let Some((at, v)) = guard.as_ref() {
                if at.elapsed() < CHECK_CACHE {
                    return VersionCheck::Ready(Some(v.clone()));
                }
            }
        }
        // 已有后台检查在跑：等它完成即可，不要重复联网。
        if self.checking.load(Ordering::SeqCst) {
            return VersionCheck::Pending;
        }
        // 刚查完（含失败）：短窗口内直接返回结论，避免轮询或重试立刻又触发联网。
        if let Ok(guard) = self.last_check.lock() {
            if let Some((at, res)) = guard.as_ref() {
                if at.elapsed() < CHECK_RESULT_GRACE {
                    return VersionCheck::Ready(res.clone());
                }
            }
        }
        if self.checking.swap(true, Ordering::SeqCst) {
            return VersionCheck::Pending;
        }
        // 若上次取消的是已结束的下载，残留的 cancel=true 不应毒化本次全新的版本检查；
        // 仅在当前没有正在进行的更新下载时才清 cancel 标志（绝不打断正在跑的下载）。
        let download_running = self.status.lock().unwrap_or_else(|e| e.into_inner())
            .as_ref().map(|s| s.running).unwrap_or(false);
        if !download_running {
            self.cancel.store(false, Ordering::SeqCst);
        }
        let url = self.update_url.clone();
        let cache = self.check_cache.clone();
        let last_check = self.last_check.clone();
        let checking = self.checking.clone();
        let cancel_flag = self.cancel.clone();
        std::thread::spawn(move || {
            let result = update::fetch_latest_version_with_cancel(&url, &RELEASE_PUBLIC_KEY, &|| {
                cancel_flag.load(Ordering::SeqCst)
            }).ok();
            if let Some(v) = &result {
                if let Ok(mut guard) = cache.lock() {
                    *guard = Some((Instant::now(), v.clone()));
                }
            }
            if let Ok(mut guard) = last_check.lock() {
                *guard = Some((Instant::now(), result));
            }
            checking.store(false, Ordering::SeqCst);
        });
        VersionCheck::Pending
    }

    fn status_begin(&self) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(UpdateStatus {
            running: true,
            ..Default::default()
        });
    }

    fn status_set(&self, phase: &str, percent: u8, detail: Option<String>) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let Some(st) = guard.as_mut() else { return };
        st.phase = phase.to_string();
        st.percent = percent.min(100);
        if let Some(d) = detail {
            let d = d.trim().to_string();
            if !d.is_empty() && st.details.last() != Some(&d) {
                st.details.push(d);
                if st.details.len() > 60 {
                    let drop = st.details.len() - 60;
                    st.details.drain(0..drop);
                }
            }
        }
    }

    fn status_fail(&self, msg: &str) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.as_mut() {
            st.running = false;
            st.percent = 100;
            st.phase = "更新失败".into();
            st.error = msg.to_string();
            st.details.push(format!("✗ {msg}"));
        }
    }

    /// 标记更新已安装就绪、因存在其他活跃任务而暂缓重启；restarting 保持 true 防重复触发 apply。
    pub fn mark_pending_restart(&self, latest: &str) {
        self.restarting.store(true, Ordering::SeqCst);
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = guard.take().unwrap_or_default();
        st.running = false;
        st.percent = 100;
        st.latest = latest.to_string();
        st.ready_to_restart = true;
        st.phase = "新版本已就绪，等待其他任务完成后重启".into();
        st.error.clear();
        st.details.push(format!("✓ 新版本 v{latest} 已下载并安装，等其他后台任务收尾后再重启生效"));
        *guard = Some(st);
    }

    pub fn is_pending_restart(&self) -> bool {
        let guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|s| s.ready_to_restart).unwrap_or(false)
    }

    /// 清除「待重启」标记并恢复同步（用于用户明确暂不重启或取消重启意图时保持界面状态一致；
    /// 注意磁盘文件已是新版，下次自然重启软件即生效）。
    pub fn clear_pending_restart(&self) {
        self.restarting.store(false, Ordering::SeqCst);
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.as_mut() {
            st.ready_to_restart = false;
            st.phase = format!("新版本 v{} 已就绪（下次重启生效）", st.latest);
        }
    }

    fn status_ok(&self, latest: &str) {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.as_mut() {
            st.running = false;
            st.percent = 100;
            st.latest = latest.to_string();
        }
    }

    /// 下载、验签、安装最新版本；返回 `(当前版本, 线上版本, 是否需要重启)`。
    /// 需要重启时调用方负责拉起新进程（`spawn_new_process`）并在响应后退出
    /// （`schedule_exit`）；拉起新进程失败时要调用 `rollback_pending` 还原旧文件。
    pub fn apply(
        &self,
        root: &Path,
        current_version: &str,
    ) -> Result<(String, String, bool), String> {
        if self.restarting.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("程序正在重启以完成更新，请稍候".into());
        }
        {
            let guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().map(|s| s.running).unwrap_or(false) {
                return Err("更新正在进行中，请稍候".into());
            }
        }
        self.cancel.store(false, Ordering::SeqCst);
        self.status_begin();
        let current = current_version.to_string();
        let result = (|| -> Result<(String, String, bool), String> {
            self.status_set(
                "正在检查最新版本",
                8,
                Some("开始检查线上最新版本".into()),
            );
            let mut on_progress = |phase: &str, percent: u8, detail: Option<String>| {
                self.status_set(phase, percent, detail);
            };
            let downloaded = update::download_update_with_cancel(
                root,
                &self.update_url,
                &RELEASE_PUBLIC_KEY,
                current_version,
                &|| self.cancel.load(Ordering::SeqCst),
                &mut on_progress,
            )?;
            let Some(downloaded) = downloaded else {
                return Ok((current.clone(), current.clone(), false));
            };
            self.status_set(
                "正在安装更新",
                90,
                Some(format!("正在替换程序文件（v{}）", downloaded.version)),
            );
            let report = update::install_update(root, &downloaded.pkg_dir, &RELEASE_PUBLIC_KEY)?;
            self.status_set(
                "正在重启并替换程序",
                96,
                Some(format!(
                    "✓ 已安装 {} 个文件，正在重启程序",
                    report.files
                )),
            );
            Ok((current, downloaded.version, true))
        })();
        match &result {
            Ok((cur, latest, true)) => {
                self.restarting
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.status_ok(latest);
                self.status_set(
                    "正在重启并替换程序",
                    96,
                    Some("✓ 更新包就绪，正在重启程序".into()),
                );
                let _ = cur;
            }
            Ok((cur, latest, false)) => {
                self.status_set(
                    "已是最新版本",
                    100,
                    Some(format!("✓ 当前已是最新版本 v{cur}")),
                );
                self.status_ok(latest);
            }
            Err(e) => {
                if self.cancel.load(Ordering::SeqCst) || e.contains("已取消") {
                    // 取消属于用户主动操作：清空 error 字段，避免前端轮询把「取消」当成「更新失败」弹红框。
                    let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(st) = guard.as_mut() {
                        st.running = false;
                        st.phase = "已取消更新".into();
                        st.error.clear();
                        st.details.push("已取消更新下载；已下载的部分进度已保留，下次更新自动续传".into());
                    }
                } else {
                    self.status_fail(e);
                }
            }
        }
        result
    }
}

/// 拉起新版本进程：带 `--wait-pid <旧进程 PID>`，新进程会先等旧进程完全退出
/// （释放同步端口与数据库锁）再初始化界面和同步服务。
pub fn spawn_new_process() -> Result<(), String> {
    spawn_child_waiting_for_current()
}

/// 托盘菜单「重启」：拉起同版本新进程，等本进程退出后再初始化（不弹控制台窗口）。
pub fn spawn_restart_process() -> Result<(), String> {
    spawn_child_waiting_for_current()
}

fn spawn_child_waiting_for_current() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到当前程序路径：{e}"))?;
    let old_pid = std::process::id().to_string();
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--wait-pid").arg(old_pid);
    if let Some(parent) = exe.parent() {
        cmd.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("启动新进程失败：{e}"))
}

/// 响应返回后退出当前进程：延迟一小会儿，让 `/api/update/apply` 的响应送达前端。
pub fn schedule_exit() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(900));
        // 集成测试专用保护：测试进程里验证「待重启→触发重启」接口链路时不真退出整个测试二进制。
        if std::env::var("ITM_TEST_NO_EXIT").map(|v| v == "1").unwrap_or(false) {
            crate::trace("测试模式 ITM_TEST_NO_EXIT=1：跳过进程退出");
            return;
        }
        // 先同步删掉托盘图标再退出；直接 process::exit 会跳过 NIM_DELETE，
        // 在通知区留下一个点不动的死图标。
        crate::tray::shutdown_tray();
        crate::instance::clear_run_marker(&crate::bridge::data_dir());
        std::process::exit(0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use itm_sync::noise::StaticIdentity;
    use itm_sync::update::{encode_signature, UpdateFile, UpdateManifest, MANIFEST_FILE, SIGNATURE_FILE};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::{Read, Write};
    use std::path::PathBuf;

    fn tmpdir(tag: &str) -> PathBuf {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let root = base.join(format!("update-svc-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    /// 极简静态文件服务器：按请求次数返回后自动结束。
    fn serve_dir(dir: PathBuf, requests: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let body = fs::read(dir.join(&path)).unwrap_or_default();
                let status = if dir.join(&path).is_file() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// 构造一个用临时密钥签名的更新包目录（测试用，不走内置发布公钥）。
    fn make_pkg(
        web: &Path,
        version: &str,
        files: &[(&str, &[u8])],
    ) -> (StaticIdentity, UpdateManifest) {
        let id = StaticIdentity::from_secrets([5u8; 32], [42u8; 32]).unwrap();
        let mut entries = Vec::new();
        for (path, bytes) in files {
            let p = web.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, bytes).unwrap();
            entries.push(UpdateFile {
                path: (*path).to_string(),
                size: bytes.len() as u64,
                sha256: Sha256::digest(bytes).into(),
            });
        }
        let manifest = UpdateManifest::new(version, "stable", entries);
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        (id, manifest)
    }

    #[test]
    fn status_snapshot_defaults() {
        let svc = UpdateService::new();
        let st = svc.status_snapshot();
        assert_eq!(st["running"], false);
        assert_eq!(st["percent"], 0);
        assert!(st["details"].as_array().unwrap().is_empty());
    }

    #[test]
    fn fetch_latest_version_reads_signed_manifest() {
        let root = tmpdir("fetch");
        let web = root.join("web");
        fs::create_dir_all(&web).unwrap();
        let (id, _m) = make_pkg(&web, "1.2.3", &[("app.exe", b"new")]);
        let (url, server) = serve_dir(web.clone(), 2);
        let v = update::fetch_latest_version(&url, &id.ed25519_public).unwrap();
        server.join().unwrap();
        assert_eq!(v, "1.2.3");
        // 错误公钥必须拒绝（验签失败）。
        let (url2, server2) = serve_dir(web, 2);
        let err = update::fetch_latest_version(&url2, &[0u8; 32]).unwrap_err();
        server2.join().unwrap();
        assert!(err.contains("签名") || err.contains("验签") || err.contains("公钥"), "{err}");
    }

    #[test]
    fn apply_downloads_and_installs_new_version() {
        let root = tmpdir("apply");
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("app.exe"), b"old-exe").unwrap();
        let web = root.join("web");
        fs::create_dir_all(&web).unwrap();
        let (id, _m) = make_pkg(&web, "9.9.9", &[("app.exe", b"new-exe")]);
        let (url, server) = serve_dir(web, 3); // manifest + sig + 1 file
        // 直接用底层原语验证 状态/进度 语义：这里用临时公钥，不经 UpdateService 的固定公钥。
        let svc = UpdateService::new();
        let mut progress = |phase: &str, percent: u8, detail: Option<String>| {
            svc.status_begin();
            svc.status_set(phase, percent, detail);
        };
        let downloaded =
            update::download_update_with_progress(&app, &url, &id.ed25519_public, "1.0.0", &mut progress)
                .unwrap()
                .unwrap();
        server.join().unwrap();
        assert_eq!(downloaded.version, "9.9.9");
        let report = update::install_update(&app, &downloaded.pkg_dir, &id.ed25519_public).unwrap();
        assert_eq!(report.version, "9.9.9");
        assert_eq!(fs::read(app.join("app.exe")).unwrap(), b"new-exe");
        assert_eq!(update::pending_version(&app).as_deref(), Some("9.9.9"));
        // 新版本启动确认后清掉待确认标记。
        let msg = update::confirm_update(&app, "9.9.9").unwrap().unwrap();
        assert!(msg.contains("9.9.9"));
        assert!(update::pending_version(&app).is_none());
    }

    /// 真实网络检查（手动跑）：验证内置更新源（含镜像回退）能取到已签名的最新版本号。
    /// `cargo test -p itm-webui --lib real_release_manifest -- --ignored --nocapture`
    #[test]
    #[ignore = "需要真实网络"]
    fn real_release_manifest_is_reachable() {
        let sources = update::candidate_sources(DEFAULT_UPDATE_URL);
        assert!(sources.len() >= 2, "应包含直连与镜像候选");
        let v = update::fetch_latest_version(DEFAULT_UPDATE_URL, &RELEASE_PUBLIC_KEY)
            .expect("应能取到线上版本号");
        assert!(!v.is_empty());
        println!("线上版本：v{v}");
    }

    /// 真实网络下载（手动跑）：从内置更新源下载完整更新包并校验哈希。
    /// `cargo test -p itm-webui --lib real_release_package -- --ignored --nocapture`
    #[test]
    #[ignore = "需要真实网络且会下载约 10MB"]
    fn real_release_package_downloads_and_verifies() {
        let root = tmpdir("real-download");
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        let mut phases = Vec::new();
        let downloaded = update::download_update_with_progress(
            &app,
            DEFAULT_UPDATE_URL,
            &RELEASE_PUBLIC_KEY,
            "0.9.0",
            &mut |phase, pct, _detail| phases.push(format!("{pct}% {phase}")),
        )
        .expect("下载应成功")
        .expect("应发现比 0.9.0 新的版本");
        assert!(!downloaded.version.is_empty());
        let pkg = update::load_package(&downloaded.pkg_dir, &RELEASE_PUBLIC_KEY).unwrap();
        assert_eq!(pkg.version, downloaded.version);
        assert!(phases.iter().any(|p| p.contains("正在下载更新包")), "{phases:?}");
        println!("下载并校验成功：v{}（{} 个文件）", pkg.version, pkg.files.len());
    }

    #[test]
    fn apply_up_to_date_reports_no_restart() {
        let root = tmpdir("uptodate");
        let app = root.join("app");
        fs::create_dir_all(&app).unwrap();
        let web = root.join("web");
        fs::create_dir_all(&web).unwrap();
        let (id, _m) = make_pkg(&web, "1.0.0", &[("app.exe", b"same")]);
        let (url, server) = serve_dir(web, 2);
        let mut progress = |_: &str, _: u8, _: Option<String>| {};
        let downloaded =
            update::download_update_with_progress(&app, &url, &id.ed25519_public, "1.0.0", &mut progress)
                .unwrap();
        server.join().unwrap();
        assert!(downloaded.is_none());
    }

    #[test]
    fn pending_restart_state_transitions_and_reentry_guard() {
        let svc = UpdateService::with_url("http://127.0.0.1:1/nonexistent");
        assert!(!svc.is_pending_restart(), "初始不应处于待重启");
        svc.mark_pending_restart("9.9.9");
        assert!(svc.is_pending_restart());
        let st = svc.status_snapshot();
        assert_eq!(st["ready_to_restart"], true);
        assert_eq!(st["running"], false);
        assert_eq!(st["latest"], "9.9.9");
        assert_eq!(st["error"], "");
        assert!(st["phase"].as_str().unwrap_or("").contains("就绪"));

        // 待重启/重启保护期间再次 apply 必须被拒绝，不会重复下载或覆盖已安装文件。
        let root = tmpdir("pending-guard");
        let err = svc.apply(&root, "1.0.0").expect_err("待重启状态不得重复 apply");
        assert!(err.contains("正在重启"), "应提示正在重启: {err}");

        svc.clear_pending_restart();
        assert!(!svc.is_pending_restart(), "清除后不再处于待重启");
    }
}
