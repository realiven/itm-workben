//! 单实例与实例信息文件（Windows）。

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows_sys::Win32::System::Threading::CreateMutexW;

#[derive(Clone, Serialize, Deserialize)]
pub struct InstanceInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub url: String,
}

pub enum Startup {
    Primary(InstanceGuard),
    Existing(Option<String>),
}

pub struct InstanceGuard {
    handle: HANDLE,
    info_path: PathBuf,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.info_path);
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

fn info_path(root: &Path) -> PathBuf {
    root.join(".instance.json")
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn mutex_name(root: &Path) -> String {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let hash = fnv1a(canon.to_string_lossy().as_bytes());
    format!("Local\\itm-hub-{hash:016x}")
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn try_acquire(root: &Path) -> Option<InstanceGuard> {
    let name = wide(&mutex_name(root));
    unsafe {
        SetLastError(0);
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard {
            handle,
            info_path: info_path(root),
        })
    }
}

fn wait_acquire(root: &Path, timeout: Duration) -> Option<InstanceGuard> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(g) = try_acquire(root) {
            return Some(g);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn read_info(root: &Path) -> Option<InstanceInfo> {
    let text = fs::read_to_string(info_path(root)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 端口是否仍有服务在监听。用来区分“旧实例还在跑”和“强杀后留下的死记录”。
fn port_alive(port: u16) -> bool {
    let Ok(addr) = format!("127.0.0.1:{port}").parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
}

/// 让已经运行的实例把内嵌窗口显示到前台。
///
/// 用于“第二次双击 exe”：新进程意识到已有实例，就把旧窗口叫出来，
/// 而不是再开一个浏览器标签页。返回 false 表示对方没有窗口（旧版本）
/// 或请求失败，调用方应回退到系统浏览器。
pub fn request_show(root: &Path) -> bool {
    let Some(info) = read_info(root) else {
        return false;
    };
    let addr: SocketAddr = match format!("127.0.0.1:{}", info.port).parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET /api/admin/show?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        info.token
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.contains("200") && text.contains("\"ok\":true")
}

fn request_quit(info: &InstanceInfo) -> bool {
    let addr: SocketAddr = match format!("127.0.0.1:{}", info.port).parse() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(180)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "GET /api/admin/quit?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        info.token
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.contains("200") && text.contains("\"ok\":true")
}

pub fn acquire_or_takeover(root: &Path, restart_wait: bool) -> Startup {
    if let Some(guard) = try_acquire(root) {
        return Startup::Primary(guard);
    }

    // 托盘“重启”：新进程由旧进程拉起，只需等旧进程释放互斥量，不能反过来请求旧进程退出。
    if restart_wait {
        if let Some(guard) = wait_acquire(root, Duration::from_secs(20)) {
            return Startup::Primary(guard);
        }
        return Startup::Existing(read_info(root).map(|i| i.url));
    }

    if let Some(info) = read_info(root) {
        if request_quit(&info) {
            if let Some(guard) = wait_acquire(root, Duration::from_secs(10)) {
                return Startup::Primary(guard);
            }
        }
        // 请求退出失败、端口也连不上：多半是强杀后留下的死记录。
        // 清掉记录并自愈，避免下次启动被导向一个打不开的地址。
        if !port_alive(info.port) {
            let _ = fs::remove_file(info_path(root));
            if let Some(guard) = try_acquire(root) {
                return Startup::Primary(guard);
            }
        }
        return Startup::Existing(Some(info.url));
    }

    if let Some(guard) = wait_acquire(root, Duration::from_secs(3)) {
        return Startup::Primary(guard);
    }
    Startup::Existing(None)
}

pub fn write_info(root: &Path, port: u16, token: &str, url: &str) -> std::io::Result<()> {
    let info = InstanceInfo {
        pid: std::process::id(),
        port,
        token: token.to_string(),
        url: url.to_string(),
    };
    let value = serde_json::to_value(&info)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    crate::store::AppState::write_json_atomic(&info_path(root), &value)
}

pub fn write_icon(root: &Path) -> Option<PathBuf> {
    let p = root.join("itm-workben.ico");
    if let Ok(meta) = fs::metadata(&p) {
        if meta.len() == crate::assets::APP_ICON.len() as u64 {
            return Some(p);
        }
    }
    fs::write(&p, crate::assets::APP_ICON).ok().map(|_| p)
}

// ---------- 桌面快捷方式（原生 COM，不调用 PowerShell） ----------
//
// 为什么要自己调 COM：早先用 PowerShell 脚本建快捷方式，每次启动都会拉起一个
// 隐藏的 powershell.exe，这是杀软眼里非常典型的可疑行为（脚本宿主 + 隐藏窗口）。
// 直接用 IShellLinkW + IPersistFile 是系统原生接口，行为干净得多。
//
// 规则：第一次运行创建；程序版本变了以后第一次运行也创建（覆盖旧的，指向新程序）。

const CLSID_SHELLLINK: GUID = GUID {
    data1: 0x00021401,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELLLINKW: GUID = GUID {
    data1: 0x000214F9,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSISTFILE: GUID = GUID {
    data1: 0x0000010b,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
// IShellLinkW 继承 IUnknown（3 个槽）后的方法顺序：
// 3 GetPath / 4 GetIDList / 5 SetIDList / 6 GetDescription / 7 SetDescription
// 8 GetWorkingDirectory / 9 SetWorkingDirectory / 10 GetArguments / 11 SetArguments
// 12 GetHotkey / 13 SetHotkey / 14 GetShowCmd / 15 SetShowCmd
// 16 GetIconLocation / 17 SetIconLocation / 18 SetRelativePath / 19 Resolve / 20 SetPath
const VTBL_SET_PATH: usize = 20;
const VTBL_SET_WORKDIR: usize = 9;
const VTBL_SET_ICON: usize = 17;
// IPersistFile：IPersist 的 GetClassID 是槽 3，IsDirty=4，Load=5，Save=6
const VTBL_PERSIST_SAVE: usize = 6;

fn shortcut_path(root: &Path) -> Option<PathBuf> {
    // 用 CSIDL_DESKTOPDIRECTORY 取桌面（含 OneDrive 重定向的情况也能对上）
    let desktop = desktop_dir()?;
    let _ = root;
    Some(desktop.join("联齐消防工作台.lnk"))
}

fn desktop_dir() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Shell::{SHGetFolderPathW, CSIDL_DESKTOPDIRECTORY};
    let mut buf = [0u16; 260];
    unsafe {
        let hr = SHGetFolderPathW(std::ptr::null_mut(), CSIDL_DESKTOPDIRECTORY as i32, std::ptr::null_mut(), 0, buf.as_mut_ptr());
        if hr < 0 {
            return None;
        }
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// 保证桌面快捷方式存在且指向当前程序。
/// `version` 变化时会覆盖重建；首次运行也会创建。
pub fn ensure_desktop_shortcut(root: &Path, icon: Option<&Path>, version: &str) {
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    let Some(lnk) = shortcut_path(root) else { return };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };

    // 版本标记文件：记录上次创建快捷方式时的版本，用于判断“更新后首次运行”
    let stamp = root.join("data").join(".shortcut-version");
    let prev = fs::read_to_string(&stamp).unwrap_or_default();
    let need = !lnk.exists() || prev.trim() != version;
    if !need {
        return;
    }

    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let created = hr >= 0; // S_OK / S_FALSE 都表示本次已初始化，需要配对反初始化
        if hr < 0 {
            return;
        }

        let mut link: *mut core::ffi::c_void = std::ptr::null_mut();
        let ok = CoCreateInstance(
            &CLSID_SHELLLINK,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_ISHELLLINKW,
            &mut link,
        ) >= 0;

        if ok && !link.is_null() {
            let vtbl = *(link as *mut *const usize);
            let set_path: extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_PATH));
            let set_workdir: extern "system" fn(*mut core::ffi::c_void, *const u16) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_WORKDIR));
            let set_icon: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                std::mem::transmute(*vtbl.add(VTBL_SET_ICON));

            let exe_w = wide(&exe.to_string_lossy());
            let dir_w = wide(&root.to_string_lossy());
            let icon_w = wide(&icon.unwrap_or(&exe).to_string_lossy());
            set_path(link, exe_w.as_ptr());
            set_workdir(link, dir_w.as_ptr());
            set_icon(link, icon_w.as_ptr(), 0);

            // 通过 IPersistFile 存盘
            let mut pf: *mut core::ffi::c_void = std::ptr::null_mut();
            if QueryInterface(link, &IID_IPERSISTFILE, &mut pf) >= 0 && !pf.is_null() {
                let pvtbl = *(pf as *mut *const usize);
                let save: extern "system" fn(*mut core::ffi::c_void, *const u16, i32) -> i32 =
                    std::mem::transmute(*pvtbl.add(VTBL_PERSIST_SAVE));
                let lnk_w = wide(&lnk.to_string_lossy());
                if save(pf, lnk_w.as_ptr(), 1) >= 0 {
                    let _ = fs::write(&stamp, version);
                }
                Release(pf);
            }
            Release(link);
        }

        if created {
            CoUninitialize();
        }
    }
}

/// 手写 QueryInterface / Release（windows-sys 不带 COM 包装宏）
#[allow(non_snake_case)]
unsafe fn QueryInterface(
    obj: *mut core::ffi::c_void,
    iid: &GUID,
    out: *mut *mut core::ffi::c_void,
) -> i32 {
    let vtbl = *(obj as *mut *const usize);
    let f: extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32 = std::mem::transmute(*vtbl.add(0));
    f(obj, iid, out)
}

#[allow(non_snake_case)]
unsafe fn Release(obj: *mut core::ffi::c_void) {
    let vtbl = *(obj as *mut *const usize);
    let f: extern "system" fn(*mut core::ffi::c_void) -> u32 =
        std::mem::transmute(*vtbl.add(2));
    f(obj);
}

pub fn message_box(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK,
    };
    let title = wide("联齐消防工作台");
    let body = wide(text);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
