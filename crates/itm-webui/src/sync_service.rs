//! 无 UI 的同步服务编排：严格四步流程「发现设备 → 连接设备 → 勾选同步 → 开启同步」。
//!
//! 安全内核（对齐新版 ADR-0003 / 0006 / 0007）：
//! - Noise XX 握手 + Ed25519 公钥固定（已配对设备密钥变化即拒绝）。
//! - 首次连接必须前端显式确认 SAS 校验码，不静默信任（治旧版「发现即可信」）。
//! - 发现只填地址、绝不自动配对、绝不自动同步；连接只建立配对关系、不传业务数据。
//! - 只有「已配对 + 已勾选同步 + 已开启同步」的设备才交换业务数据，收发双向生效。
//! - 唯一监听端口是同步端口，且必须先完成加密握手；局域网优先，远程虚拟 IP 兜底。

use itm_sync::discover::{bind_responder, machine_token, respond_step_with, DiscoveredPeer};
use itm_sync::identity::DeviceIdentity;
use itm_sync::protocol::Message;
use itm_sync::replica::serve_once;
use itm_sync::transport::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SYNC_PORT: u16 = 7837;
pub const DISCOVERY_PORT: u16 = 7838;
const DISCOVER_TIMEOUT: Duration = Duration::from_millis(1800);
const PAIR_TIMEOUT: Duration = Duration::from_secs(180);

/// 实际监听端口：默认 7837，测试可用 ITM_SYNC_PORT 指定空闲端口避免与在用版冲突。
pub fn sync_port() -> u16 {
    std::env::var("ITM_SYNC_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(SYNC_PORT)
}

/// 发现端口：默认 7838，测试可用 ITM_DISCOVERY_PORT 隔离，绝不碰到在用版。
pub fn discovery_port() -> u16 {
    std::env::var("ITM_DISCOVERY_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|p| *p != 0)
        .unwrap_or(DISCOVERY_PORT)
}

fn default_true() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncConfig {
    /// 第 4 步：开启同步总开关。
    pub enabled: bool,
    /// 是否参与局域网发现（应答 PROBE 时告知对端 auto_pair）。
    #[serde(default = "default_true")]
    pub auto_discover: bool,
    #[serde(default = "default_true")]
    pub sync_photos: bool,
    #[serde(default)]
    pub manual_peers: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self { enabled: true, auto_discover: true, sync_photos: true, manual_peers: Vec::new() }
    }
}

/// 已配对设备的双路径地址簿 + 第 3 步的逐设备同步勾选。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PeerAddrInfo {
    #[serde(default)]
    pub lan: String,
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    /// None = 旧版已配对设备（视为已勾选，升级不中断）；Some(false) = 新连接待勾选。
    #[serde(default)]
    pub sync: Option<bool>,
}

/// 待确认的配对（SAS 校验码 + 一次性 token），按 token 多槽位存放，
/// 并发连接不会互相顶掉。
#[derive(Clone, Debug)]
struct PendingPairing {
    code: String,
    token: String,
    addr: String,
    created: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct SyncStatsSnapshot {
    pub last_result: String,
    pub last_error: String,
    pub last_sync_secs: u64,
    pub last_check_secs: u64,
    pub pulled: usize,
    pub pushed: usize,
    pub photos_pulled: usize,
    pub phase: String,
    pub running: bool,
    pub failed: bool,
    pub started_at: u64,
    pub total: u64,
    pub done: u64,
    pub bytes_total: u64,
    pub bytes_done: u64,
}

pub struct SyncService {
    root: PathBuf,
    pub config: Mutex<SyncConfig>,
    pub state: Mutex<SyncStatsSnapshot>,
    /// 最近一次局域网发现的设备（只用于展示，不自动连接/配对）。
    pub discovered: Mutex<Vec<DiscoveredPeer>>,
    pending: Mutex<HashMap<String, PendingPairing>>,
    approved: Mutex<HashSet<String>>,
    peer_addrs: Mutex<HashMap<String, String>>,
    peer_routes: Mutex<HashMap<String, PeerAddrInfo>>,
    probe_cache: Mutex<HashMap<String, (bool, u64)>>,
    change_seq: AtomicU64,
    local_machine: String,
    sync_port: u16,
    discover_port: u16,
    paused: AtomicBool,
    server_status: Mutex<String>,
    server_failure: Mutex<String>,
    history: Mutex<Vec<serde_json::Value>>,
    local_device_hex: String,
    local_name: String,
    started: AtomicBool,
    data_version: AtomicU64,
}

impl SyncService {
    pub fn data_version(&self) -> u64 { self.data_version.load(Ordering::SeqCst) }

    pub fn new(root: PathBuf) -> Result<Arc<Self>, String> {
        Self::with_ports(root, sync_port(), discovery_port())
    }

    pub fn with_ports(root: PathBuf, port: u16, discover_port: u16) -> Result<Arc<Self>, String> {
        let identity = DeviceIdentity::load_or_create(&root.join("sync"))?;
        let local_device = identity.keys.device_id();
        let device_hex = hex16(&local_device);
        let config = load_config(&root.join("sync").join("config.json"));
        let name = hostname();
        let peer_routes = load_routes(&root.join("sync").join("peers.json"));
        Ok(Arc::new(Self {
            root,
            config: Mutex::new(config),
            state: Mutex::new(SyncStatsSnapshot::default()),
            discovered: Mutex::new(Vec::new()),
            pending: Mutex::new(HashMap::new()),
            approved: Mutex::new(HashSet::new()),
            peer_addrs: Mutex::new(HashMap::new()),
            peer_routes: Mutex::new(peer_routes),
            probe_cache: Mutex::new(HashMap::new()),
            change_seq: AtomicU64::new(0),
            local_machine: name.clone(),
            sync_port: port,
            discover_port,
            paused: AtomicBool::new(false),
            server_status: Mutex::new(String::new()),
            server_failure: Mutex::new(String::new()),
            history: Mutex::new(Vec::new()),
            local_device_hex: device_hex,
            local_name: name,
            started: AtomicBool::new(false),
            data_version: AtomicU64::new(0),
        }))
    }

