//! 桌面快捷方式：原生 COM（IShellLinkW + IPersistFile），不调用 PowerShell。
//!
//! 照搬旧版 weibao-rs 的规则：只在「首次运行」「版本/程序路径变化」「用户主动点按钮」
//! 三种情况下创建或修复桌面 .lnk。早先用 PowerShell 脚本建快捷方式，每次都会拉起一个
//! 隐藏的 powershell.exe，在杀软眼里是典型的脚本宿主可疑行为；系统原生接口干净得多。
//!
//! 标记文件 data_dir/.shortcut-version：一旦写过，用户手动删掉桌面图标也不再自动补建；
//! 帮助页「创建桌面快捷方式」按钮以 force=true 走同一入口，随时可显式重建。

use std::path::{Path, PathBuf};
use windows::core::{GUID, Interface, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    IPersistFile,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, SHChangeNotify, SHGetFolderPathW, CSIDL_DESKTOPDIRECTORY, SHCNE_ID, SHCNF_FLAGS,
};

const CLSID_SHELLLINK: GUID = GUID::from_u128(0x00021401_0000_0000_C000_000000000046);
const SHORT_NAME: &str = "联齐消防工作台.lnk";
const STAMP_FILE: &str = ".shortcut-version";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 桌面目录。CSIDL_DESKTOPDIRECTORY 能跟上 OneDrive 重定向，比写死用户目录可靠。
fn desktop_dir() -> Option<PathBuf> {
    // 离屏测试钩子：把桌面重定向到临时目录，绝不碰用户真实桌面。
    if let Ok(dir) = std::env::var("ITM_SHORTCUT_DESKTOP") {
        let p = PathBuf::from(dir);
        if !p.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(&p);
            return Some(p);
        }
    }
    let mut buf = [0u16; 260];
    unsafe {
        SHGetFolderPathW(
            HWND::default(),
            CSIDL_DESKTOPDIRECTORY as i32,
            HANDLE::default(),
            0,
            &mut buf,
        )
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// 标记内容：版本 + exe 大小/修改时间 + exe 路径。任一变化都重建，
/// 避免同一版本换图标或把程序目录搬走后旧快捷方式一直指向老路径。
fn stamp_text(version: &str, exe: &Path) -> String {
    let sig = std::fs::metadata(exe)
        .ok()
        .map(|m| {
            let secs = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}-{}", m.len(), secs)
        })
        .unwrap_or_default();
    format!("{version}|{sig}|{}", exe.display())
}

/// 在桌面创建/更新快捷方式，返回是否成功。
///
/// `force=true`（用户点按钮）时无条件重建；否则只在标记缺失或内容变化时创建。
/// 失败只写日志，不弹窗、不影响启动。
pub fn ensure_desktop_shortcut(data_dir: &Path, version: &str, force: bool) -> bool {
    let Some(desktop) = desktop_dir() else {
        crate::trace("桌面快捷方式：取不到桌面目录，跳过");
        return false;
    };
    let lnk = desktop.join(SHORT_NAME);
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let stamp_path = data_dir.join(STAMP_FILE);
    let prev = std::fs::read_to_string(&stamp_path).unwrap_or_default();
    let stamp = stamp_text(version, &exe);
    // 故意不看 lnk.exists()：用户手动删掉后不再自动补建，只有点按钮才重建。
    if !force && prev.trim() == stamp {
        return true;
    }

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // S_FALSE 表示本线程已初始化，同样要配对一次 CoUninitialize。
        if !hr.is_ok() {
            crate::trace("桌面快捷方式：COM 初始化失败，跳过");
            return false;
        }

        let result = (|| -> windows::core::Result<()> {
            let link: IShellLinkW = CoCreateInstance(&CLSID_SHELLLINK, None, CLSCTX_ALL)?;
            let exe_w = wide(&exe.to_string_lossy());
            let work_w = wide(&exe.parent().unwrap_or(Path::new(".")).to_string_lossy());
            link.SetPath(PCWSTR(exe_w.as_ptr()))?;
            link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))?;
            // exe 自带图标资源（scripts/make_icon.py 嵌入），索引 0 即联齐消防图标。
            link.SetIconLocation(PCWSTR(exe_w.as_ptr()), 0)?;
            let pf: IPersistFile = link.cast()?;
            let lnk_w = wide(&lnk.to_string_lossy());
            pf.Save(PCWSTR(lnk_w.as_ptr()), true)
        })();

        CoUninitialize();

        if let Err(e) = result {
            crate::trace(&format!("桌面快捷方式：创建失败（{e:?}）"));
            return false;
        }
    }

    let _ = std::fs::write(&stamp_path, &stamp);
    // 通知资源管理器刷新；否则新图标可能还显示成旧样子。
    unsafe {
        SHChangeNotify(SHCNE_ID(134217728), SHCNF_FLAGS(0), None, None);
    }
    crate::trace(&format!("桌面快捷方式已就绪：{}", lnk.display()));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_changes_with_version_and_exe_path() {
        let exe = Path::new("C:\\itm\\itm-workben.exe");
        let a = stamp_text("1.0.5", exe);
        let b = stamp_text("1.0.6", exe);
        let c = stamp_text("1.0.5", Path::new("D:\\itm\\itm-workben.exe"));
        assert_ne!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn wide_is_nul_terminated() {
        let w = wide("联齐消防");
        assert_eq!(w.last(), Some(&0));
        assert_eq!(w.len(), 5);
    }
}
