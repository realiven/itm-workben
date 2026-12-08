//! 自动更新：从 GitHub Releases 下载便携包，解压后替换程序文件并重启。
//!
//! 为什么下载整包（zip）而不是单个 exe：
//! Release 里如果同时挂一个裸 exe，用户很容易手滑单独下载、放到别处运行，
//! 结果在新位置新建一套空数据、以为数据丢了。只发整包可以逼着走“解压覆盖”这条路。
//! 更新时也解包，只替换 exe / ico / 文档，**绝不动 data 目录**。
//!
//! 全流程只用系统自带能力：curl 下载、PowerShell 解压与替换。

use serde_json::Value;
use std::io::Read;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 更新源仓库（owner/repo）。
///
/// 优先级：运行期环境变量 > 编译期环境变量 > 内置占位值。
/// 编译期那一层让 CI（GitHub Actions）可以把真实仓库地址直接编进 exe，
/// 用户机器上不需要再配任何东西。
fn repo() -> String {
    if let Ok(v) = std::env::var("ITM_UPDATE_REPO") {
        if !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    option_env!("ITM_UPDATE_REPO")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| PLACEHOLDER_REPO.to_string())
}

/// 内置占位值：还没建仓库时编译出来的 exe 会带着它。
const PLACEHOLDER_REPO: &str = "OWNER/itm-hub";

/// 更新源是否已经配置成真实仓库。
///
/// 没配置时不该去请求 GitHub（只会得到 404），也不该让界面误报「已是最新版本」，
/// 而应明确告诉用户「当前是本地版本，未接入更新」。
pub fn is_configured() -> bool {
    is_valid_repo(&repo())
}

/// 判断 `owner/repo` 形式的仓库串是否可用（纯函数，便于单测）。
fn is_valid_repo(r: &str) -> bool {
    let r = r.trim();
    if r.eq_ignore_ascii_case(PLACEHOLDER_REPO) || r.starts_with("OWNER/") {
        return false;
    }
    let mut parts = r.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) => {
            !owner.is_empty()
                && !name.is_empty()
                && !owner.contains(' ')
                && !name.contains(' ')
                && !name.ends_with(".git")
        }
        _ => false,
    }
}

/// 读取 Windows 系统代理（IE/系统设置里那个），形如 `http://127.0.0.1:7877`。
///
/// 为什么要自己读：curl 只认 `HTTP_PROXY`/`HTTPS_PROXY` 环境变量，**不读系统代理**。
/// 用户通常只在系统设置里开了代理（Clash/V2Ray 之类），于是浏览器能上网、
/// 程序内「检查更新」却一直超时——这正是之前“点了没反应”“误报已是最新”的根因之一。
#[cfg(windows)]
fn system_proxy() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_SZ,
    };
    let sub = crate::instance::wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut hkey: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) };
    if rc != 0 {
        return None;
    }

    let read_str = |name: &str| -> Option<String> {
        let n = crate::instance::wide(name);
        let mut ty: u32 = 0;
        let mut size: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != 0 || ty != REG_SZ || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut size,
            )
        };
        if rc != 0 {
            return None;
        }
        let u16s: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        Some(String::from_utf16_lossy(&u16s))
    };

    let enabled = {
        let n = crate::instance::wide("ProxyEnable");
        let mut ty: u32 = 0;
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                &mut val as *mut u32 as *mut u8,
                &mut size,
            )
        };
        rc == 0 && ty == REG_DWORD && val != 0
    };

    let server = read_str("ProxyServer");
    unsafe { RegCloseKey(hkey) };

    if !enabled {
        return None;
    }
    let mut s = server?;
    // 有些配置写成 `http=host:port;https=host:port`
    if s.contains('=') {
        let lower = s.to_ascii_lowercase();
        let for_https = if let Some(v) = lower.strip_prefix("https=") {
            Some(v.trim().to_string())
        } else {
            lower.strip_prefix("http=").map(|v| v.trim().to_string())
        };
        s = for_https?;
    }
    if s.is_empty() {
        return None;
    }
    if !s.contains("://") {
        s = format!("http://{s}");
    }
    Some(s)
}

#[cfg(not(windows))]
fn system_proxy() -> Option<String> {
    None
}

/// 给 curl 拼上代理参数（显式环境变量优先，其次系统代理）。
fn proxy_args() -> Vec<String> {
    let env = std::env::var("HTTPS_PROXY")
        .or_else(|_| std::env::var("https_proxy"))
        .or_else(|_| std::env::var("HTTP_PROXY"))
        .or_else(|_| std::env::var("http_proxy"))
        .ok()
        .filter(|v| !v.trim().is_empty());
    match env.or_else(system_proxy) {
        Some(p) => vec!["--proxy".to_string(), p],
        None => Vec::new(),
    }
}