    /// 启动常驻服务：TCP 监听 + UDP 发现应答 + 启动一次发现。幂等；失败可再调用重试。
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        if self.started.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let cfg = self.config.lock().unwrap().clone();
        // 发现与连接通道常开（即使总开关未开，也能被附近电脑发现并完成第 2 步连接）；
        // 「开启同步」总开关只控制是否交换业务数据。
        // TCP 监听
        let listener = match TcpListener::bind(("0.0.0.0", self.sync_port)) {
            Ok(l) => l,
            Err(e) => {
                self.started.store(false, Ordering::SeqCst);
                let msg = format!("同步端口 {} 监听失败：{e}", self.sync_port);
                *self.server_failure.lock().unwrap() = msg.clone();
                return Err(msg);
            }
        };
        *self.server_status.lock().unwrap() = format!("同步服务已监听 0.0.0.0:{}", self.sync_port);

        // UDP 发现应答：旧 responder 退出需要一点时间，短暂重试；失败必须如实上报，不能静默吞掉。
        let mut sock = None;
        let mut bind_err = String::new();
        for _ in 0..10 {
            match bind_responder(self.discover_port) {
                Ok(s) => { sock = Some(s); break; }
                Err(e) => {
                    bind_err = e;
                    if !self.started.load(Ordering::SeqCst) { break; }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if let Some(sock) = sock {
            let svc = self.clone();
            std::thread::spawn(move || svc.respond_loop(sock));
        } else {
            *self.server_failure.lock().unwrap() = bind_err.clone();
            *self.server_status.lock().unwrap() =
                format!("同步服务已监听 TCP {}（局域网发现不可用：{bind_err}）", self.sync_port);
        }

        // TCP accept 线程（每个连接独立处理，避免一个卡住的握手/配对阻塞其他设备）。
        let svc = self.clone();
        std::thread::spawn(move || svc.accept_loop(listener));

        // 启动时只发现一次（不自动连接、不自动配对）。
        if cfg.auto_discover && !no_autodiscover() {
            let svc = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                if svc.started.load(Ordering::SeqCst) {
                    if let Err(e) = svc.discover() {
                        *svc.server_failure.lock().unwrap() = e;
                    }
                }
            });
        }
        Ok(())
    }

    /// 关闭同步监听：置回未启动、停止 UDP 应答、唤醒 accept 线程、清空待确认配对。
    pub fn stop(&self) {
        if !self.started.swap(false, Ordering::SeqCst) {
            return;
        }
        *self.server_status.lock().unwrap() = "同步已关闭".into();
        *self.server_failure.lock().unwrap() = String::new();
        self.pending.lock().unwrap().clear();
        self.approved.lock().unwrap().clear();
        let _ = TcpStream::connect(("127.0.0.1", self.sync_port));
    }

    /// 配置变更后立即生效（含 auto_discover 开关），不再需要重启程序。
    pub fn apply_config(self: &Arc<Self>, cfg: SyncConfig) -> Result<(), String> {
        let was_enabled = self.config.lock().unwrap().enabled;
        self.save_config(cfg.clone())?;
        if cfg.enabled {
            if was_enabled {
                *self.server_failure.lock().unwrap() = String::new();
            }
            self.start()?;
            if cfg.auto_discover && !no_autodiscover() {
                let svc = self.clone();
                std::thread::spawn(move || { let _ = svc.discover(); });
            }
        } else {
            // 关闭总开关只停止数据交换；发现与连接通道保持可用，方便重新勾选/连接。
            *self.server_failure.lock().unwrap() = String::new();
            *self.server_status.lock().unwrap() = format!("同步已关闭，发现与连接仍可用 0.0.0.0:{}", self.sync_port);
        }
        Ok(())
    }

