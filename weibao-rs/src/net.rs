//! 异地组网：把 Tailscale 的安装、登录、状态读取全部包进程序里。
//!
//! 用户视角只有一步：点「开启异地同步」。程序自己下载安装 Tailscale
//! （管理员授权一次）、拉起浏览器登录一次（用邮箱即可），之后每次开机
//! 自动恢复，不用再管。
//!
//! 为什么必须借 Tailscale：两台电脑不在同一个网络里，必须先有一个
//! 双方都认识的固定虚拟地址。这属于操作系统级网络驱动，没法塞进单个 exe。

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MSI_URL: &str = "https://pkgs.tailscale.com/stable/tailscale-setup-latest-amd64.msi";

fn app_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Clone, Default)]
pub struct NetStatus {
    pub installed: bool,
    pub running: bool,
    /// "Running" / "NeedsLogin" / "Stopped" / "NoState"
    pub backend_state: String,
    pub ip: String,
    pub hostname: String,
    /// (虚拟地址, 电脑名, 是否在线)
    pub peers: Vec<(String, String, bool)>,
    /// 空闲 / 下载安装包 / 正在安装 / 等待登录 / 已连接 / 失败
    pub phase: String,
    pub error: String,
    pub login_url: String,
    pub busy: bool,
}

fn state_slot() -> &'static Mutex<NetStatus> {
    static S: OnceLock<Mutex<NetStatus>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(NetStatus {
        phase: "未开启".to_string(),
        ..Default::default()
    }))
}

fn with_state<F: FnOnce(&mut NetStatus)>(f: F) {
    let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut s);
}

/// 本机状态缓存：前端每 2 秒轮询，不能每次都拉起 tailscale.exe。
fn cache() -> &'static Mutex<(Instant, NetStatus)> {
    static C: OnceLock<Mutex<(Instant, NetStatus)>> = OnceLock::new();
    C.get_or_init(|| Mutex::new((Instant::now() - Duration::from_secs(60), NetStatus::default())))
}

#[cfg(windows)]
fn no_window(cmd: &mut Command) -> &mut Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
fn no_window(cmd: &mut Command) -> &mut Command {
    cmd
}

