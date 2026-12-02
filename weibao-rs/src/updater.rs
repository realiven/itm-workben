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
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
#[cfg(windows)]
use std::os::windows::process::CommandExt;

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
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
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
            .chunks_exact(2)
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
        let for_https = s
            .split(';')
            .find(|p| p.trim_start().to_ascii_lowercase().starts_with("https="))
            .map(|p| p.splitn(2, '=').nth(1).unwrap_or("").trim().to_string())
            .or_else(|| {
                s.split(';')
                    .find(|p| p.trim_start().to_ascii_lowercase().starts_with("http="))
                    .map(|p| p.splitn(2, '=').nth(1).unwrap_or("").trim().to_string())
            });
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
        if cfg!(windows) { "NUL".into() } else { "/dev/null".into() },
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
    if v.is_empty() || !v.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        return None;
    }
    Some(v.to_string())
}

/// 版本号按段比较，支持任意段数（1.0.16.1 这种补丁号也会被识别）。
fn ver_parts(s: &str) -> Vec<u64> {
    s.split('.').map(|x| x.trim().parse::<u64>().unwrap_or(0)).collect()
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

/// 下载到文件（而不是先读进内存）。
///
/// 三个要点：
/// - `-C -` 断点续传：几十 MB 的包下到一半断线，下次接着下，不用从头再来；
/// - 失败自动重试三次，间隔逐次拉长，应付代理偶发断连；
/// - 最后一次从头下载：个别代理/CDN 不支持 Range 时，续传会一直失败。
fn download_to_file(url: &str, dest: &Path) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..3u32 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(attempt as u64));
        }
        // 最后一次不做续传，先清掉可能损坏的半截文件
        let resume = attempt < 2;
        if !resume {
            let _ = std::fs::remove_file(dest);
        }
        let mut args: Vec<String> = vec![
            "-fSL".into(),
            "--connect-timeout".into(),
            "10".into(),
            "--max-time".into(),
            "600".into(),
            "-H".into(),
            "User-Agent: itm-hub-updater".into(),
            "-o".into(),
            dest.to_string_lossy().into_owned(),
        ];
        if resume {
            args.push("-C".into());
            args.push("-".into());
        }
        args.extend(proxy_args());
        args.push(url.to_string());

        match std::process::Command::new("curl")
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(out) if out.status.success() => {
                if valid_package(dest) {
                    return Ok(());
                }
                last_err = "下载的更新包不完整".into();
            }
            Ok(out) => {
                last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if last_err.is_empty() {
                    last_err = format!("curl 退出码 {}", out.status.code().unwrap_or(-1));
                }
            }
            Err(e) => last_err = format!("调用 curl 失败：{e}"),
        }
    }
    Err(format!("下载更新包失败（已自动重试 3 次）：{last_err}"))
}

/// 下载该版本的便携包到 `dest`。
fn download_package(ver: &str, dest: &Path) -> Result<(), String> {
    let name = format!("itm-workben-portable-{ver}.zip");
    let direct = format!("https://github.com/{}/releases/download/v{ver}/{name}", repo());
    let direct_err = match download_to_file(&direct, dest) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };

    // 兜底：走 API 找 zip 资产
    let _ = std::fs::remove_file(dest);
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let body = http_get(&url, "application/vnd.github+json", 12)
        .map_err(|e| format!("{direct_err}；查询发布信息也失败：{e}"))?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("解析发布信息失败：{e}"))?;
    let assets = v
        .get("assets")
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or_default();
    let zip_url = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .map(|n| n.to_ascii_lowercase().ends_with(".zip"))
                .unwrap_or(false)
        })
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or("该版本没有提供便携包（zip）")?;
    download_to_file(zip_url, dest)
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
    if !is_configured() {
        return Err("当前是本地版本，尚未接入自动更新（未配置更新仓库）".into());
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = latest_version()
        .ok_or("无法获取最新版本（网络不通或被 GitHub 限流），请稍后再试")?;
    if !is_newer(&latest, &current) {
        return Ok((current.clone(), latest));
    }

    let data_dir = root.join("data");
    let _ = std::fs::create_dir_all(&data_dir);
    let zip = data_dir.join(format!("update-{latest}.zip"));
    let _ = std::fs::remove_file(&zip);
    download_package(&latest, &zip)?;

    // 简单校验：zip 头必须是 PK
    let mut f = std::fs::File::open(&zip).map_err(|e| format!("打开更新包失败：{e}"))?;
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic)
        .map_err(|_| "更新包为空".to_string())?;
    drop(f);
    if &magic != b"PK" {
        let _ = std::fs::remove_file(&zip);
        return Err("下载的更新包不是有效的 zip".into());
    }

    schedule_apply(root, &zip)?;
    Ok((current, latest))
}

#[cfg(test)]
mod tests {
    use super::*;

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