    fn respond_loop(self: Arc<Self>, mut sock: UdpSocket) {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let my_sync_port = self.sync_port;
        let name = self.local_name.clone();
        let machine = machine_token(&self.local_machine);
        let mut failures: u32 = 0;
        while self.started.load(Ordering::SeqCst) {
            let auto_pair = self.config.lock().unwrap().auto_discover && !no_autodiscover();
            match respond_step_with(&sock, id, my_sync_port, &name, &machine, auto_pair) {
                Ok(_) => failures = 0,
                Err(e) => {
                    failures += 1;
                    *self.server_failure.lock().unwrap() = e;
                    std::thread::sleep(Duration::from_millis(50));
                    if failures >= 5 {
                        failures = 0;
                        if let Ok(fresh) = bind_responder(self.discover_port) {
                            let _ = fresh.set_read_timeout(Some(Duration::from_millis(500)));
                            sock = fresh;
                        }
                    }
                }
            }
        }
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        let mut backoff = Duration::from_millis(200);
        loop {
            if !self.started.load(Ordering::SeqCst) {
                break;
            }
            let identity = match DeviceIdentity::load_or_create(&self.root.join("sync")) {
                Ok(i) => i,
                Err(e) => {
                    *self.server_failure.lock().unwrap() = e;
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            let conn = match Connection::accept(&listener, &identity.keys, None) {
                Ok(c) => c,
                Err(_) => {
                    if !self.started.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            };
            if !self.started.load(Ordering::SeqCst) {
                break;
            }
            backoff = Duration::from_millis(200);
            let svc = self.clone();
            std::thread::spawn(move || {
                match svc.handle_incoming(identity, conn) {
                    Ok(msg) => {
                        svc.push_history("接收", &msg);
                        {
                            let mut st = svc.state.lock().unwrap();
                            st.last_result = msg;
                            st.last_error.clear();
                            st.failed = false;
                            st.last_sync_secs = now_secs();
                        }
                        *svc.server_failure.lock().unwrap() = String::new();
                        svc.data_version.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) => {
                        *svc.server_failure.lock().unwrap() = e.clone();
                        let mut st = svc.state.lock().unwrap();
                        st.failed = true;
                        st.last_error = e.clone();
                        st.running = false;
                        st.phase.clear();
                        drop(st);
                        svc.push_history("接收失败", &e);
                    }
                }
            });
        }
    }

    /// 入站：首次连接只建立配对关系（不传业务数据）；已配对且已勾选同步才执行同步。
    fn handle_incoming(&self, identity: DeviceIdentity, mut conn: Connection) -> Result<String, String> {
        let device_hex = hex16(&conn.peer.device_id);
        if device_hex == self.local_device_hex {
            return Err("忽略本机连接".into());
        }
        let mut store = self.open_store(&identity)?;
        let paired = if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
            true
        } else {
            false
        };
        if !paired {
            let token = self.begin_pairing(&conn)?;
            self.wait_pairing_approval(&token)?;
            store.save_peer(
                &conn.peer.device_id,
                &conn.peer.ed25519_public,
                &conn.peer.x25519_public,
                &conn.remote_addr,
            )?;
            self.record_peer_addr(&device_hex, &conn.remote_addr, &self.discovered_name(&conn.peer.device_id));
            let _ = conn.send(&Message::Bye);
            return Ok(format!("已连接新设备 {}，请勾选同步并开启同步", short_id(&device_hex)));
        }
        if !self.peer_sync_enabled(&device_hex) {
            let _ = conn.send(&Message::Bye);
            return Ok(format!("已连接 {}，本机未勾选与该设备同步", short_id(&device_hex)));
        }
        if !self.config.lock().unwrap().enabled {
            let _ = conn.send(&Message::Bye);
            return Ok(format!("已连接 {}，本机尚未开启同步", short_id(&device_hex)));
        }
        if !self.started.load(Ordering::SeqCst) {
            return Err("同步服务已关闭".into());
        }
        {
            let mut st = self.state.lock().unwrap();
            st.running = true;
            st.phase = "接收中".into();
            st.started_at = now_secs();
            st.total = 0;
            st.done = 0;
            st.bytes_total = 0;
            st.bytes_done = 0;
        }
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let result = serve_once(&mut store, Some(&blobs), &mut conn);
        {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
        }
        let stats = result?;
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            &conn.remote_addr,
        )?;
        self.record_peer_addr(&device_hex, &conn.remote_addr, &self.discovered_name(&conn.peer.device_id));
        Ok(format!("接收完成：拉取 {} 条，照片 {} 张", stats.pulled, stats.photos_pulled))
    }

    /// 第 2 步「连接设备」：Noise XX 握手 + SAS 配对确认 + 保存配对关系，不同步业务数据。
    pub fn connect_peer(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut conn = Connection::connect(addr, &identity.keys, None)?;
        let device_hex = hex16(&conn.peer.device_id);
        if device_hex == self.local_device_hex {
            return Err("这是本机地址，已跳过".into());
        }
        let mut store = self.open_store(&identity)?;
        let paired = if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
            true
        } else {
            false
        };
        if !paired {
            let token = self.begin_pairing(&conn)?;
            self.wait_pairing_approval(&token)?;
            store.save_peer(
                &conn.peer.device_id,
                &conn.peer.ed25519_public,
                &conn.peer.x25519_public,
                &conn.remote_addr,
            )?;
        }
        let forced_remote = self.config.lock().unwrap().manual_peers.iter().any(|p| p == addr);
        self.record_peer_addr_with_kind(&device_hex, &conn.remote_addr, &self.discovered_name(&conn.peer.device_id), forced_remote);
        let _ = conn.send(&Message::Bye);
        Ok(if paired {
            format!("已连接 {}", short_id(&device_hex))
        } else {
            format!("已连接新设备 {}，请勾选同步并开启同步", short_id(&device_hex))
        })
    }