pub fn tailscale_path() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    // 有的机器把 Tailscale 装到用户目录，退回到 PATH 查找。
    let out = no_window(Command::new("where").arg("tailscale.exe"))
        .output()
        .ok()?;
    if out.status.success() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = text.lines().next() {
            let p = PathBuf::from(line.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 读取 `tailscale status --json`，解析本机地址和同账号设备。
pub fn query() -> NetStatus {
    let mut st = NetStatus::default();
    let Some(exe) = tailscale_path() else {
        return st;
    };
    st.installed = true;
    let out = no_window(Command::new(exe).args(["status", "--json"]))
        .output()
        .ok();
    let Some(out) = out else {
        st.error = "无法运行 Tailscale".into();
        return st;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = match serde_json::from_str(text.trim()) {
        Ok(v) => v,
        Err(_) => {
            st.error = "Tailscale 返回的数据无法解析，可能还没启动完成".into();
            return st;
        }
    };
    st.backend_state = v
        .get("BackendState")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    st.running = st.backend_state == "Running";
    if let Some(me) = v.get("Self") {
        if let Some(ips) = me.get("TailscaleIPs").and_then(|x| x.as_array()) {
            if let Some(ip) = ips.first().and_then(|x| x.as_str()) {
                st.ip = ip.to_string();
            }
        }
        st.hostname = me
            .get("HostName")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
    }
    if let Some(peers) = v.get("Peer").and_then(|x| x.as_object()) {
        for (_, p) in peers {
            let ip = p
                .get("TailscaleIPs")
                .and_then(|x| x.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if ip.is_empty() {
                continue;
            }
            let name = p
                .get("HostName")
                .and_then(|x| x.as_str())
                .unwrap_or("设备")
                .to_string();
            let online = p.get("Online").and_then(|x| x.as_bool()).unwrap_or(false);
            st.peers.push((ip.to_string(), name, online));
        }
    }
    st
}

fn cached_query() -> NetStatus {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    if c.0.elapsed() < Duration::from_secs(3) {
        return c.1.clone();
    }
    let fresh = query();
    *c = (Instant::now(), fresh.clone());
    fresh
}

/// 前端展示用：把实时状态和后台线程的阶段（下载/安装/等待登录）合并。
pub fn status() -> NetStatus {
    let live = cached_query();
    let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let backend_state = live.backend_state.clone();
    s.installed = live.installed;
    s.running = live.running;
    s.backend_state = live.backend_state;
    s.ip = live.ip;
    s.hostname = live.hostname;
    s.peers = live.peers;
    if s.phase.is_empty() {
        s.phase = if live.running {
            "已连接".into()
        } else if live.installed {
            "等待登录".into()
        } else {
            "未开启".into()
        };
    }
    // 后台任务结束后自动把阶段落到实际状态，避免界面一直停在“正在安装”。
    if !s.busy {
        if live.running {
            s.phase = "已连接".into();
        } else if live.installed && backend_state == "NeedsLogin" {
            s.phase = "等待登录".into();
        } else if live.installed {
            s.phase = "已安装，等待开启".into();
        }
    }
    s
}

pub fn status_json() -> Value {
    let s = status();
    serde_json::json!({
        "installed": s.installed,
        "running": s.running,
        "backend_state": s.backend_state,
        "ip": s.ip,
        "hostname": s.hostname,
        "peers": s.peers.iter().map(|(ip, name, online)| serde_json::json!({
            "ip": ip, "name": name, "online": online, "addr": format!("{ip}:17878")
        })).collect::<Vec<_>>(),
        "phase": s.phase,
        "error": s.error,
        "login_url": s.login_url,
        "busy": s.busy,
    })
}

/// 给自动发现用：同账号下所有在线设备的虚拟地址。
pub fn tailscale_peer_ips() -> Vec<String> {
    cached_query()
        .peers
        .into_iter()
        .filter(|(_, _, online)| *online)
        .map(|(ip, _, _)| ip)
        .collect()
}

/// 点「开启异地同步」后的后台流程：检测 → 下载安装 → 登录。
pub fn start_setup() {
    {
        let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner());
        if s.busy {
            return;
        }
        s.busy = true;
        s.error.clear();
        s.login_url.clear();
        s.phase = "检查组网组件".into();
    }
    std::thread::spawn(move || {
        let result = (|| -> Result<(), String> {
            if tailscale_path().is_none() {
                install_tailscale()?;
            }
            // 安装完成后 Tailscale 服务要几秒才起来。
            for _ in 0..20 {
                let st = query();
                if !st.backend_state.is_empty() && st.backend_state != "NoState" {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            let st = query();
            if !st.running {
                with_state(|s| s.phase = "等待登录".into());
                login()?;
            }
            Ok(())
        })();
        let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner());
        s.busy = false;
        match result {
            Ok(()) => {
                s.phase = "已连接".into();
                s.error.clear();
                crate::sync2::kick();
            }
            Err(e) => {
                s.phase = "失败".into();
                s.error = e;
            }
        }
    });
}

fn install_tailscale() -> Result<(), String> {
    let dir = app_root().join("data").join(".sync");
    let _ = std::fs::create_dir_all(&dir);
    let msi = dir.join("tailscale-setup.msi");
    // 已经下过就直接用，避免每次重装都重新拉 50MB。
    let need_download = std::fs::metadata(&msi)
        .map(|m| m.len() < 30 * 1024 * 1024)
        .unwrap_or(true);
    if need_download {
        with_state(|s| {
            s.phase = "正在下载组网组件（约 50MB）".into();
            s.error.clear();
        });
        let _ = std::fs::remove_file(&msi);
        let curl = r"C:\Windows\System32\curl.exe";
        let mut cmd;
        if PathBuf::from(curl).is_file() {
            cmd = Command::new(curl);
            cmd.args([
                "-L",
                "--fail",
                "--retry",
                "3",
                "--connect-timeout",
                "20",
                "--max-time",
                "900",
                "-o",
            ])
            .arg(&msi)
            .arg(MSI_URL);
        } else {
            // 极老的 Win10 没有 curl.exe，退回 PowerShell。
            cmd = Command::new("powershell");
            cmd.args(["-NoProfile", "-Command"])
                .arg(format!(
                    "Invoke-WebRequest -Uri '{}' -OutFile '{}'",
                    MSI_URL,
                    msi.display()
                ));
        }
        let out = no_window(&mut cmd).output().map_err(|e| {
            format!("无法启动下载程序：{e}；请检查网络后重试")
        })?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "下载组网组件失败：{}。请检查网络后重试",
                msg.lines().next().unwrap_or("网络不通")
            ));
        }
    }
    if std::fs::metadata(&msi).map(|m| m.len()).unwrap_or(0) < 30 * 1024 * 1024 {
        return Err("下载的组网组件不完整，请重试".into());
    }

    with_state(|s| s.phase = "正在安装组网组件（会弹一次管理员授权）".into());
    let script = dir.join("install-tailscale.ps1");
    let ps = format!(
        "$ErrorActionPreference = 'Stop'\r\n\
         Start-Process -FilePath msiexec.exe -ArgumentList '/i','\"{msi}\"','/quiet','/norestart' -Wait\r\n\
         Start-Sleep -Seconds 2\r\n\
         netsh advfirewall firewall add rule name=\"ITM-Workben-Sync\" dir=in action=allow protocol=TCP localport=17878 | Out-Null\r\n",
        msi = msi.display()
    );
    std::fs::write(&script, ps).map_err(|e| format!("准备安装脚本失败：{e}"))?;

    #[cfg(windows)]
    {
        let args = format!(
            "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\"",
            script.display()
        );
        if !run_as_admin("powershell.exe", &args) {
            return Err("安装需要管理员授权，刚才的授权窗口被取消了".into());
        }
    }
    #[cfg(not(windows))]
    {
        return Err("当前系统不支持自动安装 Tailscale".into());
    }

    // 等待安装完成（提权进程是异步的）。
    for _ in 0..60 {
        if tailscale_path().is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err("组网组件安装超时，请重试或手动安装 Tailscale".into())
}

#[cfg(windows)]
fn run_as_admin(file: &str, args: &str) -> bool {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = file.encode_utf16().chain(Some(0)).collect();
    let params: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    ret as isize > 32
}

/// 拉起登录：`tailscale up` 会把授权网址打到 stderr，程序自动用浏览器打开。
/// 用户登录一次后，这台机器以后开机就自动恢复，不再需要登录。
fn login() -> Result<(), String> {
    let exe = tailscale_path().ok_or("还没有安装组网组件")?;
    let mut cmd = Command::new(exe);
    cmd.args(["up", "--accept-dns=false"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动登录流程：{e}"))?;
    // 不同版本的 Tailscale 把授权网址打在 stdout 或 stderr，两边都读。
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(p) = child.stdout.take() {
        spawn_url_reader(p, tx.clone());
    }
    if let Some(p) = child.stderr.take() {
        spawn_url_reader(p, tx.clone());
    }
    drop(tx);

    let start = Instant::now();
    let mut opened = false;
    loop {
        if !opened {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(url) => {
                    with_state(|s| {
                        s.login_url = url.clone();
                        s.phase = "等待在浏览器里登录".into();
                    });
                    let _ = open::that(&url);
                    opened = true;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => opened = true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        if start.elapsed() > Duration::from_secs(300) {
            let _ = child.kill();
            return Err("登录等待超时，请再点一次「开启异地同步」".into());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // 进程退出后再给控制面几秒完成状态切换。
    for _ in 0..15 {
        let st = query();
        if st.running {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err("登录未完成。请在打开的浏览器页面里完成登录后，再点一次「开启异地同步」".into())
}

/// 从 tailscale 的输出里找出授权网址，找到后立刻通知主线程打开浏览器。
fn spawn_url_reader<R: std::io::Read + Send + 'static>(
    pipe: R,
    tx: std::sync::mpsc::Sender<String>,
) {
    std::thread::spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(url) = line.split_whitespace().find(|w| w.starts_with("https://")) {
                let _ = tx.send(url.to_string());
                break;
            }
        }
    });
}

/// 已经装好但处于 NeedsLogin 时，单独点「去登录」。
pub fn start_login() {
    {
        let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner());
        if s.busy {
            return;
        }
        s.busy = true;
        s.error.clear();
        s.phase = "等待在浏览器里登录".into();
    }
    std::thread::spawn(move || {
        let r = login();
        let mut s = state_slot().lock().unwrap_or_else(|e| e.into_inner());
        s.busy = false;
        match r {
            Ok(()) => {
                s.phase = "已连接".into();
                s.error.clear();
                crate::sync2::kick();
            }
            Err(e) => {
                s.phase = "失败".into();
                s.error = e;
            }
        }
    });
}