fn http_get(url: &str, accept: &str, max_time: u32) -> Result<Vec<u8>, String> {
    let mut args: Vec<String> = vec![
        "-sSL".into(),
        "--connect-timeout".into(),
        "6".into(),
        "--max-time".into(),
        max_time.to_string(),
        "-H".into(),
        format!("Accept: {accept}"),
        "-H".into(),
        "User-Agent: itm-hub-updater".into(),
    ];
    args.extend(proxy_args());
    args.push(url.to_string());

    let out = std::process::Command::new("curl")
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("调用 curl 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "请求失败：{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(out.stdout)
}

/// 线上版本查询结果缓存：(查询时刻, 版本号)。
///
/// 只缓存成功结果，查询失败不缓存——否则网络恢复后用户再点「检查更新」
/// 还会读到失败结论。两分钟的窗口足够挡掉同一标签页里连续多次点击。
static LATEST_CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);

// ==================== 更新过程状态（给界面显示阶段与明细） ====================

/// 更新过程中的阶段与明细。`/api/update/apply` 是同步阻塞的（下载几百 KB 到
/// 十几 MB 再解压替换），前端只能看到“在跑”，看不到卡在哪一步。这里把每个
/// 阶段和逐项结果记下来，前端边轮询边把进度和明细显示出来。
#[derive(Default)]
struct UpdateStatus {
    running: bool,
    /// 阶段说明，如“正在下载更新包（1.2 MB / 3.4 MB）”。
    phase: String,
    /// 0-100；进入“重启”阶段后保持 95，等新进程起来再收尾。
    percent: u8,
    /// 逐项明细，最多保留最近 60 条。
    details: Vec<String>,
    /// 失败的说明（成功时为空）。
    error: String,
    /// 完成的版本号（成功后填线上版本）。
    latest: String,
}

static UPDATE_STATUS: Mutex<Option<UpdateStatus>> = Mutex::new(None);

fn status_lock() -> std::sync::MutexGuard<'static, Option<UpdateStatus>> {
    UPDATE_STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

/// 开始一次更新，清空上一轮状态。
fn status_begin() {
    let mut guard = status_lock();
    *guard = Some(UpdateStatus {
        running: true,
        ..Default::default()
    });
}

/// 设置阶段与百分比，并可附带一条明细。
fn status_set(phase: &str, percent: u8, detail: Option<String>) {
    let mut guard = status_lock();
    let Some(st) = guard.as_mut() else { return };
    st.phase = phase.to_string();
    st.percent = percent.min(100);
    if let Some(d) = detail {
        if !d.trim().is_empty() && st.details.last() != Some(&d) {
            st.details.push(d);
            if st.details.len() > 60 {
                let drop = st.details.len() - 60;
                st.details.drain(0..drop);
            }
        }
    }
}

fn status_fail(msg: &str) {
    let mut guard = status_lock();
    if let Some(st) = guard.as_mut() {
        st.running = false;
        st.percent = 100;
        st.phase = "更新失败".into();
        st.error = msg.to_string();
        st.details.push(format!("✗ {msg}"));
    }
}

fn status_ok(latest: &str) {
    let mut guard = status_lock();
    if let Some(st) = guard.as_mut() {
        st.running = false;
        st.percent = 100;
        st.latest = latest.to_string();
    }
}

/// 给前端看的更新状态快照。
pub fn status_snapshot() -> Value {
    let guard = status_lock();
    match guard.as_ref() {
        None => serde_json::json!({
            "running": false,
            "phase": "",
            "percent": 0,
            "details": [],
            "error": "",
            "latest": "",
        }),
        Some(st) => serde_json::json!({
            "running": st.running,
            "phase": st.phase,
            "percent": st.percent,
            "details": st.details,
            "error": st.error,
            "latest": st.latest,
        }),
    }
}

/// 查询线上最新版本号，失败会自动重试。
///
/// 两条路：先走 API（信息全），失败再走 releases/latest 的重定向。
/// 为什么要第二条：GitHub API 对匿名请求按 IP 限流（每小时 60 次），
/// 同一网络下多台电脑/多次点“检查更新”很容易被限，返回 403；
/// 而 releases/latest 是普通网页跳转，不限流，从跳转后的地址就能读出 tag。
///
/// 为什么整轮再试一次：办公楼网络/代理常有瞬时抖动，单次失败并不代表
/// 真的连不上。以前失败就报错、用户得手点好几次才能更新，就是这里只试了一次。
pub fn latest_version() -> Option<String> {
    if !is_configured() {
        return None;
    }
    for attempt in 0..2 {
        if let Some(v) = latest_via_api() {
            return Some(v);
        }
        if let Some(v) = latest_via_redirect() {
            return Some(v);
        }
        // 第二轮前稍等，给代理/网络一个恢复的窗口
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(900));
        }
    }
    None
}

/// 带缓存的最新版本查询：成功结果在 `max_age` 内直接复用。
///
/// 界面里的存活探测（watchServer）过去每 4 秒打一次 `/api/version`，
/// 每打一次就去请求 GitHub，一小时能打出几百次，远超匿名 API 的 60 次限额，
/// 于是「检查更新」十有八九撞上 403——这是“点好几次才成功”的根因。
/// 现在存活探测只读本地版本，真正的联网检查才有缓存兜底。
pub fn latest_version_cached(max_age: Duration) -> Option<String> {
    if let Ok(guard) = LATEST_CACHE.lock() {
        if let Some((at, v)) = guard.as_ref() {
            if at.elapsed() < max_age {
                return Some(v.clone());
            }
        }
    }
    let v = latest_version()?;
    if let Ok(mut guard) = LATEST_CACHE.lock() {
        *guard = Some((Instant::now(), v.clone()));
    }
    Some(v)
}