    /// 客户端主动同步到指定地址（未配对时先配对但不传数据，未勾选时不传数据）。
    pub fn sync_now(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        {
            let mut st = self.state.lock().unwrap();
            if st.running { return Err("正在同步中".into()); }
            st.running = true;
            st.phase = "连接中".into();
            st.started_at = now_secs();
        }
        if self.paused.load(Ordering::SeqCst) {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
            return Err("同步已暂停".into());
        }
        let result = self.do_sync(addr);
        {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
            match &result {
                Ok(m) => {
                    st.last_result = m.clone();
                    st.last_error.clear();
                    st.failed = false;
                    st.last_sync_secs = now_secs();
                    self.data_version.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => { st.last_error = e.clone(); st.failed = true; }
            }
        }
        *self.server_failure.lock().unwrap() = String::new();
        let _ = result.as_ref().map(|m| self.push_history("发送", m)).map_err(|e| self.push_history("发送失败", e));
        result
    }

    fn do_sync(&self, addr: &str) -> Result<String, String> {
        if !self.config.lock().unwrap().enabled {
            return Err("同步未启用，请先开启同步".into());
        }
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
        let mut conn = Connection::connect(addr, &identity.keys, None)?;
        let device_hex = hex16(&conn.peer.device_id);
        if device_hex == self.local_device_hex {
            return Err("这是本机地址，已跳过".into());
        }
        let paired = if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
            true
        } else {
            false
        };
        let forced_remote = self.config.lock().unwrap().manual_peers.iter().any(|p| p == addr);
        if !paired {
            let token = self.begin_pairing(&conn)?;
            self.wait_pairing_approval(&token)?;
            store.save_peer(
                &conn.peer.device_id,
                &conn.peer.ed25519_public,
                &conn.peer.x25519_public,
                &conn.remote_addr,
            )?;
            self.record_peer_addr_with_kind(&device_hex, &conn.remote_addr, &self.discovered_name(&conn.peer.device_id), forced_remote);
            let _ = conn.send(&Message::Bye);
            return Ok(format!("已连接新设备 {}，请勾选同步并开启同步", short_id(&device_hex)));
        }
        if !self.peer_sync_enabled(&device_hex) {
            let _ = conn.send(&Message::Bye);
            return Ok(format!("已连接 {}，尚未勾选与该设备同步", short_id(&device_hex)));
        }
        {
            let mut st = self.state.lock().unwrap();
            st.phase = "同步中".into();
            st.total = 0;
            st.done = 0;
            st.bytes_total = 0;
            st.bytes_done = 0;
        }
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let photos_root = self.root.join("photos");
        let stats = {
            let state = &self.state;
            let mut cb = |p: &itm_sync::replica::SyncProgress| {
                let mut st = state.lock().unwrap();
                st.phase = p.phase.to_string();
                st.total = p.total;
                st.done = p.done;
                st.bytes_total = p.bytes_total;
                st.bytes_done = p.bytes_done;
            };
            itm_sync::replica::client_sync_with_progress(
                &mut store, &mut conn, Some(&self.root.join("import")), &photos_root, &blobs, &mut cb,
            ).map_err(|e| e.to_string())?
        };
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            &conn.remote_addr,
        )?;
        self.record_peer_addr_with_kind(&device_hex, &conn.remote_addr, &self.discovered_name(&conn.peer.device_id), forced_remote);
        let mut st = self.state.lock().unwrap();
        st.pulled = stats.pulled;
        st.pushed = stats.pushed;
        st.photos_pulled = stats.photos_pulled;
        Ok(format!("同步完成：拉取 {} / 推送 {} 条，照片 {} 张", stats.pulled, stats.pushed, stats.photos_pulled))
    }

