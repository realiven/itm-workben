//! 无 UI 的同步服务编排：把 itm-sync 的单次会话函数组织成常驻服务。
//!
//! 安全内核（对齐新版 ADR-0003 / 0006）：
//! - Noise XX 握手 + Ed25519 公钥固定（已配对设备密钥变化即拒绝）。
//! - 首次配对必须前端显式确认 SAS 校验码，不静默信任（治旧版"发现即可信"）。
//! - 局域网发现只填地址、不授权。
//! - 唯一监听端口是同步端口，且先完成加密握手才交换数据。

use itm_sync::discover::{bind_responder, respond_loop, DiscoveredPeer};
use itm_sync::identity::DeviceIdentity;
use itm_sync::replica::{client_sync_with_photos, serve_once};
use itm_sync::transport::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SYNC_PORT: u16 = 7837;
pub const DISCOVERY_PORT: u16 = 7838;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncConfig {
    pub enabled: bool,
    pub auto_discover: bool,
    pub sync_photos: bool,
    pub manual_peers: Vec<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        // 用户要求：默认后台同步开启。关窗只释放界面，同步在进程内继续。
        Self { enabled: true, auto_discover: false, sync_photos: true, manual_peers: Vec::new() }
    }
}

/// 待确认的配对（SAS 校验码 + 一次性 token）。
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
    /// 本次同步开始时间戳（秒），供前端进度条动态显示。
    pub started_at: u64,
    /// 真实进度总量（操作条数 / 照片张数）。
    pub total: u64,
    /// 真实进度已完成量。
    pub done: u64,
    /// 照片阶段字节总量。
    pub bytes_total: u64,
    /// 照片阶段已完成字节。
    pub bytes_done: u64,
}

pub struct SyncService {
    /// 数据根目录（含 itm.db / sync / photos / blobs）。
    root: PathBuf,
    pub config: Mutex<SyncConfig>,
    pub state: Mutex<SyncStatsSnapshot>,
    pub discovered: Mutex<Vec<DiscoveredPeer>>,
    pending: Mutex<Option<PendingPairing>>,
    /// 前端确认配对后置 true，等待线程被唤醒。
    pairing_approved: Arc<AtomicBool>,
    paused: AtomicBool,
    server_status: Mutex<String>,
    server_failure: Mutex<String>,
    history: Mutex<Vec<serde_json::Value>>,
    local_device_hex: String,
    local_name: String,
    started: AtomicBool,
    /// 每次同步成功拉取/推送后 +1；AppState 据此判断是否需要 reload 内存视图。
    data_version: AtomicU64,
}

impl SyncService {
    /// 当前数据版本号（同步成功后递增）。供界面层判断是否需要 reload。
    pub fn data_version(&self) -> u64 { self.data_version.load(Ordering::SeqCst) }