fn latest_via_api() -> Option<String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let body = http_get(&url, "application/vnd.github+json", 12).ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    let tag = v.get("tag_name").and_then(|x| x.as_str())?;
    Some(tag.trim_start_matches('v').to_string())
}

/// 从 `https://github.com/OWNER/REPO/releases/latest` 的最终跳转地址里取 tag。
fn latest_via_redirect() -> Option<String> {
    let url = format!("https://github.com/{}/releases/latest", repo());
    let mut args: Vec<String> = vec![
        "-sS".into(),
        "--connect-timeout".into(),
        "6".into(),
        "--max-time".into(),
        "12".into(),
        "-o".into(),
        if cfg!(windows) {
            "NUL".into()
        } else {
            "/dev/null".into()
        },
        "-w".into(),
        "%{url_effective}".into(),
        "-L".into(),
    ];
    args.extend(proxy_args());
    args.push(url);
    let out = std::process::Command::new("curl")
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let final_url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tag = final_url.rsplit('/').find(|s| !s.is_empty())?;
    let v = tag.trim_start_matches('v');
    if v.is_empty()
        || !v
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
    {
        return None;
    }
    Some(v.to_string())
}

/// 版本号按段比较，支持任意段数（1.0.16.1 这种补丁号也会被识别）。
fn ver_parts(s: &str) -> Vec<u64> {
    s.split('.')
        .map(|x| x.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    let a = ver_parts(latest);
    let b = ver_parts(current);
    for i in 0..a.len().max(b.len()) {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 便携包至少几百 KB，太小的多半是错误页。
const MIN_PACKAGE_SIZE: u64 = 200_000;

fn valid_package(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() > MIN_PACKAGE_SIZE)
        .unwrap_or(false)
}

/// 一个可用的下载通道。直连/自己的代理走 GitHub 原地址；镜像走公共加速前缀。
#[derive(Clone, Debug)]
struct DownloadSource {
    label: String,
    url: String,
    proxy: Option<String>,
    /// 直连或自己的代理 = 可信；第三方镜像必须校验 SHA256 才能用。
    trusted: bool,
}

/// 公共 GitHub 加速镜像。都可能被投毒，因此只有拿到官方 SHA256 时才启用。
const MIRRORS: [(&str, &str); 3] = [
    ("ghfast", "https://ghfast.top/"),
    ("gh-proxy", "https://gh-proxy.com/"),
    ("ghproxy.net", "https://ghproxy.net/"),
];

/// 版本发布信息：下载地址 + 官方 SHA256（GitHub API 的 asset digest）。
struct ReleaseMeta {
    version: String,
    zip_name: String,
    zip_url: String,
    digest: Option<String>,
}

impl ReleaseMeta {
    fn direct(version: &str) -> Self {
        let zip_name = format!("itm-workben-portable-{version}.zip");
        let zip_url = format!(
            "https://github.com/{}/releases/download/v{version}/{zip_name}",
            repo()
        );
        Self {
            version: version.to_string(),
            zip_name,
            zip_url,
            digest: None,
        }
    }
}

/// 从 GitHub API 取最新版本的资产信息，包含官方 SHA256。
/// API 请求很小（几百字节），通常比下载包快得多；拿不到就退回只做直连。
fn release_meta() -> Option<ReleaseMeta> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let body = http_get(&url, "application/vnd.github+json", 12).ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    let tag = v.get("tag_name").and_then(|x| x.as_str())?;
    let version = tag.trim_start_matches('v').to_string();
    let zip_name = format!("itm-workben-portable-{version}.zip");
    let assets = v.get("assets").and_then(|a| a.as_array())?;
    let asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(zip_name.as_str()))?;
    let zip_url = asset
        .get("browser_download_url")
        .and_then(|u| u.as_str())?
        .to_string();
    let digest = asset
        .get("digest")
        .and_then(|d| d.as_str())
        .map(|d| d.trim_start_matches("sha256:").to_ascii_lowercase())
        .filter(|d| d.len() == 64);
    Some(ReleaseMeta {
        version,
        zip_name,
        zip_url,
        digest,
    })
}

/// 计算文件的 SHA256（小写十六进制）。用系统自带的 certutil，
/// 不引入额外 crate；解析失败再回退 PowerShell。
fn sha256_file(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if let Ok(out) = std::process::Command::new("certutil")
            .arg("-hashfile")
            .arg(path)
            .arg("SHA256")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let t: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                    if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Some(t.to_ascii_lowercase());
                    }
                }
            }
        }
        let script = format!(
            "(Get-FileHash -LiteralPath {} -Algorithm SHA256).Hash",
            ps_quote(path.to_string_lossy().as_ref())
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let hash = String::from_utf8_lossy(&out.stdout)
            .trim()
            .to_ascii_lowercase();
        if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            Some(hash)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn fmt_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_048_576.0 {
        format!("{:.1} MB/s", bytes_per_sec / 1_048_576.0)
    } else {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    }
}