    fn open_store(&self, identity: &DeviceIdentity) -> Result<itm_store::Store, String> {
        // 多台设备同时点「连接」时会并发打开同一个 SQLite 库；忙锁时短重试即可，
        // 平时第一次就成功，零额外开销。
        let mut last_err = String::new();
        for _ in 0..10 {
            let opened = itm_store::Store::open(&self.root.join("itm.db"))
                .and_then(|mut s| { s.enable_sync(Box::new(identity.keys.clone()))?; Ok(s) });
            match opened {
                Ok(mut store) => {
                    if let Err(e) = store.ensure_initial_ops() {
                        if is_db_busy(&e) { last_err = e; std::thread::sleep(Duration::from_millis(50)); continue; }
                        return Err(e);
                    }
                    return Ok(store);
                }
                Err(e) => {
                    if !is_db_busy(&e) { return Err(e); }
                    last_err = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        Err(last_err)
    }

    pub fn is_paired(&self, device_id: &[u8; 16]) -> bool {
        let Ok(identity) = DeviceIdentity::load_or_create(&self.root.join("sync")) else { return false };
        let Ok(mut store) = itm_store::Store::open(&self.root.join("itm.db")) else { return false };
        if store.enable_sync(Box::new(identity.keys.clone())).is_err() { return false; }
        store.peer_by_id(device_id).ok().flatten().is_some()
    }

    // ---- 第 2 步：SAS 确认（多槽位，并发连接互不顶掉） ----
    fn begin_pairing(&self, conn: &Connection) -> Result<String, String> {
        let token = format!("{:016x}", rand_u64());
        self.pending.lock().unwrap().insert(token.clone(), PendingPairing {
            code: conn.pairing_code.clone(),
            token: token.clone(),
            addr: conn.remote_addr.clone(),
            created: Instant::now(),
        });
        Ok(token)
    }

    fn wait_pairing_approval(&self, token: &str) -> Result<(), String> {
        let deadline = Instant::now() + PAIR_TIMEOUT;
        while Instant::now() < deadline {
            let approved = {
                let pending = self.pending.lock().unwrap();
                if !pending.contains_key(token) {
                    return Err("配对请求已失效，请重新连接".into());
                }
                self.approved.lock().unwrap().contains(token)
            };
            if approved {
                self.pending.lock().unwrap().remove(token);
                self.approved.lock().unwrap().remove(token);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.pending.lock().unwrap().remove(token);
        self.approved.lock().unwrap().remove(token);
        Err("配对超时：未在 180 秒内确认校验码".into())
    }

    /// 前端提交配对确认。token 必须与当前某个待确认配对一致（防误触/重放）。
    pub fn confirm_pairing(&self, token: &str) -> Result<(), String> {
        let pending = self.pending.lock().unwrap();
        match pending.get(token) {
            Some(p) if p.created.elapsed() < PAIR_TIMEOUT => {
                self.approved.lock().unwrap().insert(token.to_string());
                Ok(())
            }
            _ => Err("没有待确认的配对，或校验码已过期".into()),
        }
    }

    pub fn pending_pairing_json(&self) -> Option<serde_json::Value> {
        self.pending_pairings_json().into_iter().next()
    }

    pub fn pending_pairings_json(&self) -> Vec<serde_json::Value> {
        let pending = self.pending.lock().unwrap();
        pending.values().map(|p| json!({
            "code": p.code, "token": p.token, "addr": p.addr,
            "expires_in": PAIR_TIMEOUT.as_secs().saturating_sub(p.created.elapsed().as_secs())
        })).collect()
    }

    // ---- 双路径地址簿与第 3 步勾选 ----
    fn discovered_name(&self, device_id: &[u8; 16]) -> String {
        self.discovered.lock().unwrap().iter()
            .find(|p| p.device_id == *device_id)
            .map(|p| p.name.clone())
            .unwrap_or_default()
    }

    fn record_peer_addr(&self, device_hex: &str, addr: &str, name: &str) {
        self.record_peer_addr_with_kind(device_hex, addr, name, false);
    }

    fn record_peer_addr_with_kind(&self, device_hex: &str, addr: &str, name: &str, force_remote: bool) {
        let Some(_) = split_host_port(addr) else { return };
        let is_lan = !force_remote && is_lan_addr(addr);
        let mut routes = self.peer_routes.lock().unwrap();
        let existed = routes.contains_key(device_hex);
        let entry = routes.entry(device_hex.to_string()).or_insert_with(|| PeerAddrInfo {
            // 新连接的设备默认未勾选；老数据（load_routes 补 true）或已存在条目保持不变。
            sync: if existed { None } else { Some(false) },
            ..Default::default()
        });
        if is_lan {
            entry.lan = addr.to_string();
            entry.kind = "lan".into();
        } else {
            entry.remote = addr.to_string();
            if entry.lan.is_empty() { entry.kind = "remote".into(); }
        }
        if !name.is_empty() { entry.name = name.to_string(); }
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        self.peer_addrs.lock().unwrap().insert(device_hex.to_string(), addr.to_string());
    }

    pub fn local_machine(&self) -> &str { &self.local_machine }

    pub fn set_peer_routes(&self, device_hex: &str, lan: &str, remote: &str) {
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(device_hex.to_string()).or_default();
        entry.lan = lan.to_string();
        entry.remote = remote.to_string();
        entry.kind = if lan.is_empty() { "remote".into() } else { "lan".into() };
        if entry.sync.is_none() { entry.sync = Some(true); }
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
    }

    /// 第 3 步：勾选/取消勾选某台设备是否参与同步。
    pub fn set_peer_sync(&self, device_hex: &str, sync: bool) -> Result<(), String> {
        let mut routes = self.peer_routes.lock().unwrap();
        let entry = routes.entry(device_hex.to_string()).or_default();
        entry.sync = Some(sync);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        Ok(())
    }

    pub fn peer_sync_enabled(&self, device_hex: &str) -> bool {
        self.peer_routes.lock().unwrap()
            .get(device_hex)
            .and_then(|r| r.sync)
            .unwrap_or(true)
    }

    pub fn last_peer_addr(&self, device_hex: &str) -> Option<String> {
        self.peer_addrs.lock().unwrap().get(device_hex).cloned()
    }

    fn peer_candidates(&self, device_hex: &str) -> Vec<String> {
        let routes = self.peer_routes.lock().unwrap().clone();
        let mut out: Vec<String> = Vec::new();
        let mut push = |a: &str| {
            if !a.is_empty() && !out.iter().any(|x| x == a) { out.push(a.to_string()); }
        };
        if let Some(r) = routes.get(device_hex) {
            push(&r.lan); // 局域网优先
            push(&r.remote);
        }
        if let Some(a) = self.peer_addrs.lock().unwrap().get(device_hex).cloned() {
            push(&a);
        }
        out
    }

    pub fn sync_with_peer(self: &Arc<Self>, device_hex: &str) -> Result<String, String> {
        if !self.peer_sync_enabled(device_hex) {
            return Err("该设备未勾选同步".into());
        }
        let candidates = self.peer_candidates(device_hex);
        if candidates.is_empty() {
            return Err("没有该设备的连接地址，请重新查找或填写远程 IP".into());
        }
        let mut last_err = String::new();
        for addr in candidates {
            match self.sync_now(&addr) {
                Ok(msg) => return Ok(msg),
                Err(e) => {
                    last_err = format!("{addr}：{e}");
                    self.push_history("发送失败", &last_err);
                }
            }
        }
        Err(format!("局域网与远程地址均连接失败；{last_err}"))
    }

    /// 只同步「已配对 + 已勾选同步」的设备。
    pub fn sync_all_paired(self: &Arc<Self>) -> usize {
        let Ok(peers) = self.list_peers() else { return 0 };
        let mut ok = 0;
        for p in peers {
            let Some(dev) = p.get("device").and_then(|v| v.as_str()) else { continue };
            if !self.peer_sync_enabled(dev) { continue; }
            if self.sync_with_peer(dev).is_ok() { ok += 1; }
        }
        ok
    }

    /// 本机业务数据写盘成功后调用：150ms 去抖，只合并连续写入，空闲时零开销。
    pub fn notify_local_change(self: &Arc<Self>) {
        if self.paused.load(Ordering::SeqCst)
            || !self.config.lock().unwrap().enabled
            || !self.started.load(Ordering::SeqCst)
        { return; }
        let seq = self.change_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let svc = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            if svc.change_seq.load(Ordering::SeqCst) != seq { return; }
            let _ = svc.sync_all_paired();
        });
    }

    // ---- 第 1 步：发现（只列设备，绝不自动连接/配对） ----
    pub fn discover(&self) -> Result<Vec<DiscoveredPeer>, String> {
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let raw = itm_sync::discover::discover_with_port(id, DISCOVER_TIMEOUT, self.discover_port, &[])?;
        let my_machine = machine_token(&self.local_machine);
        let peers: Vec<DiscoveredPeer> = raw.into_iter().filter(|p| {
            if !p.machine.is_empty() && p.machine == my_machine { return false; }
            if let Some((host, _)) = split_host_port(&p.addr) {
                if host.parse::<IpAddr>().is_ok_and(|ip| is_self_ip(&ip))
                    && (p.machine.is_empty() || p.machine == my_machine)
                {
                    return false;
                }
            }
            true
        }).collect();
        *self.discovered.lock().unwrap() = peers.clone();
        self.state.lock().unwrap().last_check_secs = now_secs();
        Ok(peers)
    }

    /// 用户点「发现设备」：只广播并刷新附近设备列表，不发起任何连接。
    pub fn rediscover(&self) -> Result<Vec<DiscoveredPeer>, String> {
        self.discover()
    }

    /// 兼容旧调用：对已发现设备发起连接（只配对，不同步；前端四步流程不自动调用）。
    pub fn auto_discover_once(self: &Arc<Self>) {
        let peers = self.discovered.lock().unwrap().clone();
        let my_machine = machine_token(&self.local_machine);
        for p in peers {
            if !p.machine.is_empty() && p.machine == my_machine { continue; }
            let svc = self.clone();
            let addr = p.addr.clone();
            std::thread::spawn(move || { let _ = svc.connect_peer(&addr); });
        }
    }

    /// 手动填多个远程 IP（逗号/空格/分号/换行分隔），逐个快速探测并发起连接（不同步）。
    pub fn connect_manual_addrs(self: &Arc<Self>, input: &str) -> serde_json::Value {
        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut saved: Vec<String> = Vec::new();
        let mut ok_count = 0usize;
        let mut self_count = 0usize;
        for raw in input.split(|c: char| matches!(c, '，' | ',' | '；' | ';') || c.is_whitespace()) {
            let raw = raw.trim();
            if raw.is_empty() || saved.len() >= 32 { continue; }
            let (host, port) = split_host_port(raw).unwrap_or_else(|| (raw.to_string(), self.sync_port));
            let addr = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
            if !saved.iter().any(|x| x == &addr) { saved.push(addr.clone()); }
            if host.split('%').next().and_then(|h| h.parse::<IpAddr>().ok()).is_some_and(|ip| is_self_ip(&ip)) {
                self_count += 1;
                results.push(json!({"addr": addr, "ok": true, "self": true, "note": "本机，已跳过"}));
                continue;
            }
            let Ok(sock) = addr.parse::<SocketAddr>() else {
                results.push(json!({"addr": addr, "ok": false, "error": "地址格式不正确"}));
                continue;
            };
            if TcpStream::connect_timeout(&sock, Duration::from_secs(2)).is_err() {
                results.push(json!({"addr": addr, "ok": false, "error": "连接失败，请确认对方已打开工作台并开启同步"}));
                continue;
            }
            {
                let mut cfg = self.config.lock().unwrap().clone();
                if !cfg.manual_peers.contains(&addr) { cfg.manual_peers.push(addr.clone()); }
                let _ = self.save_config(cfg);
            }
            let svc = self.clone();
            let a = addr.clone();
            std::thread::spawn(move || { let _ = svc.connect_peer(&a); });
            ok_count += 1;
            results.push(json!({
                "addr": addr, "ok": true,
                "note": "已发起连接；首次配对请在同步窗口确认校验码，然后勾选同步"
            }));
        }
        let mut cfg = self.config.lock().unwrap().clone();
        cfg.manual_peers = saved.clone();
        let _ = self.save_config(cfg);
        json!({
            "results": results, "manual_peers": saved,
            "ok_count": ok_count, "self_count": self_count
        })
    }

    pub fn probe_addrs(&self) -> Vec<serde_json::Value> {
        let mut addrs: Vec<(String, &str)> = Vec::new();
        let routes = self.peer_routes.lock().unwrap().clone();
        for r in routes.values() {
            if !r.lan.is_empty() { addrs.push((r.lan.clone(), "lan")); }
            if !r.remote.is_empty() { addrs.push((r.remote.clone(), "remote")); }
        }
        for a in &self.config.lock().unwrap().manual_peers {
            if !addrs.iter().any(|(x, _)| x == a) { addrs.push((a.clone(), "remote")); }
        }
        let now = now_secs();
        let mut cache = self.probe_cache.lock().unwrap();
        addrs.into_iter().map(|(addr, kind)| {
            let online = if let Some(&(v, ts)) = cache.get(&addr) {
                if now.saturating_sub(ts) < 2 { v }
                else { probe_tcp(&addr, cache.get(&addr).map(|(v, _)| *v)) }
            } else {
                probe_tcp(&addr, None)
            };
            cache.insert(addr.clone(), (online, now));
            json!({"addr": addr, "kind": kind, "online": online})
        }).collect()
    }

    pub fn save_config(&self, cfg: SyncConfig) -> Result<(), String> {
        let path = self.root.join("sync").join("config.json");
        let tmp = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        *self.config.lock().unwrap() = cfg;
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) { self.paused.store(paused, Ordering::SeqCst); }

    pub fn remove_peer(&self, addr: &str) -> Result<(), String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
        let dev = if let Ok(dev) = hex16_to_bytes(addr) {
            dev
        } else {
            let found = self.list_peers().ok().and_then(|rows| {
                rows.into_iter().find(|p| {
                    p.get("addr").and_then(|v| v.as_str()) == Some(addr)
                        || p.get("name").and_then(|v| v.as_str()) == Some(addr)
                }).and_then(|p| p.get("device").and_then(|v| v.as_str()).and_then(parse_hex16))
            });
            match found {
                Some(d) => d,
                None => return Err("未找到该配对设备，请用设备 ID 或同步中心显示的地址解绑".into()),
            }
        };
        store.remove_peer(&dev)?;
        let dev_hex = hex16(&dev);
        self.peer_addrs.lock().unwrap().remove(&dev_hex);
        let mut routes = self.peer_routes.lock().unwrap();
        routes.remove(&dev_hex);
        let _ = save_routes(&self.root.join("sync").join("peers.json"), &routes);
        Ok(())
    }

    pub fn push_history_text(&self, action: &str, detail: &str) {
        self.push_history(action, detail);
    }

    fn push_history(&self, action: &str, detail: &str) {
        let mut h = self.history.lock().unwrap();
        h.push(json!({
            "ts": now_secs(), "time": format_clock(now_secs()), "kind": action,
            "peer": "", "note": detail, "items": [],
            "action": action, "detail": detail
        }));
        if h.len() > 100 { h.remove(0); }
    }

    /// 前端 /api/sync2/status 的完整状态对象。
    pub fn status_json(&self) -> serde_json::Value {
        let cfg = self.config.lock().unwrap().clone();
        let st = self.state.lock().unwrap().clone();
        let peers_raw = self.list_peers().unwrap_or_default();
        let routes = self.peer_routes.lock().unwrap().clone();
        let probes = self.probe_addrs();
        let probe_of = |addr: &str| -> bool {
            probes.iter().find(|p| p["addr"] == addr)
                .and_then(|p| p["online"].as_bool()).unwrap_or(false)
        };
        let discovered: Vec<serde_json::Value> = self.discovered.lock().unwrap().iter().map(|p| {
            let paired = self.is_paired(&p.device_id);
            json!({
                "name": p.name, "addr": p.addr, "device_id": hex16(&p.device_id),
                "tcp_port": p.tcp_port, "machine": p.machine, "auto_pair": p.auto_pair,
                "paired": paired,
                "connected": paired && probe_of(&p.addr)
            })
        }).collect();
        // 每台已配对设备合并为一条记录（双路径在一行内展示）。
        let self_lan = local_ipv4s().first().map(|ip| ip.to_string()).unwrap_or_default();
        let mut computers: Vec<serde_json::Value> = vec![json!({
            "isSelf": true, "name": self.local_name, "addr": "本机", "device": self.local_device_hex,
            "online": true, "lanOnline": true, "remoteOnline": false,
            "lan": self_lan, "remote": "",
            "lanAddr": self_lan, "remoteAddr": "", "extraAddrs": [], "kind": "self", "sync": true
        })];
        let mut online_devices = 0usize;
        for p in &peers_raw {
            let dev = p.get("device").and_then(|v| v.as_str()).unwrap_or("");
            let r = routes.get(dev).cloned().unwrap_or_default();
            let name = if !r.name.is_empty() { json!(r.name) } else { p.get("name").cloned().unwrap_or(json!("")) };
            let addr = p.get("addr").and_then(|v| v.as_str()).unwrap_or("");
            let lan = if r.lan.is_empty() && is_lan_addr(addr) { addr.to_string() } else { r.lan };
            let remote = r.remote;
            let lan_online = !lan.is_empty() && probe_of(&lan);
            let remote_online = !remote.is_empty() && probe_of(&remote);
            if lan_online || remote_online { online_devices += 1; }
            let sync_checked = r.sync.unwrap_or(true);
            let online = lan_online || remote_online;
            computers.push(json!({
                "isSelf": false,
                "name": name,
                "device": dev,
                "addr": if lan_online { &lan } else if remote_online { &remote } else if !lan.is_empty() { &lan } else { &remote },
                "online": online,
                "lanOnline": lan_online,
                "remoteOnline": remote_online,
                "lan": host_of(&lan),
                "remote": host_of(&remote),
                "lanAddr": lan,
                "remoteAddr": remote,
                "extraAddrs": [],
                "kind": if lan_online { "lan" } else if remote_online { "remote" } else if !lan.is_empty() { "lan" } else { "remote" },
                "sync": sync_checked
            }));
        }
        let peer_count = peers_raw.len();
        let last_check_text = if st.last_check_secs > 0 { format_ago(st.last_check_secs) } else { String::new() };
        let last_sync_text = if st.last_sync_secs > 0 { format_ago(st.last_sync_secs) } else { String::new() };
        json!({
            "enabled": cfg.enabled,
            "port": self.sync_port,
            "discovery_port": self.discover_port,
            "peer": "",
            "peer_list": cfg.manual_peers,
            "manual_peers": cfg.manual_peers,
            "peers": peers_raw,
            "peer_count": peer_count,
            "computers": computers,
            "connected_count": online_devices,
            "offline_count": peer_count.saturating_sub(online_devices),
            "online_count": online_devices,
            "auto_discover": cfg.auto_discover,
            "sync_photos": cfg.sync_photos,
            "machine": self.local_name,
            "name": self.local_name,
            "local_ips": local_ips(),
            "running": st.running,
            "elapsed_secs": if st.running && st.started_at > 0 { now_secs().saturating_sub(st.started_at) } else { 0 },
            "progress_percent": if st.running {
                let real = if st.bytes_total > 0 { (st.bytes_done * 100 / st.bytes_total) as u32 }
                           else if st.total > 0 { (st.done * 100 / st.total) as u32 }
                           else { 0 };
                if real > 0 { real.min(99) } else {
                    let el = now_secs().saturating_sub(st.started_at);
                    ((el * 12) + 5).min(95) as u32
                }
            } else if st.failed { 0 } else { 100 },
            "paused": self.paused.load(Ordering::SeqCst),
            "peer_online": online_devices > 0,
            "last_sync": st.last_sync_secs,
            "last_check": st.last_check_secs,
            "last_sync_text": last_sync_text,
            "last_check_text": last_check_text,
            "last_result": st.last_result,
            "last_error": st.last_error,
            "sync_failed": st.failed,
            "phase": st.phase,
            "total": if st.total > 0 { st.total } else { (st.pulled + st.pushed) as u64 },
            "done": if st.total > 0 { st.done } else { (st.pulled + st.pushed) as u64 },
            "bytes_total": st.bytes_total,
            "bytes_done": st.bytes_done,
            "pulled": st.pulled,
            "pushed": st.pushed,
            "photos_pulled": st.photos_pulled,
            "deleted": 0,
            "conflicts": 0,
            "clock_skew": 0,
            "conflict_files": 0,
            "manifest_files": 0,
            "manifest_truncated": false,
            "manifest_limit": 120000,
            "server_status": self.server_status.lock().unwrap().clone(),
            "server_failure": self.server_failure.lock().unwrap().clone(),
            "discovered": discovered,
            "pending_pairing": self.pending_pairing_json(),
            "pending_pairings": self.pending_pairings_json()
        })
    }

    pub fn history_json(&self) -> serde_json::Value {
        json!(self.history.lock().unwrap().clone())
    }

    pub fn list_peers(&self) -> Result<Vec<serde_json::Value>, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = itm_store::Store::open(&self.root.join("itm.db"))?;
        let addrs = self.peer_addrs.lock().unwrap().clone();
        let rows = store.peers()?;
        Ok(rows.into_iter().map(|p| {
            let dev = hex16(&p.device);
            let addr = addrs.get(&dev).cloned()
                .unwrap_or_else(|| p.name.clone());
            json!({
                "name": p.name,
                "device": dev,
                "addr": addr,
                "status": "已配对",
                "last_seen_at": p.last_seen_at
            })
        }).collect())
    }
}

fn is_db_busy(e: &str) -> bool {
    let low = e.to_ascii_lowercase();
    low.contains("被占用") || low.contains("locked") || low.contains("busy")
}

fn no_autodiscover() -> bool {
    std::env::var("ITM_NO_AUTODISCOVER").map(|v| v == "1").unwrap_or(false)
}

fn load_config(path: &Path) -> SyncConfig {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn load_routes(path: &Path) -> HashMap<String, PeerAddrInfo> {
    let mut map: HashMap<String, PeerAddrInfo> = std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // 旧版已配对设备没有 sync 字段，升级后默认已勾选，不打断既有同步。
    for r in map.values_mut() {
        if r.sync.is_none() { r.sync = Some(true); }
    }
    map
}

fn save_routes(path: &Path, routes: &HashMap<String, PeerAddrInfo>) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(routes).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub fn hex16(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn short_id(hex: &str) -> &str {
    if hex.len() >= 8 { &hex[..8] } else { hex }
}

fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 { return None; }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i*2..i*2 + 2], 16).ok()?;
    }
    Some(out)
}

