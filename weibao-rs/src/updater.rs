//! 自动更新：从 GitHub Releases 检查并下载新版本 exe。
//! 只替换程序，不改 data 目录；旧数据由 store 的迁移逻辑兼容。

use serde_json::Value;
use std::io::Read;
use std::path::Path;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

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

fn http_get(url: &str, accept: &str) -> Result<Vec<u8>, String> {
    let out = std::process::Command::new("curl")
        .args(["-sSL", "--connect-timeout", "8", "--max-time", "30", "-H", &format!("Accept: {accept}"), "-H", "User-Agent: itm-hub-updater", url])
        .creation_flags(crate::browser::CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("调用 curl 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!("请求失败：{}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(out.stdout)
}
pub fn latest_version() -> Option<String> {
    if !is_configured() {
        return None;
    }
    // 两条路：先走 API（信息全），失败再走 releases/latest 的重定向。
    // 为什么要第二条：GitHub API 对匿名请求按 IP 限流（每小时 60 次），
    // 同一网络下多台电脑/多次点“检查更新”很容易被限，返回 403；
    // 而 releases/latest 是普通网页跳转，不限流，从跳转后的地址就能读出 tag。
    if let Some(v) = latest_via_api() {
        return Some(v);
    }
    latest_via_redirect()
}

fn latest_via_api() -> Option<String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let body = http_get(&url, "application/vnd.github+json").ok()?;
    let v: Value = serde_json::from_slice(&body).ok()?;
    let tag = v.get("tag_name").and_then(|x| x.as_str())?;
    Some(tag.trim_start_matches('v').to_string())
}

/// 从 `https://github.com/OWNER/REPO/releases/latest` 的最终跳转地址里取 tag。
/// 跳转后形如 `.../releases/tag/v1.0.1`，取最后一段去掉开头的 v。
fn latest_via_redirect() -> Option<String> {
    let url = format!("https://github.com/{}/releases/latest", repo());
    let out = std::process::Command::new("curl")
        .args([
            "-sS",
            "--connect-timeout",
            "8",
            "--max-time",
            "30",
            "-o",
            // Windows 上写 NUL 走空设备；非 Windows 用 /dev/null
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "-w",
            "%{url_effective}",
            "-L",
            &url,
        ])
        .creation_flags(crate::browser::CREATE_NO_WINDOW)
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

fn ver_tuple(s: &str) -> (u64, u64, u64) {
    let mut it = s.split('.').map(|x| x.parse::<u64>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    ver_tuple(latest) > ver_tuple(current)
}
/// 从 Release 资产里挑出「程序本体」的下载地址。
/// 优先与当前程序文件名完全一致；否则取第一个 .exe，但排除安装包（setup/install）。
fn pick_exe_asset<'a>(assets: &'a [Value], cur_name: Option<&str>) -> Option<&'a Value> {
    fn asset_name(a: &Value) -> String {
        a.get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    }
    assets
        .iter()
        .find(|a| cur_name.map(|c| asset_name(a) == c).unwrap_or(false))
        .or_else(|| {
            assets.iter().find(|a| {
                let n = asset_name(a);
                n.ends_with(".exe") && !n.contains("setup") && !n.contains("install")
            })
        })
}

pub fn download_latest(dest: &Path) -> Result<(), String> {
    // 首选：直接从 releases/latest/download/<文件名> 下载（普通下载跳转，不受 API 限流）。
    let ver = latest_version().ok_or("无法获取最新版本号（网络不通或被 GitHub 限流）")?;
    let direct = format!(
        "https://github.com/{}/releases/download/v{ver}/itm-workben.exe",
        repo()
    );
    if let Ok(data) = http_get(&direct, "application/octet-stream") {
        if data.len() > 100_000 {
            std::fs::write(dest, &data).map_err(|e| format!("写入新版本失败：{e}"))?;
            return Ok(());
        }
    }

    // 兜底：走 API 列表挑资产（万一直接地址的名字变了）。
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let body = http_get(&url, "application/vnd.github+json")?;
    let v: Value = serde_json::from_slice(&body).map_err(|e| format!("解析发布信息失败：{e}"))?;
    let assets = v.get("assets").and_then(|a| a.as_array()).cloned().unwrap_or_default();
    // Release 里可能同时有「程序本体」和「安装包」两个 .exe，
    // 必须挑程序本体，否则自更新会把安装包当成新程序替换，替换后就打不开了。
    let cur_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase()));
    let exe_url = pick_exe_asset(&assets, cur_name.as_deref())
        .and_then(|a| a.get("browser_download_url"))
        .and_then(|u| u.as_str())
        .ok_or("该版本没有提供程序 exe")?;
    let data = http_get(exe_url, "application/octet-stream")?;
    if data.len() < 100_000 {
        return Err("下载的文件不完整".into());
    }
    std::fs::write(dest, &data).map_err(|e| format!("写入新版本失败：{e}"))?;
    Ok(())
}
pub fn schedule_replace_and_restart(root: &Path, new_exe: &Path) -> Result<(), String> {
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    let cur_s = cur.to_string_lossy().replace('\'', "''");
    let new_s = new_exe.to_string_lossy().replace('\'', "''");
    let root_s = root.to_string_lossy().replace('\'', "''");
    let ps = format!("$ErrorActionPreference='SilentlyContinue'; Start-Sleep -Milliseconds 1500; Move-Item -LiteralPath '{new_s}' -Destination '{cur_s}' -Force; Start-Process -FilePath '{cur_s}' -WorkingDirectory '{root_s}'");
    let script_path = root.join("data").join("apply_update.ps1");
    std::fs::write(&script_path, ps).map_err(|e| format!("写入更新脚本失败：{e}"))?;
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-File", &script_path.to_string_lossy()])
        .creation_flags(crate::browser::CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动更新脚本失败：{e}"))?;
    Ok(())
}

pub fn apply(root: &Path) -> Result<(String, String), String> {
    if !is_configured() {
        return Err("当前是本地版本，尚未接入自动更新（未配置更新仓库）".into());
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    let latest = latest_version().ok_or("无法获取最新版本（请检查网络或仓库配置）")?;
    if !is_newer(&latest, &current) {
        return Ok((current.clone(), latest));
    }
    let tmp = root.join("data").join("update-new.exe");
    download_latest(&tmp)?;
    let mut f = std::fs::File::open(&tmp).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 2];
    f.read_exact(&mut buf).map_err(|_| "下载的文件为空".to_string())?;
    schedule_replace_and_restart(root, &tmp)?;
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
    }

    #[test]
    fn exe_asset_selection_prefers_program_over_installer() {
        let assets = vec![
            serde_json::json!({"name": "itm-workben-setup-1.0.0.exe", "browser_download_url": "u-setup"}),
            serde_json::json!({"name": "itm-workben.exe", "browser_download_url": "u-app"}),
            serde_json::json!({"name": "SHA256SUMS.txt", "browser_download_url": "u-sums"}),
        ];
        // 精确命中程序名
        let a = pick_exe_asset(&assets, Some("itm-workben.exe")).unwrap();
        assert_eq!(a["browser_download_url"], "u-app");
        // 即使当前名字未知，也不能挑安装包
        let b = pick_exe_asset(&assets, None).unwrap();
        assert_eq!(b["browser_download_url"], "u-app");
        // 只有安装包时宁可返回空，也不能拿它去替换自身
        let only_setup = vec![serde_json::json!({"name": "itm-workben-setup-1.0.0.exe", "browser_download_url": "x"})];
        assert!(pick_exe_asset(&only_setup, None).is_none());
    }
}