/// 探测本机常见代理端口（Clash/V2Ray 等）。只在没读到系统代理时调用：
/// 有些用户代理软件开着、但没开“系统代理”，程序读不到，直连又慢。
#[cfg(windows)]
fn local_proxy_candidates(already: Option<&str>) -> Vec<String> {
    use std::net::{SocketAddr, TcpStream};
    let mut out = Vec::new();
    for port in [7890u16, 7891, 7877, 1080, 10808, 2080] {
        if let Some(p) = already {
            if p.contains(&format!(":{port}")) {
                continue;
            }
        }
        let addr: SocketAddr = match format!("127.0.0.1:{port}").parse() {
            Ok(a) => a,
            Err(_) => continue,
        };
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            out.push(format!("http://127.0.0.1:{port}"));
            if out.len() >= 2 {
                break;
            }
        }
    }
    out
}

#[cfg(not(windows))]
fn local_proxy_candidates(_already: Option<&str>) -> Vec<String> {
    Vec::new()
}

/// 整理候选下载源：直连 → 系统代理 → 本机代理端口 → 镜像。
/// 镜像只在拿到官方 SHA256 时启用，避免第三方投毒。
fn build_sources(zip_url: &str, has_digest: bool) -> Vec<DownloadSource> {
    let mut out = vec![DownloadSource {
        label: "GitHub 直连".into(),
        url: zip_url.to_string(),
        proxy: None,
        trusted: true,
    }];
    let sys = system_proxy();
    if let Some(p) = sys.clone() {
        out.push(DownloadSource {
            label: "系统代理".into(),
            url: zip_url.to_string(),
            proxy: Some(p),
            trusted: true,
        });
    }
    for p in local_proxy_candidates(sys.as_deref()) {
        let port = p.rsplit(':').next().unwrap_or("").to_string();
        out.push(DownloadSource {
            label: format!("本机代理 {port}"),
            url: zip_url.to_string(),
            proxy: Some(p),
            trusted: true,
        });
    }
    if has_digest {
        for (name, prefix) in MIRRORS {
            out.push(DownloadSource {
                label: format!("镜像 {name}"),
                url: format!("{prefix}{zip_url}"),
                proxy: None,
                trusted: false,
            });
        }
    }
    out
}

/// 下载前 64KB 测速；返回字节/秒。失败返回 None。
fn probe_source(src: &DownloadSource, http1: bool) -> Option<f64> {
    let mut args: Vec<String> = vec![
        "-sSL".into(),
        "-o".into(),
        if cfg!(windows) {
            "NUL".into()
        } else {
            "/dev/null".into()
        },
        "-r".into(),
        "0-65535".into(),
        "--connect-timeout".into(),
        "4".into(),
        "--max-time".into(),
        "6".into(),
        "-w".into(),
        "%{http_code} %{speed_download} %{size_download}".into(),
    ];
    if http1 {
        args.push("--http1.1".into());
    }
    if let Some(p) = &src.proxy {
        args.push("--proxy".into());
        args.push(p.clone());
    }
    args.push(src.url.clone());
    let out = std::process::Command::new("curl")
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut it = text.split_whitespace();
    let code: u16 = it.next()?.parse().ok()?;
    let speed: f64 = it.next()?.parse().ok()?;
    let size: u64 = it.next()?.parse().ok()?;
    if (code == 200 || code == 206) && size >= 16_384 && speed > 0.0 {
        Some(speed)
    } else {
        None
    }
}