fn hex16_to_bytes(addr: &str) -> Result<[u8; 16], String> {
    if addr.len() == 32 { parse_hex16(addr).ok_or("非法设备 ID".into()) }
    else { Err("请用设备 ID 解绑".into()) }
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    std::process::id().hash(&mut h);
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0).hash(&mut h);
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut h);
    h.finish()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn format_clock(secs: u64) -> String {
    let t = secs % 86400;
    format!("{:02}:{:02}:{:02}", t / 3600, (t % 3600) / 60, t % 60)
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "本机".into())
}

fn local_ips() -> Vec<String> {
    let mut out = local_ipv4s().iter().map(|ip| ip.to_string()).collect::<Vec<_>>();
    if !out.contains(&"127.0.0.1".into()) { out.push("127.0.0.1".into()); }
    out
}

/// 本机所有网卡 IPv4（含蒲公英/ZeroTier 虚拟网卡），不再只拿默认出口 IP。
fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = itm_sync::discover::local_ipv4s();
    if out.is_empty() {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect("8.8.8.8:80").is_ok() {
                if let Ok(a) = s.local_addr() {
                    if let IpAddr::V4(v4) = a.ip() {
                        if !v4.is_unspecified() && !v4.is_link_local() { out.push(v4); }
                    }
                }
            }
        }
    }
    out
}