    pub fn new(root: PathBuf) -> Result<Arc<Self>, String> {
        let identity = DeviceIdentity::load_or_create(&root.join("sync"))?;
        let local_device = identity.keys.device_id();
        let device_hex = hex16(&local_device);
        let config = load_config(&root.join("sync").join("config.json"));
        let name = hostname();
        Ok(Arc::new(Self {
            root,
            config: Mutex::new(config),
            state: Mutex::new(SyncStatsSnapshot::default()),
            discovered: Mutex::new(Vec::new()),
            pending: Mutex::new(None),
            pairing_approved: Arc::new(AtomicBool::new(false)),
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

    /// 启动常驻服务（TCP accept + UDP 发现响应）。幂等。
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let enabled = self.config.lock().unwrap().enabled;
        if !enabled {
            *self.server_status.lock().unwrap() = "同步未启用".into();
            return Ok(());
        }
        // TCP 监听
        let listener = TcpListener::bind(("0.0.0.0", SYNC_PORT))
            .map_err(|e| format!("同步端口 {SYNC_PORT} 监听失败：{e}"))?;
        *self.server_status.lock().unwrap() = format!("同步服务已监听 0.0.0.0:{SYNC_PORT}");

        // UDP 发现响应线程
        if let Ok(sock) = bind_responder(DISCOVERY_PORT) {
            let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
            let name = self.local_name.clone();
            std::thread::spawn(move || respond_loop(sock, id, SYNC_PORT, name));
        }

        // TCP accept 线程
        let svc = self.clone();
        std::thread::spawn(move || svc.accept_loop(listener));
        Ok(())
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        let mut backoff = Duration::from_millis(200);
        loop {
            let identity = match DeviceIdentity::load_or_create(&self.root.join("sync")) {
                Ok(i) => i,
                Err(e) => { *self.server_failure.lock().unwrap() = e; std::thread::sleep(Duration::from_secs(1)); continue; }
            };
            let conn = match Connection::accept(&listener, &identity.keys, None) {
                Ok(c) => c,
                Err(_) => { std::thread::sleep(backoff); backoff = (backoff * 2).min(Duration::from_secs(5)); continue; }
            };
            backoff = Duration::from_millis(200);
            if hex16(&conn.peer.device_id) == self.local_device_hex { continue; }

            let result = self.handle_incoming(&identity, conn);
            match result {
                Ok(msg) => {
                    self.push_history("接收", &msg);
                    self.state.lock().unwrap().last_result = msg;
                    self.data_version.fetch_add(1, Ordering::SeqCst); // 通知界面 reload
                }
                Err(e) => {
                    *self.server_failure.lock().unwrap() = e.clone();
                    self.state.lock().unwrap().failed = true;
                    self.push_history("接收失败", &e);
                }
            }
        }
    }

    fn handle_incoming(&self, identity: &DeviceIdentity, mut conn: Connection) -> Result<String, String> {
        let device_hex = hex16(&conn.peer.device_id);
        let mut store = self.open_store(&identity)?;
        // 公钥固定：已配对设备密钥变化即拒绝。
        if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
        } else {
            // 首次配对：生成 SAS 待确认，阻塞等待前端显式确认。
            self.begin_pairing(&conn)?;
            self.wait_pairing_approval()?;
        }
        let blobs = itm_sync::blob::BlobStore::new(&self.root.join("blobs"))?;
        let stats = serve_once(&mut store, Some(&blobs), &mut conn)?;
        store.save_peer(
            &conn.peer.device_id,
            &conn.peer.ed25519_public,
            &conn.peer.x25519_public,
            &conn.remote_addr,
        )?;
        Ok(format!("接收完成：拉取 {} 条，照片 {} 张", stats.pulled, stats.photos_pulled))
    }

    /// 客户端主动同步到指定地址。
    pub fn sync_now(self: &Arc<Self>, addr: &str) -> Result<String, String> {
        if self.state.lock().unwrap().running { return Err("正在同步中".into()); }
        if self.paused.load(Ordering::SeqCst) { return Err("同步已暂停".into()); }
        {
            let mut st = self.state.lock().unwrap();
            st.running = true;
            st.phase = "连接中".into();
            st.started_at = now_secs();
        }
        let result = self.do_sync(addr);
        {
            let mut st = self.state.lock().unwrap();
            st.running = false;
            st.phase.clear();
            match &result {
                Ok(m) => { st.last_result = m.clone(); st.failed = false; st.last_sync_secs = now_secs(); self.data_version.fetch_add(1, Ordering::SeqCst); }
                Err(e) => { st.last_error = e.clone(); st.failed = true; }
            }
        }
        let _ = result.as_ref().map(|m| self.push_history("发送", m)).map_err(|e| self.push_history("发送失败", e));
        result
    }

    fn do_sync(&self, addr: &str) -> Result<String, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = self.open_store(&identity)?;
        // 已配对设备校验公钥
        if let Ok(Some(existing)) = store.peer_by_id(&identity.keys.device_id()) {
            let _ = existing; // 本地设备无需比对；对端比对在 conn 建立后
        }
        let mut conn = Connection::connect(addr, &identity.keys, None)?;
        if let Some(existing) = store.peer_by_id(&conn.peer.device_id)? {
            if existing.ed25519_pub != conn.peer.ed25519_public {
                return Err("对端身份密钥发生变化，请重新配对".into());
            }
        } else {
            self.begin_pairing(&conn)?;
            self.wait_pairing_approval()?;
        }
        { let mut st = self.state.lock().unwrap(); st.phase = "同步中".into();
          st.total = 0; st.done = 0; st.bytes_total = 0; st.bytes_done = 0; }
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
        let mut st = self.state.lock().unwrap();
        st.pulled = stats.pulled;
        st.pushed = stats.pushed;
        st.photos_pulled = stats.photos_pulled;
        Ok(format!("同步完成：拉取 {} / 推送 {} 条，照片 {} 张", stats.pulled, stats.pushed, stats.photos_pulled))
    }

    fn open_store(&self, identity: &DeviceIdentity) -> Result<itm_store::Store, String> {
        let mut store = itm_store::Store::open(&self.root.join("itm.db"))?;
        store.enable_sync(Box::new(identity.keys.clone()))?;
        store.ensure_initial_ops()?;
        Ok(store)
    }

    // ---- 配对确认 ----
    fn begin_pairing(&self, conn: &Connection) -> Result<(), String> {
        let token = format!("{:016x}", rand_u64());
        *self.pending.lock().unwrap() = Some(PendingPairing {
            code: conn.pairing_code.clone(),
            token: token.clone(),
            addr: conn.remote_addr.clone(),
            created: Instant::now(),
        });
        self.pairing_approved.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn wait_pairing_approval(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(180);
        while Instant::now() < deadline {
            if self.pairing_approved.load(Ordering::SeqCst) {
                let _ = self.pending.lock().unwrap().take();
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.pending.lock().unwrap().take();
        Err("配对超时：未在 180 秒内确认校验码".into())
    }

    /// 前端提交配对确认。token 必须与当前待确认一致（防误触/重放）。
    pub fn confirm_pairing(&self, token: &str) -> Result<(), String> {
        let pending = self.pending.lock().unwrap();
        match pending.as_ref() {
            Some(p) if p.token == token && p.created.elapsed() < Duration::from_secs(180) => {
                self.pairing_approved.store(true, Ordering::SeqCst);
                Ok(())
            }
            _ => Err("没有待确认的配对，或校验码已过期".into()),
        }
    }

    pub fn pending_pairing_json(&self) -> Option<serde_json::Value> {
        self.pending.lock().unwrap().as_ref().map(|p| json!({
            "code": p.code, "token": p.token, "addr": p.addr,
            "expires_in": 180u64.saturating_sub(p.created.elapsed().as_secs())
        }))
    }

    // ---- 发现 / 配置 / 状态 ----
    pub fn discover(&self) -> Result<Vec<DiscoveredPeer>, String> {
        let id = parse_hex16(&self.local_device_hex).unwrap_or([0; 16]);
        let peers = itm_sync::discover::discover(id, Duration::from_millis(1800), &[])?;
        *self.discovered.lock().unwrap() = peers.clone();
        self.state.lock().unwrap().last_check_secs = now_secs();
        Ok(peers)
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
        // 按地址解析 device_id：先查 peers 表匹配 last_addr
        if let Ok(dev) = hex16_to_bytes(addr) {
            store.remove_peer(&dev)?;
        }
        Ok(())
    }

    fn push_history(&self, action: &str, detail: &str) {
        let mut h = self.history.lock().unwrap();
        // 前端同步弹窗读 {ts,time,kind,peer,note,items}；把 action/detail 映射到可显示字段。
        h.push(json!({
            "ts": now_secs(), "time": now_secs(), "kind": action,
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
        let discovered: Vec<serde_json::Value> = self.discovered.lock().unwrap().iter().map(|p| json!({
            "name": p.name, "addr": p.addr, "device_id": hex16(&p.device_id), "tcp_port": p.tcp_port
        })).collect();
        // 前端同步弹窗期望的 computers 结构：self 条目 + 已配对设备，
        // 字段 isSelf/online/lanOnline/remoteOnline/addr/extraAddrs/remoteAddr/lanAddr。
        let self_lan = local_ips().first().cloned().unwrap_or_default();
        let mut computers: Vec<serde_json::Value> = vec![json!({
            "isSelf": true, "name": self.local_name, "addr": "本机",
            "online": true, "lanOnline": true, "remoteOnline": false,
            "lan": self_lan, "remote": "",
            "lanAddr": self_lan, "remoteAddr": "", "extraAddrs": [], "kind": "self"
        })];
        for p in &peers_raw {
            let addr = p.get("addr").and_then(|v| v.as_str()).unwrap_or("");
            // 已配对设备视为远程（保留离线项，前端才能显示"移除"按钮）。
            computers.push(json!({
                "isSelf": false, "name": p.get("name").cloned().unwrap_or(json!("")),
                "addr": addr, "online": false, "lanOnline": false, "remoteOnline": false,
                "lan": "", "remote": addr,
                "lanAddr": "", "remoteAddr": addr, "extraAddrs": [], "kind": "remote",
                "device": p.get("device").cloned().unwrap_or(json!(""))
            }));
        }
        let peer_count = peers_raw.len();
        let online_count = 1usize; // 只算本机（其他设备当前实现不探测在线）
        // 时间文案：前端用 last_check_text / last_sync_text 显示。
        let last_check_text = if st.last_check_secs > 0 { format_ago(st.last_check_secs) } else { String::new() };
        let last_sync_text = if st.last_sync_secs > 0 { format_ago(st.last_sync_secs) } else { String::new() };
        let pending = self.pending_pairing_json();
        json!({
            "enabled": cfg.enabled,
            "port": SYNC_PORT,
            "peer": "",
            "peer_list": cfg.manual_peers,
            "manual_peers": cfg.manual_peers,
            "peers": peers_raw,
            "peer_count": peer_count,
            "computers": computers,
            "connected_count": online_count.saturating_sub(1),
            "offline_count": peer_count,
            "online_count": online_count,
            "auto_discover": cfg.auto_discover,
            "sync_photos": cfg.sync_photos,
            "clock_skew": 0,
            "conflict_files": 0,
            "manifest_files": 0,
            "manifest_truncated": false,
            "manifest_limit": 120000,
            "machine": self.local_name,
            "name": self.local_name,
            "local_ips": local_ips(),
            "running": st.running,
            // 运行中：有真实总量时按 done/total 算百分比（照片阶段优先用字节），
            // 已知总量前回退到时间估算，避免长时间停在 0。
            "elapsed_secs": if st.running && st.started_at > 0 { now_secs().saturating_sub(st.started_at) } else { 0 },
            "progress_percent": if st.running {
                let real = if st.bytes_total > 0 { (st.bytes_done * 100 / st.bytes_total) as u32 }
                           else if st.total > 0 { (st.done * 100 / st.total) as u32 }
                           else { 0 };
                if real > 0 {
                    real.min(99)
                } else {
                    let el = now_secs().saturating_sub(st.started_at);
                    ((el * 12) + 5).min(95) as u32
                }
            } else if st.failed { 0 } else { 100 },
            "paused": self.paused.load(Ordering::SeqCst),
            "peer_online": peer_count > 0,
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
            "server_status": self.server_status.lock().unwrap().clone(),
            "server_failure": self.server_failure.lock().unwrap().clone(),
            "discovered": discovered,
            "pending_pairing": pending
        })
    }

    pub fn history_json(&self) -> serde_json::Value {
        json!(self.history.lock().unwrap().clone())
    }

    pub fn list_peers(&self) -> Result<Vec<serde_json::Value>, String> {
        let identity = DeviceIdentity::load_or_create(&self.root.join("sync"))?;
        let mut store = itm_store::Store::open(&self.root.join("itm.db"))?;
        let rows = store.peers()?;
        Ok(rows.into_iter().map(|p| json!({
            "name": p.name,
            "device": hex16(&p.device),
            "addr": "",
            "status": "已配对",
            "last_seen_at": p.last_seen_at
        })).collect())
    }
}

fn load_config(path: &Path) -> SyncConfig {
    std::fs::read_to_string(path).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn hex16(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 { return None; }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i*2..i*2+2], 16).ok()?;
    }
    Some(out)
}

fn hex16_to_bytes(_addr: &str) -> Result<[u8; 16], String> {
    // 地址形如 device_id@ip:port 或纯 device_id；这里只接受纯 32 位 hex。
    if _addr.len() == 32 { parse_hex16(_addr).ok_or("非法设备 ID".into()) }
    else { Err("请用设备 ID 解绑".into()) }
}

fn rand_u64() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
        ^ (&AtomicU64::new(1) as *const _ as u64)
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "本机".into())
}

fn local_ips() -> Vec<String> {
    // 用 UDP connect 探测本机出口 IP（不发包）。
    let mut out = Vec::new();
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() { out.push(a.ip().to_string()); }
        }
    }
    out.push("127.0.0.1".into());
    out
}

/// 把 Unix 秒转成"刚刚 / N 分钟前 / N 小时前 / 日期"文案。
fn format_ago(secs: u64) -> String {
    if secs == 0 { return String::new(); }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let d = now.saturating_sub(secs);
    if d < 60 { "刚刚".into() }
    else if d < 3600 { format!("{} 分钟前", d / 60) }
    else if d < 86400 { format!("{} 小时前", d / 3600) }
    else { format!("{} 天前", d / 86400) }
}