/// 并行测速，按速度从高到低排序；不可用的源排在最后（仍会尝试，
/// 兜底“镜像不支持 Range、但完整下载可用”的情况）。
fn rank_sources(sources: Vec<DownloadSource>) -> Vec<(DownloadSource, Option<f64>)> {
    let mut results: Vec<(DownloadSource, Option<f64>)> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = sources
            .into_iter()
            .map(|s| {
                scope.spawn(move || {
                    let speed = probe_source(&s, false).or_else(|| {
                        // 跨境丢包时 HTTP/2 多路复用有时反而更差，直连/代理再试一次 1.1。
                        if s.trusted {
                            probe_source(&s, true)
                        } else {
                            None
                        }
                    });
                    (s, speed)
                })
            })
            .collect();
        for h in handles {
            if let Ok(r) = h.join() {
                results.push(r);
            }
        }
    });
    results.sort_by(|a, b| {
        // 可信源（直连/自己的代理）给一点加权：速度接近时优先用它，
        // 减少把整包交给第三方镜像的机会。差距大时仍按实际速度选更快的。
        let score = |r: &(DownloadSource, Option<f64>)| match r.1 {
            Some(s) => {
                let w = if r.0.trusted { 1.4 } else { 1.0 };
                s * w
            }
            None => -1.0,
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results
}

/// 从单个源下载完整包（失败自动重试）。进度按已写入文件的体积上报。
fn download_from_source(src: &DownloadSource, dest: &Path, attempts: u32) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..attempts.max(1) {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        // 换源/重试都从头下：不同源之间不能续传，半截文件一律清掉。
        let _ = std::fs::remove_file(dest);
        let mut args: Vec<String> = vec![
            "-fSL".into(),
            "--connect-timeout".into(),
            "8".into(),
            "--max-time".into(),
            "600".into(),
            // 低于 16KB/s 持续 10 秒就放弃这个源，换下一个。
            // 否则一个半死的镜像会把更新卡到几分钟。
            "--speed-limit".into(),
            "16384".into(),
            "--speed-time".into(),
            "10".into(),
            "-H".into(),
            "User-Agent: itm-hub-updater".into(),
            "-o".into(),
            dest.to_string_lossy().into_owned(),
        ];
        if let Some(p) = &src.proxy {
            args.push("--proxy".into());
            args.push(p.clone());
        }
        args.push(src.url.clone());

        let child = std::process::Command::new("curl")
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();
        match child {
            Ok(mut ch) => {
                let mut last_tenth = 0u64;
                let mut wait_err = String::new();
                loop {
                    match ch.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => {
                            if let Ok(meta) = std::fs::metadata(dest) {
                                let bytes = meta.len();
                                let tenth = bytes / (256 * 1024);
                                if tenth > last_tenth {
                                    last_tenth = tenth;
                                    let mb = bytes as f64 / 1_048_576.0;
                                    status_set(
                                        &format!("正在从{}下载（已下载 {mb:.1} MB）", src.label),
                                        20 + (bytes / (8 * 1024 * 1024)).min(35) as u8,
                                        Some(format!("{}：已下载 {mb:.1} MB", src.label)),
                                    );
                                }
                            }
                            std::thread::sleep(Duration::from_millis(300));
                        }
                        Err(e) => {
                            let _ = ch.kill();
                            wait_err = format!("等待下载进程失败：{e}");
                            break;
                        }
                    }
                }
                if !wait_err.is_empty() {
                    last_err = wait_err;
                    continue;
                }
                let out = ch.wait_with_output().ok();
                match out {
                    Some(o) if o.status.success() => {
                        if valid_package(dest) {
                            let mb = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0) as f64
                                / 1_048_576.0;
                            status_set(
                                "更新包下载完成",
                                55,
                                Some(format!("✓ {}：下载完成（{mb:.1} MB）", src.label)),
                            );
                            return Ok(());
                        }
                        last_err = "下载的更新包不完整".into();
                    }
                    Some(o) => {
                        last_err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                        if last_err.is_empty() {
                            last_err = format!("curl 退出码 {}", o.status.code().unwrap_or(-1));
                        }
                    }
                    None => last_err = "无法读取下载进程输出".into(),
                }
            }
            Err(e) => last_err = format!("调用 curl 失败：{e}"),
        }
    }
    Err(last_err)
}

/// 下载便携包：先并行测速挑选最快通道，再下载并用官方 SHA256 校验。
/// 某个源下载失败或校验不过，自动换下一个；全部失败才报错。
fn download_package(meta: &ReleaseMeta, dest: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(dest);
    let sources = build_sources(&meta.zip_url, meta.digest.is_some());
    if meta.digest.is_none() {
        status_set(
            "只使用官方通道",
            16,
            Some("未取到官方 SHA256，为安全起见不使用第三方镜像".into()),
        );
    }
    status_set(
        "正在测试下载通道",
        18,
        Some(format!(
            "{}：共 {} 个候选通道，正在测速",
            meta.zip_name,
            sources.len()
        )),
    );
    let ranked = rank_sources(sources);
    for (src, speed) in &ranked {
        let desc = match speed {
            Some(s) => format!("{}：{}", src.label, fmt_speed(*s)),
            None => format!("{}：测速失败", src.label),
        };
        status_set("正在测试下载通道", 19, Some(desc));
    }

    let mut last_err = String::new();
    for (src, _) in ranked {
        status_set(
            &format!("正在从{}下载更新包", src.label),
            20,
            Some(format!("开始从{}下载", src.label)),
        );
        match download_from_source(&src, dest, 2) {
            Ok(()) => {
                if let Some(expected) = &meta.digest {
                    status_set("正在校验更新包", 58, Some("正在计算 SHA256…".into()));
                    match sha256_file(dest) {
                        Some(got) if &got == expected => {
                            status_set(
                                "更新包校验通过",
                                62,
                                Some("✓ SHA256 校验通过（与 GitHub 官方一致）".into()),
                            );
                            return Ok(());
                        }
                        Some(got) => {
                            let _ = std::fs::remove_file(dest);
                            status_set(
                                "校验失败，正在换源",
                                30,
                                Some(format!(
                                    "✗ {} 的包 SHA256 不匹配（{}…），已丢弃",
                                    src.label,
                                    &got[..got.len().min(8)]
                                )),
                            );
                            last_err = format!("{} 的更新包 SHA256 校验失败", src.label);
                            continue;
                        }
                        None => {
                            let _ = std::fs::remove_file(dest);
                            status_set(
                                "校验失败，正在换源",
                                30,
                                Some(format!("✗ {} 的包无法计算 SHA256，已丢弃", src.label)),
                            );
                            last_err = format!("{} 的更新包无法校验", src.label);
                            continue;
                        }
                    }
                } else {
                    return Ok(());
                }
            }
            Err(e) => {
                let _ = std::fs::remove_file(dest);
                status_set(
                    "下载失败，正在换源",
                    25,
                    Some(format!("✗ {}：{}", src.label, e)),
                );
                last_err = format!("{}：{e}", src.label);
            }
        }
    }
    Err(format!(
        "所有下载通道都失败（已尝试直连、代理和镜像）：{last_err}"
    ))
}