fn is_self_ip(ip: &IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() { return true; }
    match ip {
        IpAddr::V4(v4) => local_ipv4s().contains(v4),
        IpAddr::V6(_) => false,
    }
}

fn host_of(addr: &str) -> String {
    split_host_port(addr).map(|(h, _)| h).unwrap_or_default()
}

fn split_host_port(addr: &str) -> Option<(String, u16)> {
    let addr = addr.trim();
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return Some((sa.ip().to_string(), sa.port()));
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    if let Some((host, port)) = addr.rsplit_once(':') {
        if !host.contains(':') {
            return Some((host.to_string(), port.parse().ok()?));
        }
    }
    if addr.parse::<IpAddr>().is_ok() {
        return Some((addr.to_string(), sync_port()));
    }
    None
}

fn is_lan_addr(addr: &str) -> bool {
    let Some((host, _)) = split_host_port(addr) else { return false };
    let Ok(ip) = host.parse::<IpAddr>() else { return false };
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_link_local() { return true; }
            let locals = local_ipv4s();
            let prefix = |a: Ipv4Addr| u32::from(a) & 0xffff_ff00;
            if locals.iter().any(|&l| prefix(l) == prefix(v4)) { return true; }
            v4.is_private() && locals.iter().any(|&l| l.is_private())
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unicast_link_local(),
    }
}

fn probe_tcp(addr: &str, previous: Option<bool>) -> bool {
    let Some(sock) = addr.parse::<SocketAddr>().ok() else { return false };
    let timeout = if previous.unwrap_or(false) { Duration::from_millis(400) } else { Duration::from_millis(180) };
    TcpStream::connect_timeout(&sock, timeout).is_ok()
}

fn format_ago(secs: u64) -> String {
    if secs == 0 { return String::new(); }
    let now = now_secs();
    let d = now.saturating_sub(secs);
    if d < 60 { "刚刚".into() }
    else if d < 3600 { format!("{} 分钟前", d / 60) }
    else if d < 86400 { format!("{} 小时前", d / 3600) }
    else { format!("{} 天前", d / 86400) }
}