/// 写一个 PowerShell 脚本：等旧进程退出 → 解压 → 覆盖程序等文件 → 启动新程序。
/// 关键点：**只覆盖 exe / dll / ico / 文档，绝不碰 data、outputs、backups**。
/// `WebView2Loader.dll` 必须一起覆盖：内嵌窗口的 exe 缺少它连启动都启动不了，
/// 而 1.0.24 及更早的目录里没有这个文件。
fn schedule_apply(root: &Path, zip_path: &Path) -> Result<(), String> {
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    let cur_s = ps_quote(&cur.to_string_lossy());
    let root_s = ps_quote(&root.to_string_lossy());
    let zip_s = ps_quote(&zip_path.to_string_lossy());
    let dest_s = ps_quote(&format!("{}\\staging", root.to_string_lossy()));

    let ps = format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$log = Join-Path {root_s} 'data\update.log'
function Log($m) {{ Add-Content -LiteralPath $log -Value ((Get-Date -Format 'HH:mm:ss') + '  ' + $m) -Encoding utf8 }}
Log '=== start update ==='

# 等旧进程真正退出（进程句柄释放后才能覆盖 exe）
$target = {cur_s}
for ($i = 0; $i -lt 60; $i++) {{
  $p = Get-Process -Name 'itm-workben' -ErrorAction SilentlyContinue
  if (-not $p) {{ break }}
  Start-Sleep -Milliseconds 400
}}
Log ('wait done, remaining processes=' + ((Get-Process -Name 'itm-workben' -ErrorAction SilentlyContinue | Measure-Object).Count))

$stage = {dest_s}
if (Test-Path -LiteralPath $stage) {{ Remove-Item -LiteralPath $stage -Recurse -Force }}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
try {{
  Expand-Archive -LiteralPath {zip_s} -DestinationPath $stage -Force
}} catch {{
  Log ('unzip failed: ' + $_.Exception.Message)
  # 更新没成功也要把原来的程序拉起来，不能把用户晾在“程序已关闭”上
  Start-Process -FilePath $target -WorkingDirectory {root_s}
  exit 1
}}
$src = $stage
$exeProbe = Get-ChildItem -LiteralPath $stage -Filter 'itm-workben.exe' -Recurse -File | Select-Object -First 1
if ($exeProbe) {{ $src = $exeProbe.DirectoryName }}
$newExe = Join-Path $src 'itm-workben.exe'
if (-not (Test-Path -LiteralPath $newExe)) {{
  Log 'no exe in package'
  Start-Process -FilePath $target -WorkingDirectory {root_s}
  exit 1
}}
Log ('new exe size=' + (Get-Item -LiteralPath $newExe).Length)

# 先放 WebView2Loader.dll 再换 exe：新 exe 依赖它，缺了会直接报“找不到模块”。
# 顺序很重要——DLL 没到位就换 exe，等于把用户更新成一个打不开的程序。
$newDll = Join-Path $src 'WebView2Loader.dll'
if (Test-Path -LiteralPath $newDll) {{
  Copy-Item -LiteralPath $newDll -Destination (Join-Path {root_s} 'WebView2Loader.dll') -Force
  Log 'WebView2Loader.dll copied'
}} else {{
  Log 'WARN: package has no WebView2Loader.dll'
}}

# 覆盖 exe：目标可能在退出瞬间仍被占用，重试若干次
$replaced = $false
for ($i = 0; $i -lt 20; $i++) {{
  try {{
    Copy-Item -LiteralPath $newExe -Destination $target -Force -ErrorAction Stop
    $replaced = $true
    break
  }} catch {{
    Log ('replace attempt ' + ($i+1) + ' failed: ' + $_.Exception.Message)
    Start-Sleep -Milliseconds 500
  }}
}}
if (-not $replaced) {{
  Log 'replace exe failed, giving up'
  Remove-Item -LiteralPath $stage -Recurse -Force
  Start-Process -FilePath $target -WorkingDirectory {root_s}
  exit 1
}}
Log ('target size after replace=' + (Get-Item -LiteralPath $target).Length)

# 其余文档：有就覆盖，没有也不影响
foreach ($f in @('itm-workben.ico','README.md','USER-GUIDE.md','启动说明.txt')) {{  $from = Join-Path $src $f
  if (Test-Path -LiteralPath $from) {{
    Copy-Item -LiteralPath $from -Destination (Join-Path {root_s} $f) -Force
  }}
}}

Remove-Item -LiteralPath $stage -Recurse -Force
Remove-Item -LiteralPath {zip_s} -Force
Log '=== update done, starting new version ==='
Start-Process -FilePath $target -WorkingDirectory {root_s}
"#,
        root_s = root_s,
        cur_s = cur_s,
        dest_s = dest_s,
        zip_s = zip_s,
    );

    let script_path = root.join("data").join("apply_update.ps1");
    // 必须写 UTF-8 BOM：Windows PowerShell 5.1 对无 BOM 的脚本按系统 ANSI 代码页解析，
    // 脚本里的中文（日志文案）会被拆成乱码字节，直接把语法搞崩、脚本根本跑不起来。
    let mut bytes = Vec::with_capacity(ps.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(ps.as_bytes());
    std::fs::write(&script_path, bytes).map_err(|e| format!("写入更新脚本失败：{e}"))?;
    std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script_path.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动更新脚本失败：{e}"))?;
    Ok(())
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 下载并安装最新版本；返回 (当前版本, 线上版本)。
pub fn apply(root: &Path) -> Result<(String, String), String> {
    let res = apply_inner(root);
    match &res {
        Ok((cur, latest)) => {
            if latest != cur {
                // 真正的升级：脚本已排好，马上会退出重启。
                status_set(
                    "正在重启并替换程序",
                    95,
                    Some("✓ 更新包就绪，正在重启程序".into()),
                );
            } else {
                status_set(
                    "已是最新版本",
                    100,
                    Some(format!("✓ 当前已是最新版本 v{cur}")),
                );
                status_ok(latest);
            }
        }
        Err(e) => status_fail(e),
    }
    res
}

fn apply_inner(root: &Path) -> Result<(String, String), String> {
    status_begin();
    status_set("正在检查最新版本", 8, Some("开始检查线上最新版本".into()));
    if !is_configured() {
        return Err("当前是本地版本，尚未接入自动更新（未配置更新仓库）".into());
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    // 一次 API 请求同时拿版本号和资产 SHA256；拿不到就退回旧逻辑（只做直连）。
    let meta_opt = release_meta();
    let latest = meta_opt
        .as_ref()
        .map(|m| m.version.clone())
        .or_else(latest_version)
        .ok_or("无法获取最新版本（网络不通或被 GitHub 限流），请稍后再试")?;
    let meta = meta_opt
        .filter(|m| m.version == latest)
        .unwrap_or_else(|| ReleaseMeta::direct(&latest));
    status_set(
        "已获取线上版本",
        15,
        Some(format!("当前 v{current}，线上 v{latest}")),
    );
    if !is_newer(&latest, &current) {
        return Ok((current.clone(), latest));
    }

    let data_dir = root.join("data");
    let _ = std::fs::create_dir_all(&data_dir);
    let zip = data_dir.join(format!("update-{latest}.zip"));
    let _ = std::fs::remove_file(&zip);
    download_package(&meta, &zip)?;

    // 简单校验：zip 头必须是 PK
    status_set("正在校验更新包", 62, Some("开始校验更新包完整性".into()));
    let mut f = std::fs::File::open(&zip).map_err(|e| format!("打开更新包失败：{e}"))?;
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic)
        .map_err(|_| "更新包为空".to_string())?;
    drop(f);
    if &magic != b"PK" {
        let _ = std::fs::remove_file(&zip);
        return Err("下载的更新包不是有效的 zip".into());
    }
    status_set("更新包校验通过", 68, Some("✓ 更新包校验通过".into()));

    status_set(
        "正在安排替换程序文件",
        78,
        Some("正在安排解压与替换（只换程序与文档，data 数据原样保留）".into()),
    );
    schedule_apply(root, &zip)?;
    status_set(
        "替换脚本已就绪",
        88,
        Some("✓ 替换脚本已就绪，即将重启".into()),
    );
    Ok((current, latest))
}

#[cfg(test)]
mod tests {
    /// 这几个测试共用全局 UPDATE_STATUS，并行跑会互相覆盖，统一串行。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    use super::*;

    #[test]
    fn mirrors_are_only_enabled_with_official_digest() {
        let url = "https://github.com/o/r/releases/download/v1.0.0/pkg.zip";
        let without = build_sources(url, false);
        assert_eq!(without[0].label, "GitHub 直连");
        assert!(
            !without.iter().any(|s| s.label.starts_with("镜像")),
            "没有官方 SHA256 时不能启用第三方镜像：{without:?}"
        );

        let with = build_sources(url, true);
        let mirrors: Vec<_> = with
            .iter()
            .filter(|s| s.label.starts_with("镜像"))
            .collect();
        assert_eq!(mirrors.len(), MIRRORS.len());
        for m in &mirrors {
            assert!(m.url.ends_with(url), "镜像地址应拼在原地址前：{}", m.url);
        }
    }

    #[test]
    fn direct_release_url_matches_asset_name() {
        let m = ReleaseMeta::direct("1.2.3");
        assert_eq!(m.zip_name, "itm-workben-portable-1.2.3.zip");
        assert!(m.zip_url.ends_with(&format!("/v1.2.3/{}", m.zip_name)));
        assert!(m.zip_url.starts_with("https://github.com/"));
        assert!(m.digest.is_none());
    }

    #[test]
    fn sha256_matches_known_vector() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!(
            "itm_sha_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(b"abc").unwrap();
        }
        let got = sha256_file(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            got.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn speed_formatting_is_readable() {
        assert_eq!(fmt_speed(320.0 * 1024.0), "320 KB/s");
        assert_eq!(fmt_speed(1.5 * 1_048_576.0), "1.5 MB/s");
    }

    #[test]
    #[ignore = "需要真实网络；手动跑：ITM_UPDATE_REPO=realiven/itm-workben cargo test --release downloads_real_release -- --ignored --nocapture"]
    fn downloads_real_release_and_verifies_digest() {
        let meta = release_meta().expect("拿不到发布信息（检查网络或 ITM_UPDATE_REPO）");
        assert!(meta.digest.is_some(), "GitHub API 应返回 sha256 digest");
        status_begin();
        let dir = std::env::temp_dir().join(format!("itm_dl_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("pkg.zip");
        download_package(&meta, &dest).expect("多源下载失败");
        if let Some(details) = status_snapshot()["details"].as_array() {
            for d in details {
                println!("{}", d.as_str().unwrap_or(""));
            }
        }
        assert!(valid_package(&dest), "下载的包应大于最小体积");
        assert_eq!(
            sha256_file(&dest).as_deref(),
            meta.digest.as_deref(),
            "下载包 SHA256 必须与 GitHub 官方一致"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_tracks_phase_percent_and_details() {
        let _g = serial();
        status_begin();
        let s = status_snapshot();
        assert_eq!(s["running"], true);
        assert_eq!(s["percent"], 0);

        status_set("正在下载更新包", 30, Some("已下载 1.0 MB".into()));
        status_set("正在下载更新包", 45, Some("已下载 2.0 MB".into()));
        // 完全相同的明细不重复记录，避免轮询时同一句刷屏。
        status_set("正在下载更新包", 45, Some("已下载 2.0 MB".into()));
        let s = status_snapshot();
        assert_eq!(s["phase"], "正在下载更新包");
        assert_eq!(s["percent"], 45);
        assert_eq!(s["details"].as_array().unwrap().len(), 2, "{s}");

        status_ok("9.9.9");
        let s = status_snapshot();
        assert_eq!(s["running"], false);
        assert_eq!(s["percent"], 100);
        assert_eq!(s["latest"], "9.9.9");
        assert_eq!(s["error"], "");
    }

    #[test]
    fn status_failure_sets_error_and_stops() {
        let _g = serial();
        status_begin();
        status_fail("下载更新包失败");
        let s = status_snapshot();
        assert_eq!(s["running"], false);
        assert_eq!(s["percent"], 100);
        assert_eq!(s["error"], "下载更新包失败");
        let details = s["details"].as_array().unwrap();
        assert!(
            details
                .iter()
                .any(|d| d.as_str().unwrap_or("").starts_with('✗')),
            "{s}"
        );
    }

    #[test]
    fn status_details_are_capped() {
        let _g = serial();
        status_begin();
        for i in 0..120 {
            status_set("下载中", 30, Some(format!("分块 {i}")));
        }
        let s = status_snapshot();
        assert_eq!(
            s["details"].as_array().unwrap().len(),
            60,
            "明细应只保留最近 60 条"
        );
    }

    #[test]
    fn placeholder_repo_is_not_configured() {
        assert!(!is_valid_repo(PLACEHOLDER_REPO));
        assert!(!is_valid_repo("OWNER/itm-hub"));
        assert!(!is_valid_repo("  OWNER/itm-hub  "));
    }

    #[test]
    fn real_repo_is_configured() {
        assert!(is_valid_repo("someuser/itm-hub"));
        assert!(is_valid_repo("org-name/repo_name"));
        assert!(is_valid_repo("a/b"));
    }

    #[test]
    fn malformed_repo_is_rejected() {
        for bad in [
            "",
            "   ",
            "itm-hub",
            "too/many/parts",
            "/missing-owner",
            "missing-name/",
            "has space/repo",
            "user/repo.git",
        ] {
            assert!(!is_valid_repo(bad), "应判定为无效仓库：{bad:?}");
        }
    }

    #[test]
    fn version_comparison_handles_multi_digit_segments() {
        assert!(is_newer("1.4.0", "1.3.9"));
        assert!(is_newer("1.3.10", "1.3.9"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.3.0", "1.3.0"));
        assert!(!is_newer("1.2.9", "1.3.0"));
        assert!(is_newer("1.0.16.1", "1.0.16"));
        assert!(!is_newer("1.0.16", "1.0.16.1"));
    }

    #[test]
    fn package_name_matches_ci_output() {
        // CI 产出 itm-workben-portable-<ver>.zip；更新器按同样规则拼名字，
        // 两边必须一致，否则自动更新会 404。
        let name = format!("itm-workben-portable-{}.zip", "1.0.2");
        assert_eq!(name, "itm-workben-portable-1.0.2.zip");
    }

    #[test]
    fn ps_quote_escapes_single_quote() {
        assert_eq!(ps_quote("a'b"), "'a''b'");
    }
}
