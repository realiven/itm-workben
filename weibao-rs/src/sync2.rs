//! 自动同步（跨网络，可配合 Tailscale / ZeroTier 使用）。
//!
//! 和旧的「局域网临时通道」不同：这里每台电脑常驻一个同步端口，双方各自
//! 定时拉取对方的变更，不需要谁先点「开启通道」，也没有 15 分钟时效。
//!
//! 核心不是传输通道，而是「变更历史 + 删除墓碑」：
//! - 每个文件记录 size / mtime / 指纹；
//! - 删除文件时写一条墓碑（路径 + 删除时间 + 哪台机器删的）；
//! - 同步时比较双方状态：删除时间较新就删，修改时间较新就覆盖。
//!
//! 所以 A 删掉一张照片，B 下一次拉取时会看到墓碑，把本地那张也删掉，
//! 而不是因为「B 还有」又把照片传回 A。同步记录里会写明删了哪个文件。
//!
//! 只同步 `data/` 下的业务数据；账号、日志、本机配置、缩略图缓存不参与。
//! 对端地址可以是局域网 IP、Tailscale 的 100.x 地址或 MagicDNS 域名。

use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const DEFAULT_PORT: u16 = 17878;
/// 墓碑保留 180 天：足够覆盖“两台电脑几个月没同时开机”的情况，
/// 又不会让墓碑表无限增长。
const TOMB_KEEP_SECS: u64 = 180 * 24 * 3600;
// 单份清单最多带多少个文件条目。早年定 3 万，本意是防单次清单过大；
// 实际大项目（二十多栋楼 × 12 个月 × 多张照片）很容易越过，越过后按路径
// 字典序截断，后面的文件永远同步不过去，而且界面上一点提示都没有。
// 现在放宽到 12 万（清单约 10 MB 量级，局域网内几十毫秒），真越界时
// 由 status_json 的 manifest_truncated 在同步面板里明确告警。
const MAX_ENTRIES: usize = 120_000;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) const ITEM_TS: &str = "_同步时间";
/// 台账条目里每个业务字段「最后一次被修改」的时间（秒）。
/// 保存时只给真正变了的字段记时间，同步合并按字段比较：
/// 只有一边改过就取那一边（清空也算改），两边都改才取较晚的一次。
pub(crate) const FIELD_TS: &str = "_字段时间";
pub(crate) const LEDGER_FIELDS: [&str; 6] = [
    "发现日期",
    "楼宇名称",
    "问题描述",
    "销号日期",
    "维修人员",
    "备注",
];
/// 旧版本（1.4.0 测试构建）用过的同步标记，合并时顺手清掉。
pub(crate) const LEGACY_SYNCED: &str = "_同步版本";

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn data_dir(root: &Path) -> PathBuf {
    root.join("data")
}

fn sync_dir(root: &Path) -> PathBuf {
    root.join("data").join(".sync")
}

// ==================== 三方合并的“共同祖先” ====================
//
// Git / Syncthing 的思路：合并前先留一份“上次双方一致时的内容”做基线。
// 下次同步先拿基线和两边比：
//   - 只有本机改过：直接取本机；
//   - 只有对方改过：直接取对方；
//   - 两边都改过：才进入按字段/按条目合并。
// 这样不依赖两台电脑的时钟是否一致，旧版本客户端没有时间戳也不会判错。
// 基线只放在 .sync/base 里，不参与数据同步，也不占备份包。

fn base_dir(root: &Path) -> PathBuf {
    sync_dir(root).join("base")
}

fn base_path(root: &Path, rel: &str) -> Option<PathBuf> {
    Some(base_dir(root).join(safe_rel(rel)?))
}

fn load_base(root: &Path, rel: &str) -> Option<Value> {
    let p = base_path(root, rel)?;
    fs::read_to_string(p)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

fn save_base(root: &Path, rel: &str, v: &Value) {
    let Some(p) = base_path(root, rel) else {
        return;
    };
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(v) {
        let _ = write_atomic(&p, &bytes);
    }
}

fn remove_base(root: &Path, rel: &str) {
    if let Some(p) = base_path(root, rel) {
        let _ = fs::remove_file(p);
    }
}

/// 首次升级后补齐基线：只有双方清单里哈希完全一致的文件，才说明两边
/// 手里是同一份内容，可以作为“共同祖先”。只看本机索引不行——本机刚合并
/// 出来、对方还没拿到时，索引也是新的，会把未共识内容误当基线。
fn seed_bases(root: &Path, local: &Manifest, remote: &Manifest) {
    let remote_hash: BTreeMap<&str, &str> = remote
        .entries
        .iter()
        .filter(|e| e.deleted_at == 0)
        .map(|e| (e.path.as_str(), e.hash.as_str()))
        .collect();
    for e in &local.entries {
        if e.deleted_at != 0 || !is_merge_file(&e.path) {
            continue;
        }
        if remote_hash.get(e.path.as_str()).copied() != Some(e.hash.as_str()) {
            continue;
        }
        if base_path(root, &e.path)
            .map(|p| p.exists())
            .unwrap_or(false)
        {
            continue;
        }
        let p = data_dir(root).join(&e.path);
        if let Ok(text) = fs::read_to_string(p) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                save_base(root, &e.path, &v);
            }
        }
    }
}

fn random_hex(n: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    while out.len() < n {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out.truncate(n);
    out
}

fn hash_bytes(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

// ---------- 配置 ----------

/// 每台已配对电脑的名称、两个地址和来源，用于同步详情的电脑列表。
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct PeerMeta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub lan: String,
    #[serde(default)]
    pub remote: String,
    /// lan / remote
    #[serde(default)]
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    /// 本机自己的同步密钥：配对时交给对方，对方据此认我们这台机器。
    #[serde(default)]
    pub key: String,
    /// 旧版单对端字段，只用于读取老配置；新配置统一写 peers。
    #[serde(default)]
    pub peer: String,
    /// 对端地址列表（host:port）。自动发现和连接码会自动往里加，用户不用手填。
    #[serde(default)]
    pub peers: Vec<String>,
    /// 已配对设备的密钥。配对时自动交换，之后双方互相认这台机器。
    #[serde(default)]
    pub trusted: Vec<String>,
    /// 自动发现同一局域网/虚拟内网里的其它本软件（默认开）。
    #[serde(default = "default_true")]
    pub auto_discover: bool,
    /// 用户手动填过的异网地址（含本机地址，仅用于界面回显）。
    #[serde(default)]
    pub manual_peers: Vec<String>,
    /// 每台已配对电脑的名称/局域网 IP/远程 IP/来源。
    #[serde(default)]
    pub peer_meta: std::collections::BTreeMap<String, PeerMeta>,
    #[serde(default = "default_true")]
    pub sync_photos: bool,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // 默认开启：装好打开就能自动发现、自动同步；用户主动关掉才停。
            enabled: true,
            port: DEFAULT_PORT,
            key: random_hex(20),
            peer: String::new(),
            peers: Vec::new(),
            trusted: Vec::new(),
            auto_discover: true,
            manual_peers: Vec::new(),
            peer_meta: std::collections::BTreeMap::new(),
            sync_photos: true,
        }
    }
}

/// 给发现模块用：本机机器 id 和电脑名。
pub(crate) fn machine_info(root: &Path) -> (String, String) {
    let m = machine(root);
    (m.id, m.name)
}

/// 是否本机地址（回环，或本机默认出口 IP）。
/// 同一台电脑同时开开发版/在用版时，UDP 广播会让两个实例互相自动配对，
/// 测试数据就顺着同步写进真实数据。这里直接排除本机，避免自己同步自己。
pub(crate) fn is_self_ip(ip: &std::net::IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let s = ip.to_string();
    local_ips().iter().any(|x| x == &s)
}

fn peer_is_self(peer: &str) -> bool {
    let (host, _) = match split_peer(peer, 0) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") || host == "::1" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| is_self_ip(&ip))
        .unwrap_or(false)
}

/// 老配置里的单个 peer 合并进 peers，去重后返回所有对端。
/// 历史配置里可能残留本机地址（同机测试实例留下的），读取时直接忽略。
pub fn peer_list(cfg: &Config) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        let s = s.trim();
        if !s.is_empty() && !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    };
    for p in &cfg.peers {
        push(p);
    }
    if !cfg.peer.trim().is_empty() {
        push(&cfg.peer);
    }
    out.retain(|p| !peer_is_self(p));
    out
}

fn config_path(root: &Path) -> PathBuf {
    sync_dir(root).join("config.json")
}

fn config_bak_path(root: &Path) -> PathBuf {
    sync_dir(root).join("config.json.bak")
}

/// 同步配置的读改写都走这把锁：后台配对、保存远程 IP、移除电脑可能同时
/// 发生，不能各自拿着旧配置整份覆盖，否则会丢掉刚配好的电脑。
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

fn read_config_file(path: &Path) -> Option<Config> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Config>(&t).ok())
}

/// 修正老配置里的字段。返回 true 表示需要写回。
fn normalize_config(c: &mut Config) -> bool {
    let mut dirty = false;
    if c.port == 0 {
        c.port = DEFAULT_PORT;
        dirty = true;
    }
    if c.key.is_empty() {
        c.key = random_hex(20);
        dirty = true;
    }
    // 现场照片始终参与同步。界面从 v1.4.6 起移除了「同步现场照片」开关，
    // 老配置里的 false 必须迁回 true，否则升级后照片会静默停止同步，
    // 而用户已经没有任何地方能把它打开。
    if !c.sync_photos {
        c.sync_photos = true;
        dirty = true;
    }
    dirty
}

/// 读配置；主文件丢了/坏了就退到 `.bak`，不轻易重建默认值。
/// 必须在持有 CONFIG_LOCK 时调用。
fn read_or_recover(root: &Path) -> (Config, bool, bool) {
    let p = config_path(root);
    let bak = config_bak_path(root);
    if let Some(c) = read_config_file(&p) {
        return (c, false, false);
    }
    if p.exists() {
        // 文件在但解析不了：留个证据，别当成“没配置”把配对信息全重置。
        let bad = sync_dir(root).join(format!("config.json.corrupt-{}", now_secs()));
        let _ = fs::rename(&p, &bad);
    }
    if let Some(c) = read_config_file(&bak) {
        return (c, true, false);
    }
    (Config::default(), false, true)
}

pub fn load_config(root: &Path) -> Config {
    let _ = fs::create_dir_all(sync_dir(root));
    let (c, recovered) = {
        let _g = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut c, recovered, created) = read_or_recover(root);
        let normalized = normalize_config(&mut c);
        if recovered || created || normalized {
            let _ = save_config_locked(root, &c);
        }
        (c, recovered)
    };
    if recovered {
        // 同步记录里留一条，用户以后能看到“配置恢复过”，不是悄悄变了。
        add_history(
            root,
            "警告",
            "",
            "同步配置丢失或损坏，已从备份恢复：已配对电脑、远程 IP 和密钥都保留",
            "",
        );
    }
    c
}

fn save_config_locked(root: &Path, c: &Config) -> Result<(), String> {
    let _ = fs::create_dir_all(sync_dir(root));
    let text = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
    let target = config_path(root);
    let bak = config_bak_path(root);
    // 临时文件名带进程号：两个实例也不会互相写坏同一个 tmp。
    let tmp = sync_dir(root).join(format!("config.json.{}.tmp", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("保存同步配置失败：{e}"))?;
        f.write_all(text.as_bytes())
            .map_err(|e| format!("保存同步配置失败：{e}"))?;
        f.sync_all()
            .map_err(|e| format!("保存同步配置失败：{e}"))?;
    }
    // 先把上一份配置留成 .bak，再替换正式文件。以前是“先删再改名”，
    // 删完改名之前正好有线程读配置，会读到“没有配置”而重建默认值，
    // 已配对电脑、手动远程 IP、密钥全部丢失（2026-12-10 现场故障）。
    let _ = fs::remove_file(&bak);
    let had_old = target.exists();
    if had_old {
        fs::rename(&target, &bak).map_err(|e| format!("保存同步配置失败：{e}"))?;
    }
    if let Err(e) = fs::rename(&tmp, &target) {
        // 替换失败就把旧配置放回去，不能留下“有 tmp、没正式文件”的状态。
        if had_old {
            let _ = fs::rename(&bak, &target);
        }
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存同步配置失败：{e}"));
    }
    Ok(())
}

/// 读-改-写一次配置：整个过程中别的线程不会插进来整份覆盖。
/// 配对、移除电脑、保存远程 IP 这类操作必须基于最新配置修改。
pub fn update_config<R>(root: &Path, f: impl FnOnce(&mut Config) -> R) -> Result<R, String> {
    let _g = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut c, _, _) = read_or_recover(root);
    normalize_config(&mut c);
    let r = f(&mut c);
    save_config_locked(root, &c)?;
    Ok(r)
}

pub fn remove_peer(root: &Path, addr: &str) -> Result<(), String> {
    let addr = addr.trim();
    if addr.is_empty() {
        return Err("要移除的电脑地址为空".into());
    }
    let removed = update_config(root, |cfg| {
        let before = cfg.peers.len();
        cfg.peers.retain(|p| p != addr);
        if cfg.peer == addr {
            cfg.peer.clear();
        }
        cfg.peers.len() != before
    })?;
    if !removed {
        return Err("没有找到这台电脑".into());
    }
    with_status(|s| s.peers.retain(|p| p.addr != addr));
    Ok(())
}

// ---------- 机器标识 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Machine {
    id: String,
    name: String,
}

fn machine_path(root: &Path) -> PathBuf {
    sync_dir(root).join("machine.json")
}

fn machine(root: &Path) -> Machine {
    // 状态条每几秒读一次、发现广播每 10 秒读一次；机器标识根本不会变，
    // 缓存起来，避免常驻后台反复 create_dir_all + 读文件。
    static CACHE: OnceLock<Mutex<Option<(PathBuf, Machine)>>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(c) = slot.lock() {
        if let Some((r, m)) = c.as_ref() {
            if r == root {
                return m.clone();
            }
        }
    }

    let _ = fs::create_dir_all(sync_dir(root));
    if let Some(m) = fs::read_to_string(machine_path(root))
        .ok()
        .and_then(|t| serde_json::from_str::<Machine>(&t).ok())
    {
        if !m.id.is_empty() {
            if let Ok(mut c) = slot.lock() {
                *c = Some((root.to_path_buf(), m.clone()));
            }
            return m;
        }
    }
    let name = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "本机".to_string());
    let m = Machine {
        id: random_hex(16),
        name,
    };
    let _ = fs::write(
        machine_path(root),
        serde_json::to_string_pretty(&m).unwrap_or_default(),
    );
    if let Ok(mut c) = slot.lock() {
        *c = Some((root.to_path_buf(), m.clone()));
    }
    m
}

// ---------- 墓碑 ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Tomb {
    at: u64,
    by: String,
    #[serde(default)]
    note: String,
}

fn tombs_path(root: &Path) -> PathBuf {
    sync_dir(root).join("tombstones.json")
}

fn tombs_bak_path(root: &Path) -> PathBuf {
    sync_dir(root).join("tombstones.json.bak")
}

/// 墓碑表读写的互斥锁：同步线程和保存线程会同时碰它，
/// 不能一边“删了正式文件还没改名”一边被读到空表。
fn tomb_file_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn load_tombs(root: &Path) -> BTreeMap<String, Tomb> {
    let read = |p: PathBuf| {
        fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str::<BTreeMap<String, Tomb>>(&t).ok())
    };
    // 正式文件读不到（正好在替换 / 被写坏）就退到上一份 .bak。
    // 以前直接返回空表，会让对端清单里的删除墓碑被当成“还没落过本机”，
    // 同一批文件每轮都重复“删除”一次（2026-12-10 现场日志实测 61 项刷 46 次）。
    read(tombs_path(root))
        .or_else(|| read(tombs_bak_path(root)))
        .unwrap_or_default()
}

fn save_tombs(root: &Path, m: &BTreeMap<String, Tomb>) {
    let _g = tomb_file_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = fs::create_dir_all(sync_dir(root));
    let Ok(text) = serde_json::to_string(m) else {
        return;
    };
    // 临时名带进程号，避免两个写入方互相覆盖同一个 tmp。
    let tmp = sync_dir(root).join(format!("tombstones.json.{}.tmp", std::process::id()));
    let target = tombs_path(root);
    let bak = tombs_bak_path(root);
    {
        let Ok(mut f) = fs::File::create(&tmp) else {
            return;
        };
        if f.write_all(text.as_bytes()).is_err() || f.sync_all().is_err() {
            let _ = fs::remove_file(&tmp);
            return;
        }
    }
    // 先把上一份留成 .bak，再原子替换；中间的空档由 load_tombs 的 .bak 兜底。
    let _ = fs::remove_file(&bak);
    let had_old = target.exists();
    if had_old && fs::rename(&target, &bak).is_err() {
        let _ = fs::remove_file(&tmp);
        return;
    }
    if fs::rename(&tmp, &target).is_err() {
        if had_old {
            let _ = fs::rename(&bak, &target);
        }
        let _ = fs::remove_file(&tmp);
    }
}

fn tomb_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

// ---------- 条目级墓碑 ----------
//
// 文件级墓碑解决“删了一张照片”；这里解决“删了某个月记录里的一个楼栋/一个承租单位”。
// 否则按条目合并时，对方旧文件里的那条会被当成“对方独有”又合并回来。

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ItemTomb {
    at: u64,
    by: String,
    #[serde(default)]
    note: String,
}

type ItemTombs = BTreeMap<String, ItemTomb>;

fn item_tombs_path(root: &Path) -> PathBuf {
    sync_dir(root).join("item_tombstones.json")
}

fn item_key(file: &str, key: &str) -> String {
    // 用不可见分隔符，避免单位名/楼栋名里本身带 # 或 / 时撞车。
    format!("{file}\u{1f}{key}")
}

/// 单条异常项的删除墓碑键（楼栋 + 系统 + 异常 id），供保存和合并两端共用。
pub(crate) fn anomaly_tomb_key(building: &str, system: &str, id: &str) -> String {
    format!("anomaly\u{1f}{building}\u{1f}{system}\u{1f}{id}")
}

fn load_item_tombs(root: &Path) -> ItemTombs {
    let now = now_secs();
    let mut m: ItemTombs = fs::read_to_string(item_tombs_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    m.retain(|_, t| now.saturating_sub(t.at) <= TOMB_KEEP_SECS);
    m
}

fn save_item_tombs(root: &Path, m: &ItemTombs) {
    let _ = fs::create_dir_all(sync_dir(root));
    if let Ok(text) = serde_json::to_string(m) {
        let tmp = sync_dir(root).join("item_tombstones.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let target = item_tombs_path(root);
            let _ = fs::remove_file(&target);
            let _ = fs::rename(&tmp, &target);
        }
    }
}

pub fn mark_item_deleted(root: &Path, file: &str, keys: &[String], note: &str) {
    if keys.is_empty() {
        return;
    }
    let _g = tomb_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut tombs = load_item_tombs(root);
    let by = machine(root).id;
    let at = now_secs();
    for k in keys {
        tombs.insert(
            item_key(file, k),
            ItemTomb {
                at,
                by: by.clone(),
                note: note.to_string(),
            },
        );
    }
    save_item_tombs(root, &tombs);
}

pub(crate) fn item_key_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    // 台账/异常条目用稳定 id；系统用名称。
    if let Some(s) = v.get("id").and_then(|x| x.as_str()) {
        if !s.trim().is_empty() {
            return s.to_string();
        }
    }
    if let Some(s) = v.get("名称").and_then(|x| x.as_str()) {
        return s.to_string();
    }
    serde_json::to_string(v).unwrap_or_default()
}

/// 业务层删除文件后调用：把路径变成墓碑，下一次同步时对方才会删。
/// `note` 是给人看的说明（如「删除承租单位照片 2026-12/某某 家」）。
pub fn mark_deleted(root: &Path, items: &[(String, String)]) {
    if items.is_empty() {
        return;
    }
    let _g = tomb_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut tombs = load_tombs(root);
    let by = machine(root).id;
    let at = now_secs();
    for (path, note) in items {
        tombs.insert(
            path.clone(),
            Tomb {
                at,
                by: by.clone(),
                note: note.clone(),
            },
        );
    }
    save_tombs(root, &tombs);
}

/// 从回收站恢复项目时调用：摘掉这些路径的删除墓碑。
/// 不摘的话，下一次同步会把刚恢复的文件又当成“已删除”删掉。
pub fn clear_deleted(root: &Path, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let _g = tomb_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut tombs = load_tombs(root);
    let mut changed = false;
    for p in paths {
        if tombs.remove(p).is_some() {
            changed = true;
        }
    }
    if changed {
        save_tombs(root, &tombs);
    }
}

// ---------- 同步历史（给用户看“删了哪一个”） ----------

#[derive(Serialize, Deserialize, Clone, Debug)]
struct HistItem {
    ts: u64,
    kind: String,
    path: String,
    note: String,
    /// 这一轮是跟哪台电脑同步的（对端清单里的机器名）。
    /// 旧记录没有这个字段，读取时按空字符串兼容。
    #[serde(default)]
    peer: String,
    /// 具体同步了哪些条目（楼栋 / 单位 / 隐患内容等）。
    /// 旧记录没有这个字段，读取时按空数组兼容。
    #[serde(default)]
    items: Vec<String>,
}

fn history_path(root: &Path) -> PathBuf {
    sync_dir(root).join("history.jsonl")
}

fn history_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn add_history(root: &Path, kind: &str, path: &str, note: &str, peer: &str) {
    add_history_items(root, kind, path, note, peer, Vec::new());
}

fn add_history_items(
    root: &Path,
    kind: &str,
    path: &str,
    note: &str,
    peer: &str,
    items: Vec<String>,
) {
    let _g = history_lock().lock().unwrap_or_else(|e| e.into_inner());
    let _ = fs::create_dir_all(sync_dir(root));
    let p = history_path(root);
    if let Ok(meta) = fs::metadata(&p) {
        if meta.len() > 1024 * 1024 {
            // 保留最近 500 行，避免长期同步把文件撑大
            if let Ok(text) = fs::read_to_string(&p) {
                let keep: Vec<&str> = text.lines().rev().take(500).collect();
                let rebuilt: Vec<&str> = keep.into_iter().rev().collect();
                let _ = fs::write(&p, rebuilt.join("\n") + "\n");
            }
        }
    }
    let line = serde_json::to_string(&HistItem {
        ts: now_secs(),
        kind: kind.to_string(),
        path: path.to_string(),
        note: note.to_string(),
        peer: peer.to_string(),
        items,
    })
    .unwrap_or_default();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
        use std::io::Write;
        let _ = writeln!(f, "{line}");
    }
}

pub fn read_history(root: &Path, limit: usize) -> Vec<Value> {
    // 同步弹窗打开时会定时读历史；文件最多 1MB，但每 5 秒重新读+解析也浪费。
    // 按文件 mtime/长度缓存，只有真的同步过才重新读。
    static CACHE: OnceLock<Mutex<Option<(PathBuf, Option<SystemTime>, u64, Vec<Value>)>>> =
        OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new(None));
    let path = history_path(root);
    let meta = fs::metadata(&path).ok();
    let stamp = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.map(|m| m.len()).unwrap_or(0);

    let items: Vec<Value> = if let Ok(c) = slot.lock() {
        match c.as_ref() {
            Some((r, t, l, items)) if r == root && *t == stamp && *l == len => items.clone(),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let items = if items.is_empty() {
        let text = fs::read_to_string(&path).unwrap_or_default();
        // 只保留最近 200 条足够界面用；调用方最多要 100 条。
        let fresh: Vec<Value> = text
            .lines()
            .rev()
            .take(200)
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect();
        if let Ok(mut c) = slot.lock() {
            *c = Some((root.to_path_buf(), stamp, len, fresh.clone()));
        }
        fresh
    } else {
        items
    };

    items
        .into_iter()
        .take(limit)
        .map(|v| {
            json!({
                "ts": v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0),
                "time": fmt_time(v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0)),
                "kind": v.get("kind").and_then(|x| x.as_str()).unwrap_or(""),
                "path": v.get("path").and_then(|x| x.as_str()).unwrap_or(""),
                "note": v.get("note").and_then(|x| x.as_str()).unwrap_or(""),
                "peer": v.get("peer").and_then(|x| x.as_str()).unwrap_or(""),
                "items": v.get("items").and_then(|x| x.as_array()).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

fn fmt_time(ts: u64) -> String {
    if ts == 0 {
        return "—".to_string();
    }
    let secs = ts + 8 * 3600;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 + doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------- 文件清单 ----------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct CacheEntry {
    size: u64,
    mtime: u64,
    hash: String,
}

type Index = BTreeMap<String, CacheEntry>;

fn index_path(root: &Path) -> PathBuf {
    sync_dir(root).join("index.json")
}

fn load_index(root: &Path) -> Index {
    fs::read_to_string(index_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_index(root: &Path, idx: &Index) -> bool {
    if load_index(root) == *idx {
        return false;
    }
    let _ = fs::create_dir_all(sync_dir(root));
    if let Ok(text) = serde_json::to_string(idx) {
        let tmp = sync_dir(root).join("index.json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::remove_file(index_path(root));
            return fs::rename(&tmp, index_path(root)).is_ok();
        }
    }
    false
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Entry {
    path: String,
    size: u64,
    mtime: u64,
    hash: String,
    /// 0 = 文件存在；>0 = 该时间点被删除。
    deleted_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Manifest {
    machine: String,
    name: String,
    version: String,
    entries: Vec<Entry>,
    /// 条目级删除墓碑（文件内删掉的楼栋/承租单位）。
    /// 必须随清单传给对端，否则对端只知道“我这里还有这一条”，
    /// 无法区分“对方从来没有”还是“对方刚删掉”。
    #[serde(default)]
    item_tombs: BTreeMap<String, ItemTomb>,
    /// 发清单这一端的当前时间（秒）。只用来提示两台电脑时间差太大，
    /// 不参与“谁先谁后”的判断（先后靠基线和字段时间）。
    #[serde(default)]
    now: u64,
}

fn is_local_only_name(name: &str) -> bool {
    matches!(
        name,
        "accounts.json"
            | "login_sessions.json"
            | "schema.json"
            | "update.log"
            | "apply_update.ps1"
            | ".shortcut-version"
    ) || name.contains(".bak-")
        // write_atomic 写到一半被强杀时会留下 .sync-tmp-*；内容不完整，
        // 绝不能当成正式数据扫进清单同步出去（否则对端会收到半截垃圾）。
        || name.starts_with(".sync-tmp-")
        || name.starts_with(".backup_")
        || name.starts_with(".restore_upload_")
        || name.ends_with(".tmp")
        // 升级包是本机下载、本机用的临时文件：同步过去毫无意义，反而会在
        // 两台电脑同时下载时反复冲突（2026-12-04 对端日志实测）。升级成功后
        // 脚本会删掉它，失败时留在原地也不该被同步。下载中间没有临时文件，
        // curl 直接写最终 zip，所以按名字整体排除。
        || (name.starts_with("update-") && name.ends_with(".zip"))
}

fn is_skip_dir(name: &str) -> bool {
    matches!(name, ".sync" | ".thumbs" | ".browser-profile" | "logs")
}

fn is_photo_path(rel: &str) -> bool {
    rel.starts_with("photos/") || rel.starts_with("tenant_photos/")
}

fn fingerprint(path: &Path, size: u64, mtime: u64) -> String {
    // 照片动辄几百 KB 到几 MB，2000 多张全量读一遍要几十秒。
    // 照片文件名本身已经带序号/时间，内容被原地替换的概率极低，
    // 用 size+mtime 做指纹足够；文本 JSON 则读内容算真哈希。
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let is_img = matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp");
    if is_img || size > 4 * 1024 * 1024 {
        // 不能把 mtime 放进指纹：从对方下载后本机 mtime 会变成“现在”，
        // 两边指纹永远不同，下一次同步又会当成冲突。照片文件名本身唯一，
        // 用大小做跨机稳定的指纹即可。
        return format!("s{size}");
    }
    fs::read(path)
        .map(|b| hash_bytes(&b))
        .unwrap_or_else(|_| format!("u{size}-{mtime}"))
}

fn walk(dir: &Path, data: &Path, out: &mut Vec<(String, u64, u64)>, sync_photos: bool) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_local_only_name(name) {
            continue;
        }
        let Ok(rel) = p.strip_prefix(data) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if p.is_dir() {
            if is_skip_dir(name) {
                continue;
            }
            if !sync_photos && is_photo_path(&rel) {
                continue;
            }
            walk(&p, data, out, sync_photos);
        } else if p.is_file() {
            // 关闭「同步现场照片」时，photos/ 与 tenant_photos/ 根目录下直接
            // 放的文件也要跳过；以前只过滤子目录，根目录文件会漏网。
            if !sync_photos && is_photo_path(&rel) {
                continue;
            }
            let Ok(meta) = fs::metadata(&p) else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((rel, meta.len(), mtime));
        }
    }
}

fn build_manifest(root: &Path, sync_photos: bool) -> Manifest {
    let data = data_dir(root);
    let m = machine(root);
    let old_index = load_index(root);
    let mut files = Vec::new();
    if data.exists() {
        walk(&data, &data, &mut files, sync_photos);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let total_files = files.len();
    MANIFEST_FILES.store(total_files, Ordering::Relaxed);
    let truncated = total_files > MAX_ENTRIES;
    MANIFEST_TRUNCATED.store(truncated, Ordering::Relaxed);
    if truncated {
        files.truncate(MAX_ENTRIES);
        // 只在数量变化时记一次，免得每 20 秒一轮都刷屏。
        if MANIFEST_WARNED_AT.swap(total_files, Ordering::Relaxed) != total_files {
            eprintln!(
                "[sync2] 数据文件过多：本轮扫描到 {} 个，超过上限 {}，超出的部分本轮不同步",
                total_files, MAX_ENTRIES
            );
        }
    } else {
        MANIFEST_WARNED_AT.store(0, Ordering::Relaxed);
    }

    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut next_index = Index::new();
    for (rel, size, mtime) in files {
        let hash = match old_index.get(&rel) {
            Some(c) if c.size == size && c.mtime == mtime => c.hash.clone(),
            _ => fingerprint(&data.join(&rel), size, mtime),
        };
        next_index.insert(
            rel.clone(),
            CacheEntry {
                size,
                mtime,
                hash: hash.clone(),
            },
        );
        entries.insert(
            rel.clone(),
            Entry {
                path: rel,
                size,
                mtime,
                hash,
                deleted_at: 0,
            },
        );
    }

    // 兜底：上次索引里有、这次磁盘上消失的文件，自动补墓碑。
    // 正常删除路径都会调 mark_deleted；这一层防的是异常退出、手工删文件
    // 等没走到业务代码的情况。
    //
    // 注意条件顺序：以前写成 `sync_photos || (!照片 && 不在清单 && 无墓碑)`，
    // sync_photos 恒为 true 时整句直接短路成立，于是每一轮都把索引里**所有**
    // 文件（包括好端端存在的）重写成“文件已不在本机”墓碑，时间戳也被刷新，
    // 既污染墓碑表，又会让回收站恢复的旧文件被误判成“比删除更旧”。
    let now = now_secs();
    let mut tombs = load_tombs(root);
    let mut changed = false;
    for old_path in old_index.keys() {
        if entries.contains_key(old_path) || tombs.contains_key(old_path) {
            continue;
        }
        if !sync_photos && is_photo_path(old_path) {
            continue;
        }
        tombs.insert(
            old_path.clone(),
            Tomb {
                at: now,
                by: m.id.clone(),
                note: "文件已不在本机".to_string(),
            },
        );
        changed = true;
    }
    // 文件已经回到磁盘上的旧墓碑要清掉：它只对“真的没有这个文件”有意义，
    // 留着会越积越多，还可能干扰回收站恢复后的判断。
    let before = tombs.len();
    tombs.retain(|path, _| !entries.contains_key(path));
    if tombs.len() != before {
        changed = true;
    }
    if changed {
        save_tombs(root, &tombs);
    }

    for (path, t) in &tombs {
        if now.saturating_sub(t.at) > TOMB_KEEP_SECS {
            continue;
        }
        if !sync_photos && is_photo_path(path) {
            continue;
        }
        if entries.contains_key(path) {
            continue;
        }
        entries.insert(
            path.clone(),
            Entry {
                path: path.clone(),
                size: 0,
                mtime: 0,
                hash: String::new(),
                deleted_at: t.at,
            },
        );
    }

    save_index(root, &next_index);
    Manifest {
        machine: m.id,
        name: m.name,
        version: env!("CARGO_PKG_VERSION").to_string(),
        entries: entries.into_values().collect(),
        item_tombs: load_item_tombs(root),
        now: now_secs(),
    }
}

// ---------- 对比与应用 ----------

#[derive(Debug)]
enum Action {
    Pull(Entry),
    Delete(Entry),
    Conflict(Entry),
    /// 两边都改过同一个 JSON 文件：按楼栋/单位/系统/字段合并，而不是整文件覆盖。
    Merge(Entry),
}

fn is_map_file(path: &str) -> bool {
    (path.starts_with("records/") || path.starts_with("tenant_records/")) && path.ends_with(".json")
}

fn is_merge_file(path: &str) -> bool {
    if is_map_file(path) {
        return true;
    }
    (path.starts_with("projects/")
        || path.starts_with("tenant_base/")
        || path.starts_with("ledger/"))
        && path.ends_with(".json")
}

/// 取较晚的日期。ISO 日期字符串可以直接按字典序比较。
fn later_date(l: &str, r: &str) -> String {
    let lt = l.trim();
    let rt = r.trim();
    if lt.is_empty() {
        return rt.to_string();
    }
    if rt.is_empty() {
        return lt.to_string();
    }
    if rt > lt {
        rt.to_string()
    } else {
        lt.to_string()
    }
}

fn status_rank(s: &str) -> u8 {
    match s {
        "异常" | "有问题" => 4,
        "部分异常" => 3,
        "正常" => 2,
        "未检查" => 1,
        _ => 0,
    }
}

fn worse_status(l: &str, r: &str) -> String {
    // 安全检查宁可多报：两边不一致时保留更严重的状态，避免漏掉隐患。
    if status_rank(r) > status_rank(l) {
        r.to_string()
    } else {
        l.to_string()
    }
}

fn union_array(l: &Value, r: &Value) -> Value {
    let mut out: Vec<Value> = l.as_array().cloned().unwrap_or_default();
    let mut seen: Vec<String> = out.iter().map(item_key_text).collect();
    for item in r.as_array().cloned().unwrap_or_default() {
        let k = item_key_text(&item);
        if !seen.contains(&k) {
            seen.push(k);
            out.push(item);
        }
    }
    Value::Array(out)
}

/// 去掉同步内部标记，只留业务内容。三方合并比较“改没改”时用。
pub(crate) fn strip_sync_meta(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove(ITEM_TS);
            m.remove(FIELD_TS);
            m.remove(LEGACY_SYNCED);
            for (_, x) in m.iter_mut() {
                strip_sync_meta(x);
            }
        }
        Value::Array(a) => {
            for x in a.iter_mut() {
                strip_sync_meta(x);
            }
        }
        _ => {}
    }
}

/// 业务内容是否相同（忽略 `_同步时间` / `_字段时间`，数组顺序不同也算相同）。
/// 合并结果总是“本地顺序优先”，两边顺序不同时如果按顺序比，会被误判成
/// “两边都改过”，白白制造冲突。
pub(crate) fn content_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let mut x = a.clone();
    let mut y = b.clone();
    strip_sync_meta(&mut x);
    strip_sync_meta(&mut y);
    same_json_ignoring_order(&x, &y)
}

/// 三方合并（Git 的规则）：返回 Some 表示“只有一边改过或都没改”，直接采用；
/// None 表示两边都改过，需要继续按字段/条目合并。
fn three_way_take(l: &Value, r: &Value, base: Option<&Value>) -> Option<Value> {
    let b = base?;
    let l_changed = !content_eq(l, b);
    let r_changed = !content_eq(r, b);
    if !l_changed && !r_changed {
        return Some(l.clone());
    }
    if l_changed && !r_changed {
        return Some(l.clone());
    }
    if !l_changed && r_changed {
        return Some(r.clone());
    }
    None
}

/// 合并后是否可以把结果推进成新的“共同祖先”。
///
/// 只有在能确定双方手里都有这份内容时才推进：
/// - 只有一边相对基线改过，且合并结果就是那一边；
/// - 或两边本来就一致。
/// 两边都改过、合并出来的新内容对方还没拿到时，基线不动，宁可下一轮再判。
fn can_advance_base(
    l: &Value,
    r: &Value,
    merged: &Value,
    base: Option<&Value>,
) -> bool {
    if content_eq(l, r) {
        return true;
    }
    let Some(b) = base else {
        return false;
    };
    let local_same = content_eq(l, b);
    let remote_same = content_eq(r, b);
    (local_same && content_eq(merged, r)) || (remote_same && content_eq(merged, l))
}

/// 合并结果里到底哪几个业务字段不一样，给同步记录写人话说明用。
fn changed_fields_brief(l: &Value, r: &Value) -> String {
    let mut names: Vec<String> = Vec::new();
    collect_changed_names(l, r, "", &mut names);
    names.retain(|s| !s.is_empty());
    names.dedup();
    names.truncate(6);
    if names.is_empty() {
        "内容".to_string()
    } else {
        names.join("、")
    }
}

fn collect_changed_names(a: &Value, b: &Value, key: &str, out: &mut Vec<String>) {
    if out.len() >= 6 || a == b {
        return;
    }
    match (a, b) {
        (Value::Object(oa), Value::Object(ob)) => {
            for k in oa.keys().chain(ob.keys()) {
                if k == ITEM_TS || k == FIELD_TS || k == LEGACY_SYNCED {
                    continue;
                }
                collect_changed_names(
                    oa.get(k).unwrap_or(&Value::Null),
                    ob.get(k).unwrap_or(&Value::Null),
                    k,
                    out,
                );
            }
        }
        (Value::Array(ia), Value::Array(ib)) => {
            if canonical_json(a) != canonical_json(b) {
                out.push(key.to_string());
            }
            // 异常/条目数组：按 id 找同一项继续细看，能指出“描述”而不是“系统”。
            for x in ia {
                let id = item_key_text(x);
                if let Some(y) = ib.iter().find(|y| item_key_text(y) == id) {
                    collect_changed_names(x, y, key, out);
                }
            }
        }
        _ => {
            out.push(key.to_string());
        }
    }
}

/// 把 JSON 规范化成与数组顺序无关的字符串，只用于判断“内容是否相同”。
///
/// 台账记录、照片、异常数组的**顺序**在不同电脑上可能不同（各自追加的结果），
/// 但只要集合和字段一致，就不该反复合并。合并结果又总是以本地顺序为准，
/// 于是两边字节永远不同、每 20 秒合并一次。这里先做顺序无关比较，
/// 只差顺序时不再进入字段合并。
fn canonical_json(v: &Value) -> String {
    match v {
        Value::Array(a) => {
            let mut items: Vec<String> = a.iter().map(canonical_json).collect();
            items.sort();
            format!("[{}]", items.join(","))
        }
        Value::Object(m) => {
            // serde_json 默认 Map 是 BTreeMap，键本身有序。
            let body = m
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(v)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
        _ => serde_json::to_string(v).unwrap_or_default(),
    }
}

fn same_json_ignoring_order(a: &Value, b: &Value) -> bool {
    a == b || canonical_json(a) == canonical_json(b)
}

fn is_text_field(key: &str) -> bool {
    ["建议", "描述", "内容", "情况", "备注", "措施", "处理"]
        .iter()
        .any(|k| key.contains(k))
}

/// 条目里某个业务字段的最后修改时间（秒），没有就返回 0。
fn field_time(v: &Value, field: &str) -> u64 {
    v.get(FIELD_TS)
        .and_then(|m| m.get(field))
        .and_then(|x| x.as_u64())
        .unwrap_or(0)
}

/// 按字段时间判断该取哪一边：Some(true)=远端较新，Some(false)=本机较新，
/// None=两边都没有可信的时间，只能退回保守合并。
fn field_dir(l: &Value, r: &Value, field: &str) -> Option<bool> {
    let lt = field_time(l, field);
    let rt = field_time(r, field);
    if lt != rt {
        Some(rt > lt)
    } else {
        None
    }
}

/// 合并两段文本。
///
/// `prefer_remote` 有时间依据时按较新的一方整体取（缩短、删半句、清空都算
/// 有效修改）；没有时间依据时退回保守规则：一方为空取另一方、一方包含另
/// 一方取更完整的、两边互不包含才去重拼接。
///
/// 以前的规则是“谁长信谁”。用户把「全楼消报未通电、二楼北走道…」改成
/// 「二楼北走道…」后，旧的长文本永远赢，每次同步都把删掉的那半句写回来
/// （2026-12-10 现场记录冲突即此原因）。
fn merge_text(l: &str, r: &str, prefer_remote: Option<bool>) -> (String, bool) {
    let lt = l.trim();
    let rt = r.trim();
    if lt == rt {
        return (l.to_string(), false);
    }
    if let Some(pref) = prefer_remote {
        let winner = if pref { r } else { l };
        return (winner.to_string(), true);
    }
    if lt.is_empty() {
        return (r.to_string(), !rt.is_empty());
    }
    if rt.is_empty() {
        return (l.to_string(), false);
    }
    if lt.contains(rt) {
        return (l.to_string(), true);
    }
    if rt.contains(lt) {
        return (r.to_string(), true);
    }
    let sep = if lt.contains('\n') || rt.contains('\n') {
        "\n"
    } else {
        "；"
    };
    let mut parts: Vec<&str> = Vec::new();
    for s in [lt, rt] {
        for line in s.split(['\n', '；', ';']) {
            let t = line.trim();
            if !t.is_empty() && !parts.contains(&t) {
                parts.push(t);
            }
        }
    }
    (parts.join(sep), true)
}

fn merge_string(l: &str, r: &str, key: &str, prefer_remote: Option<bool>) -> (Value, usize) {
    if key == "状态" {
        let s = worse_status(l, r);
        let changed = s != l;
        return (json!(s), if changed { 1 } else { 0 });
    }
    if key.contains("日期") {
        let s = later_date(l, r);
        let changed = s != l && s != r;
        return (json!(s), if changed { 1 } else { 0 });
    }
    // 销号人员可能是多人，两个人都填过时保留双方名字。
    if key.contains("维修人员") || key.contains("销号人员") {
        let (s, c) = merge_text(l, r, prefer_remote);
        return (json!(s), if c { 1 } else { 0 });
    }
    if is_text_field(key) {
        let (s, c) = merge_text(l, r, prefer_remote);
        return (json!(s), if c { 1 } else { 0 });
    }
    // 名称/人员/单位这类字段不能拼接，取较新的一方；
    // 两边确实不同就记一次冲突，至少同步记录里能看见。
    let pick_r = prefer_remote.unwrap_or(false);
    let v = if pick_r { r } else { l };
    (json!(v), if l != r { 1 } else { 0 })
}

/// 合并两边的 `_字段时间`：每个字段取较晚的一次，不参与冲突计数。
fn merge_field_ts_value(l: &Value, r: &Value) -> Value {
    let mut m: BTreeMap<String, u64> = BTreeMap::new();
    for src in [
        l.get(FIELD_TS).and_then(|x| x.as_object()),
        r.get(FIELD_TS).and_then(|x| x.as_object()),
    ]
    .into_iter()
    .flatten()
    {
        for (k, v) in src {
            if let Some(t) = v.as_u64() {
                let cur = m.entry(k.clone()).or_insert(0);
                if t > *cur {
                    *cur = t;
                }
            }
        }
    }
    if m.is_empty() {
        Value::Null
    } else {
        json!(m)
    }
}

fn merge_field_ts_into(out: &mut Value, l: &Value, r: &Value) {
    let v = merge_field_ts_value(l, r);
    if let Some(o) = out.as_object_mut() {
        if v.is_null() {
            o.remove(FIELD_TS);
        } else {
            o.insert(FIELD_TS.into(), v);
        }
    }
}

fn merge_value(l: &Value, r: &Value, key: &str, prefer_remote: Option<bool>) -> (Value, usize) {
    if l == r {
        return (l.clone(), 0);
    }
    // 条目修改时间只是同步用的内部标记，不是业务字段。
    // 以前把它当成普通数字比较，两边时间不同就记一次“冲突”，
    // 结果每次都报“N 处同一项两边不同”，把真正的修改淹没了。
    if key == ITEM_TS {
        let lt = l.as_u64().unwrap_or(0);
        let rt = r.as_u64().unwrap_or(0);
        return (json!(lt.max(rt)), 0);
    }
    if key == FIELD_TS {
        return (merge_field_ts_value(l, r), 0);
    }
    if key == "更新时间" || key == "创建时间" {
        // 同一类时间戳两边不同很常见（各自保存过一次），不代表内容冲突：
        // 更新时间取较晚、创建时间取较早，不计数。
        let ls = l.as_str().unwrap_or("");
        let rs = r.as_str().unwrap_or("");
        let v = if key == "更新时间" {
            if rs > ls {
                rs
            } else {
                ls
            }
        } else if ls < rs {
            rs
        } else {
            ls
        };
        return (json!(v), 0);
    }
    if key == "源已删除" {
        // 一边认为来源已删、一边还没删：保留“已删”更安全，避免把
        // 已经清理掉的隐患又当成在办项。
        let lb = l.as_bool().unwrap_or(false);
        let rb = r.as_bool().unwrap_or(false);
        return (json!(lb || rb), if lb != rb { 1 } else { 0 });
    }
    match (l, r) {
        (Value::Object(lo), Value::Object(ro)) => {
            let mut out = lo.clone();
            let mut c = 0;
            for (k, rv) in ro {
                match lo.get(k) {
                    Some(lv) => {
                        let (v, n) = merge_value(lv, rv, k, prefer_remote);
                        out.insert(k.clone(), v);
                        c += n;
                    }
                    None => {
                        out.insert(k.clone(), rv.clone());
                    }
                }
            }
            (Value::Object(out), c)
        }
        (Value::Array(la), Value::Array(ra)) => {
            let mut out = la.clone();
            let mut c = 0;
            for rv in ra {
                let rk = item_key_text(rv);
                if let Some(pos) = out.iter().position(|x| item_key_text(x) == rk) {
                    let (v, n) = merge_value(&out[pos], rv, key, prefer_remote);
                    out[pos] = v;
                    c += n;
                } else {
                    out.push(rv.clone());
                }
            }
            (Value::Array(out), c)
        }
        (Value::String(ls), Value::String(rs)) => merge_string(ls, rs, key, prefer_remote),
        (Value::Null, _) => (r.clone(), 0),
        (_, Value::Null) => (l.clone(), 0),
        _ => {
            let v = if prefer_remote.unwrap_or(false) {
                r.clone()
            } else {
                l.clone()
            };
            (v, 1)
        }
    }
}

/// 一条异常（隐患）的修改方向：优先看它自己的 `_同步时间`，
/// 老数据没有时退回楼栋/文件级判断。
fn anomaly_dir(l: &Value, r: &Value, fallback: bool) -> bool {
    let lt = l.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
    let rt = r.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
    if lt != rt {
        rt > lt
    } else {
        fallback
    }
}

/// 合并同一条异常。异常只有描述/类型这类文本，按条目时间整体取较新的一方：
/// 用户缩短、删除半句、清空或整句重写都能生效，不再把旧文本拼回来。
fn merge_anomaly(l: &Value, r: &Value, prefer_remote: bool) -> (Value, usize) {
    let (Some(lo), Some(ro)) = (l.as_object(), r.as_object()) else {
        return (
            if prefer_remote { r.clone() } else { l.clone() },
            1,
        );
    };
    let mut out = lo.clone();
    let lt = l.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
    let rt = r.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
    // 两边时间相同（或都没有时间）时才算一次真正的冲突；时间不同说明
    // 只有一边改过，取较新的一方即可，不刷冲突噪声。
    let count_conflict = lt == rt;
    let mut c = 0;
    for (k, rv) in ro {
        if k == ITEM_TS || k == FIELD_TS || k == LEGACY_SYNCED {
            continue;
        }
        match lo.get(k) {
            Some(lv) => {
                if lv == rv {
                    continue;
                }
                if k == "id" {
                    // id 相同才会配对到这里；万一一边是空的，保留非空的那个。
                    if lv.as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                        out.insert(k.clone(), rv.clone());
                    }
                    continue;
                }
                let winner = if prefer_remote { rv } else { lv };
                out.insert(k.clone(), winner.clone());
                if count_conflict {
                    c += 1;
                }
            }
            None => {
                out.insert(k.clone(), rv.clone());
            }
        }
    }
    if lt.max(rt) > 0 {
        out.insert(ITEM_TS.into(), json!(lt.max(rt)));
    } else {
        out.remove(ITEM_TS);
    }
    let mut merged = Value::Object(out);
    merge_field_ts_into(&mut merged, l, r);
    (merged, c)
}

/// 楼栋 + 系统两层上下文，用于按异常 id 查删除墓碑。
struct RecordCtx<'a> {
    file: &'a str,
    building: &'a str,
    tombs: &'a ItemTombs,
}

/// 系统的异常按 id 合并，状态由异常数量重新推导，避免一边“正常”一边“异常”时
/// 把隐患漏掉。
fn merge_system(l: &Value, r: &Value, prefer_remote: bool) -> (Value, usize) {
    let mut out = l.clone();
    let la = l
        .get("异常")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ra = r
        .get("异常")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut arr: Vec<Value> = la;
    let mut c = 0;
    for rv in ra {
        let rk = item_key_text(&rv);
        if let Some(pos) = arr.iter().position(|x| item_key_text(x) == rk) {
            let dir = anomaly_dir(&arr[pos], &rv, prefer_remote);
            let (v, n) = merge_anomaly(&arr[pos], &rv, dir);
            arr[pos] = v;
            c += n;
        } else {
            arr.push(rv);
        }
    }
    let has = !arr.is_empty();
    if let Some(o) = out.as_object_mut() {
        o.insert("异常".into(), Value::Array(arr));
        o.insert("状态".into(), json!(if has { "部分异常" } else { "正常" }));
    }
    (out, c)
}

/// 本机删掉的异常项，如果对方又带回来，且删除之后对方没再改过，就不加回来。
fn filter_anomaly_tombs(arr: &mut Vec<Value>, ctx: &RecordCtx, system: &str) {
    arr.retain(|a| {
        let key = anomaly_tomb_key(ctx.building, system, &item_key_text(a));
        match ctx.tombs.get(&item_key(ctx.file, &key)) {
            Some(t) => {
                let at = a.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
                // 删除之后（严格晚于墓碑）又改过的，说明用户确实改了，保留。
                at > t.at
            }
            None => true,
        }
    });
}

fn merge_systems(l: &Value, r: &Value, prefer_remote: bool, ctx: &RecordCtx) -> (Value, usize) {
    let mut out: Vec<Value> = l.as_array().cloned().unwrap_or_default();
    let mut c = 0;
    for rv in r.as_array().cloned().unwrap_or_default() {
        let name = rv.get("名称").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(pos) = out
            .iter()
            .position(|x| x.get("名称").and_then(|n| n.as_str()).unwrap_or("") == name)
        {
            let (v, n) = merge_system(&out[pos], &rv, prefer_remote);
            out[pos] = v;
            c += n;
        } else {
            out.push(rv);
        }
    }
    // 合并完统一过一遍删除墓碑：本机删掉、对方还留着的异常不再复活。
    for sys in out.iter_mut() {
        let name = sys
            .get("名称")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(a) = sys.get_mut("异常").and_then(|x| x.as_array_mut()) {
            filter_anomaly_tombs(a, ctx, &name);
        }
        let has = sys
            .get("异常")
            .and_then(|x| x.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if let Some(o) = sys.as_object_mut() {
            o.insert("状态".into(), json!(if has { "部分异常" } else { "正常" }));
        }
    }
    (Value::Array(out), c)
}

/// 楼栋实测记录：日期取较晚、照片/补测日期取并集、系统按名称和异常 id 合并。
/// `prefer_remote` 是楼栋级方向，只在字段没有自己的修改时间时兜底。
fn merge_fire_record(
    l: &Value,
    r: &Value,
    prefer_remote: bool,
    file: &str,
    building: &str,
    tombs: &ItemTombs,
) -> (Value, usize) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (
            if prefer_remote { r.clone() } else { l.clone() },
            1,
        );
    };
    let ctx = RecordCtx {
        file,
        building,
        tombs,
    };
    let mut out = lo.clone();
    let mut c = 0;
    for (k, rv) in ro {
        let Some(lv) = lo.get(k) else {
            out.insert(k.clone(), rv.clone());
            continue;
        };
        if lv == rv {
            continue;
        }
        match k.as_str() {
            "日期" => {
                out.insert(
                    k.clone(),
                    json!(later_date(
                        lv.as_str().unwrap_or(""),
                        rv.as_str().unwrap_or("")
                    )),
                );
                c += 1;
            }
            "照片" | "补测日期" => {
                out.insert(k.clone(), union_array(lv, rv));
            }
            "系统" => {
                let (v, n) = merge_systems(lv, rv, prefer_remote, &ctx);
                out.insert(k.clone(), v);
                c += n;
            }
            _ => {
                // 文本字段优先按自己的字段时间判断；没有字段时间就退回
                // 保守合并（拼接双方内容），避免把对方填的处理情况清掉。
                let dir = field_dir(l, r, &k);
                let (v, n) = if dir.is_some() || !is_text_field(&k) {
                    merge_value(lv, rv, k, dir.or(Some(prefer_remote)))
                } else {
                    merge_value(lv, rv, k, None)
                };
                out.insert(k.clone(), v);
                c += n;
            }
        }
    }
    let mut merged = Value::Object(out);
    merge_field_ts_into(&mut merged, l, r);
    (merged, c)
}

/// 承租单位记录的问题项和问题项ID 必须一一对应，不能像普通数组那样直接并集。
/// 同一个 id 的条目是「同一条问题」，两边描述不同时按较新的一方取（缩短、
/// 改写都生效），只有 id 不相同时才当新增条目追加。
fn merge_problem_pairs(
    l: &Value,
    r: &Value,
    prefer_remote: bool,
) -> (Vec<Value>, Vec<Value>, usize) {
    let read = |v: &Value, field: &str| -> Vec<String> {
        v.get(field)
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let lp = read(l, "问题项");
    let li = read(l, "问题项ID");
    let rp = read(r, "问题项");
    let ri = read(r, "问题项ID");

    let mut texts: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    let mut c = 0;

    // 本机条目原样保留（空文本跳过）。
    for (i, t) in lp.iter().enumerate() {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        let mut id = li.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
        if id.is_empty() {
            id = crate::ledger::new_source_id();
        }
        if ids.iter().any(|x| x == &id) {
            continue;
        }
        texts.push(t.to_string());
        ids.push(id);
    }

    // 远端：同 id 视为同一条问题，按时间方向决定文本；没有配上的才算新增。
    for (i, t) in rp.iter().enumerate() {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        let rid = ri.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
        if !rid.is_empty() {
            if let Some(pos) = ids.iter().position(|x| x == &rid) {
                if texts[pos] != t {
                    if prefer_remote {
                        texts[pos] = t.to_string();
                    }
                    c += 1;
                }
                continue;
            }
        }
        if texts.iter().any(|x| x == t) {
            continue;
        }
        let id = if !rid.is_empty() && !ids.iter().any(|x| x == &rid) {
            rid
        } else {
            crate::ledger::new_source_id()
        };
        texts.push(t.to_string());
        ids.push(id);
    }
    (
        texts.into_iter().map(Value::String).collect(),
        ids.into_iter().map(Value::String).collect(),
        c,
    )
}

fn merge_tenant_record(l: &Value, r: &Value, prefer_remote: bool) -> (Value, usize) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (
            if prefer_remote { r.clone() } else { l.clone() },
            1,
        );
    };
    let mut out = lo.clone();
    let mut c = 0;
    let (texts, ids, pc) = merge_problem_pairs(l, r, prefer_remote);
    out.insert("问题项".into(), Value::Array(texts));
    out.insert("问题项ID".into(), Value::Array(ids));
    c += pc;

    for (k, rv) in ro {
        let Some(lv) = lo.get(k) else {
            out.insert(k.clone(), rv.clone());
            continue;
        };
        if lv == rv {
            continue;
        }
        match k.as_str() {
            "问题项" | "问题项ID" => {} // 上面已单独处理
            "日期" => {
                out.insert(
                    k.clone(),
                    json!(later_date(
                        lv.as_str().unwrap_or(""),
                        rv.as_str().unwrap_or("")
                    )),
                );
                c += 1;
            }
            "状态" => {
                out.insert(
                    k.clone(),
                    json!(worse_status(
                        lv.as_str().unwrap_or(""),
                        rv.as_str().unwrap_or("")
                    )),
                );
                c += 1;
            }
            "照片" => {
                out.insert(k.clone(), union_array(lv, rv));
            }
            "整改建议" => {
                let (s, ch) = merge_text(
                    lv.as_str().unwrap_or(""),
                    rv.as_str().unwrap_or(""),
                    None,
                );
                out.insert(k.clone(), json!(s));
                // 合并过两边的文字就不再算“自动生成”，避免下次又覆盖掉
                out.insert("整改建议来源".into(), json!("manual"));
                if ch {
                    c += 1;
                }
            }
            _ => {
                let dir = field_dir(l, r, &k);
                let (v, n) = if dir.is_some() || !is_text_field(&k) {
                    merge_value(lv, rv, k, dir.or(Some(prefer_remote)))
                } else {
                    merge_value(lv, rv, k, None)
                };
                out.insert(k.clone(), v);
                c += n;
            }
        }
    }
    let mut merged = Value::Object(out);
    merge_field_ts_into(&mut merged, l, r);
    (merged, c)
}

fn merge_map_file(
    file: &str,
    l: &Value,
    r: &Value,
    base: Option<&Value>,
    remote_newer: bool,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) -> (Value, usize, Vec<Value>) {
    let (Value::Object(lo), Value::Object(ro)) = (l, r) else {
        return (if remote_newer { r.clone() } else { l.clone() }, 0, vec![]);
    };
    let mut out = lo.clone();
    let mut c = 0;
    let mut details = Vec::new();
    for (k, rv) in ro {
        let tkey = item_key(file, k);
        match lo.get(k) {
            Some(lv) => {
                // 先问“谁改过”：只有一边相对基线变了就直接取那一边。
                // 这一步不依赖时间戳，旧版客户端或时钟不准也不会判错。
                let base_item = base.and_then(|b| b.get(k));
                if let Some(taken) = three_way_take(lv, rv, base_item) {
                    out.insert(k.clone(), taken);
                    continue;
                }
                // 每个楼栋/承租单位有自己的 `_同步时间`：不要拿整份文件的
                // mtime 决定所有条目谁新谁旧。
                let dir = {
                    let lt = lv.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
                    let rt = rv.get(ITEM_TS).and_then(|x| x.as_u64()).unwrap_or(0);
                    if lt != rt {
                        rt > lt
                    } else {
                        remote_newer
                    }
                };
                let (merged, n) = if file.starts_with("tenant_records/") {
                    merge_tenant_record(lv, rv, dir)
                } else {
                    merge_fire_record(lv, rv, dir, file, k, tombs)
                };
                // 两边都相对基线改过：这是真正的并发修改。即使时间戳能
                // 分出先后，也要按 Syncthing/CouchDB 的做法记一次冲突、
                // 把两个版本都留档，不能悄悄丢掉输的那一边。
                let concurrent = base_item.is_some();
                let n = if concurrent && n == 0 { 1 } else { n };
                if n > 0 {
                    details.push(json!({
                        "key": k,
                        "local": lv,
                        "remote": rv,
                        "merged": merged,
                        "说明": format!("更新：{k}（{}）", changed_fields_brief(lv, rv)),
                    }));
                }
                c += n;
                out.insert(k.clone(), merged);
            }
            None => {
                // 基线里有、本机删了、对方没改：删除生效，不要顺着对方的旧文件加回来。
                if let Some(bv) = base.and_then(|b| b.get(k)) {
                    if content_eq(rv, bv) {
                        continue;
                    }
                }
                // 只有对方有：如果本机在这之后删过它，就不要加回来。
                // 用条目自己的更新时间判断，避免“对方只是改了同文件的另一条”
                // 导致整个文件的 mtime 变新、删掉的条目被误判为“后来改过”。
                if let Some(t) = tombs.get(&tkey) {
                    let item_time = rv
                        .get(ITEM_TS)
                        .and_then(|x| x.as_u64())
                        .unwrap_or(remote_mtime);
                    if t.at >= item_time {
                        continue;
                    }
                }
                out.insert(k.clone(), rv.clone());
            }
        }
    }
    // 本地独有的条目：如果对方发来了“已删除”墓碑，且本地这一条在删除之后
    // 没再改过，就从合并结果里移除。否则 B 只要改同文件的另一条，
    // 文件就变新了，A 删掉的条目会被当成“B 独有”又合并回来。
    let local_keys: Vec<String> = lo.keys().cloned().collect();
    for k in local_keys {
        if ro.contains_key(&k) {
            continue;
        }
        // 基线里有、对方删了、本机没改：以对方的删除为准（不依赖墓碑时间）。
        let lv = lo.get(&k);
        if let (Some(bv), Some(lv)) = (base.and_then(|b| b.get(&k)), lv) {
            if content_eq(lv, bv) {
                out.remove(&k);
                continue;
            }
        }
        if let Some(t) = tombs.get(&item_key(file, &k)) {
            let ts = lo
                .get(&k)
                .and_then(|v| v.get(ITEM_TS))
                .and_then(|x| x.as_u64())
                .unwrap_or(local_mtime);
            if t.at >= ts {
                out.remove(&k);
            }
        }
    }
    (Value::Object(out), c, details)
}

fn merge_doc_file(
    file: &str,
    l: &Value,
    r: &Value,
    base: Option<&Value>,
    remote_newer: bool,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) -> (Value, usize, Vec<Value>) {
    // 项目基础信息 / 承租单位库这类文档：只有一边改过就整份采用，不再靠时钟。
    if let Some(mut merged) = three_way_take(l, r, base) {
        filter_tombstoned(file, &mut merged, l, r, tombs, local_mtime, remote_mtime);
        return (merged, 0, vec![]);
    }
    let (mut merged, c) = merge_value(l, r, "", Some(remote_newer));
    filter_tombstoned(file, &mut merged, l, r, tombs, local_mtime, remote_mtime);
    (merged, c, vec![])
}

/// 台账文件专用合并。
///
/// 台账条目是「一条隐患 = 一行」，不能像普通文本那样把两边内容拼起来：
/// 以前同一 id 的两条隐患描述不同时，会用「；」拼成一条，导致
/// 「4F 东南角应急灯脱落」和「5F 东南角应急灯脱落」变成一条。这里改成：
/// - 描述相同：正常按字段合并（销号日期、人员、备注）；
/// - 描述不同且创建时间不同：两台各自新建时 id 撞车，两条都保留；
/// - 描述不同但创建时间相同：同一条被两边改过，取修改时间较新的一方，
///   绝不拼接。
fn merge_ledger_file(
    file: &str,
    l: &Value,
    r: &Value,
    base: Option<&Value>,
    remote_newer: bool,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) -> (Value, usize, Vec<String>) {
    let mut lo = l.clone();
    let mut ro = r.clone();
    if let Some(o) = lo.as_object_mut() {
        o.remove("记录");
    }
    if let Some(o) = ro.as_object_mut() {
        o.remove("记录");
    }
    let (mut merged, mut conflicts) = merge_value(&lo, &ro, "", Some(remote_newer));
    let (records, c, items) = merge_ledger_records(
        l.get("记录").unwrap_or(&Value::Null),
        r.get("记录").unwrap_or(&Value::Null),
        base.and_then(|b| b.get("记录")),
        remote_newer,
    );
    conflicts += c;
    if let Some(o) = merged.as_object_mut() {
        o.insert("记录".into(), Value::Array(records));
    } else {
        merged = json!({"版本": 1, "记录": records});
    }
    filter_tombstoned(file, &mut merged, l, r, tombs, local_mtime, remote_mtime);
    (merged, conflicts, items)
}

fn ledger_brief(e: &Value) -> String {
    let b = e.get("楼宇名称").and_then(|v| v.as_str()).unwrap_or("");
    let f = e.get("楼层").and_then(|v| v.as_str()).unwrap_or("");
    let d = e.get("问题描述").and_then(|v| v.as_str()).unwrap_or("");
    let mut out = String::new();
    if !b.is_empty() {
        out.push_str(b);
    }
    if !f.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(f);
    }
    if !d.is_empty() {
        if !out.is_empty() {
            out.push_str(" · ");
        }
        let brief: String = d.chars().take(40).collect();
        out.push_str(&brief);
        if d.chars().count() > 40 {
            out.push('…');
        }
    }
    if out.is_empty() {
        "（空条目）".to_string()
    } else {
        out
    }
}

/// 两边不同、但需要人知道改了哪些字段时，给出一句人话。
fn ledger_changed_fields(l: &Value, r: &Value) -> String {
    let names = [
        "发现日期",
        "楼宇名称",
        "问题描述",
        "销号日期",
        "维修人员",
        "备注",
        "源已删除",
    ];
    let mut out: Vec<&str> = Vec::new();
    for k in names {
        if l.get(k) != r.get(k) {
            out.push(k);
        }
    }
    if out.is_empty() {
        "其他字段".to_string()
    } else {
        out.join("、")
    }
}

fn short_hash(s: &str) -> String {
    let h = hash_bytes(s.as_bytes());
    h.chars().take(8).collect()
}

fn merge_ledger_records(
    l: &Value,
    r: &Value,
    base: Option<&Value>,
    remote_newer: bool,
) -> (Vec<Value>, usize, Vec<String>) {
    let mut out: Vec<Value> = l.as_array().cloned().unwrap_or_default();
    let mut conflicts = 0usize;
    let mut items: Vec<String> = Vec::new();
    for re in r.as_array().cloned().unwrap_or_default() {
        let rid = re
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let Some(pos) = out.iter().position(|x| {
            x.get("id").and_then(|v| v.as_str()) == Some(rid.as_str()) && !rid.is_empty()
        }) else {
            if !rid.is_empty() {
                items.push(format!("新增：{}", ledger_brief(&re)));
            }
            out.push(re);
            continue;
        };
        let le = out[pos].clone();
        // 先按基线判断“谁改过”：只有一边改过就直接取那一边，
        // 不依赖两台电脑的时间戳（旧版客户端没有时间戳也能正确合并）。
        let base_entry = base.and_then(|b| b.as_array()).and_then(|a| {
            a.iter()
                .find(|x| x.get("id").and_then(|v| v.as_str()) == Some(rid.as_str()))
        });
        if let Some(taken) = three_way_take(&le, &re, base_entry) {
            out[pos] = taken;
            continue;
        }
        let ld = le
            .get("问题描述")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let rd = re
            .get("问题描述")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if !ld.is_empty() && !rd.is_empty() && ld != rd {
            let lc = le.get("创建时间").and_then(|v| v.as_str()).unwrap_or("");
            let rc = re.get("创建时间").and_then(|v| v.as_str()).unwrap_or("");
            if !lc.is_empty() && !rc.is_empty() && lc != rc {
                // 两台电脑各自新建了不同隐患，偏偏 id 撞车：两条都要留下。
                let nid = format!("{rid}-x{}", short_hash(&format!("{rc}|{rd}")));
                // 已经保留过这一条就不要再 push。以前每轮都无条件 push，
                // 两边各自给对方的条目改名，数组会一轮比一轮长，永远合不完。
                if out
                    .iter()
                    .any(|x| x.get("id").and_then(|v| v.as_str()) == Some(nid.as_str()))
                {
                    continue;
                }
                let mut extra = re.clone();
                extra["id"] = json!(nid);
                items.push(format!(
                    "保留两条：{} / {}",
                    ledger_brief(&le),
                    ledger_brief(&extra)
                ));
                out.push(extra);
                conflicts += 1;
                continue;
            }
            // 同一条被两边改成不同描述：取修改时间较新的一方，不拼接。
            let lt = le.get(ITEM_TS).and_then(|v| v.as_u64()).unwrap_or(0);
            let rt = re.get(ITEM_TS).and_then(|v| v.as_u64()).unwrap_or(0);
            let take_remote = if rt != lt { rt > lt } else { remote_newer };
            let mut chosen = if take_remote { re.clone() } else { le.clone() };
            let other = if take_remote { &le } else { &re };
            // 销号闭环字段仍取另一边的有效值，避免丢掉对方填的销号信息。
            for k in ["销号日期", "维修人员", "备注"] {
                let cur = chosen.get(k).and_then(|v| v.as_str()).unwrap_or("");
                let alt = other.get(k).and_then(|v| v.as_str()).unwrap_or("");
                if cur.is_empty() && !alt.is_empty() {
                    chosen[k] = json!(alt);
                }
            }
            items.push(format!(
                "问题描述两边不同，已取较新版本：{}",
                ledger_brief(&chosen)
            ));
            conflicts += 1;
            out[pos] = chosen;
            continue;
        }
        // 按字段的「最后修改时间」合并：只有一边改过的字段直接取那一边
        // （包括清空），不把对端的旧值拼回来；两边都改过同一字段时取较晚的
        // 那次保存。存量数据没有改过时间，就退回原来的保守合并。
        let (v, c) = merge_ledger_record_fields(&le, &re, remote_newer);
        if v != le {
            let changed = ledger_changed_fields(&le, &v);
            // 只有内部同步时间变了、业务字段没变时不报「更新」，避免刷噪声。
            if changed != "其他字段" {
                items.push(format!("更新：{}（{}）", ledger_brief(&v), changed));
            }
        }
        conflicts += c;
        out[pos] = v;
    }
    // 楼层列已删除：对方电脑可能还是旧版本，合并结果统一清掉楼层键
    //（描述里没写楼层时先并入描述开头，保证信息不丢）。
    for e in out.iter_mut() {
        if e.get("楼层").is_some() {
            let floor = e["楼层"].as_str().unwrap_or("").trim().to_string();
            let desc = e["问题描述"].as_str().unwrap_or("").trim().to_string();
            if !floor.is_empty()
                && !floor.eq_ignore_ascii_case("f0")
                && floor != "0F"
                && crate::ledger::extract_floor(&desc).is_empty()
            {
                let prefix = crate::ledger::display_floor(&floor);
                if !prefix.is_empty() {
                    e["问题描述"] = json!(format!("{prefix}{desc}"));
                }
            }
            e.as_object_mut().unwrap().remove("楼层");
        }
    }
    // 合并结果统一整理「字段修改时间」：同名条目两端按字段取较晚的一次，
    // 保证下一轮两端看到的时间一致；顺带清掉旧版本留下的同步标记。
    let l_fts = collect_field_times(l);
    let r_fts = collect_field_times(r);
    for e in out.iter_mut() {
        let Some(id) = e.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()) else {
            continue;
        };
        let mut merged_ts: BTreeMap<String, u64> = BTreeMap::new();
        for m in [l_fts.get(&id), r_fts.get(&id)].into_iter().flatten() {
            for (k, ts) in m {
                let cur = merged_ts.entry(k.clone()).or_insert(0);
                if *ts > *cur {
                    *cur = *ts;
                }
            }
        }
        if let Some(m) = e.get(FIELD_TS).and_then(|x| x.as_object()) {
            for (k, v) in m {
                if let Some(ts) = v.as_u64() {
                    let cur = merged_ts.entry(k.clone()).or_insert(0);
                    if ts > *cur {
                        *cur = ts;
                    }
                }
            }
        }
        if let Some(o) = e.as_object_mut() {
            o.remove(LEGACY_SYNCED);
            if merged_ts.is_empty() {
                o.remove(FIELD_TS);
            } else {
                o.insert(FIELD_TS.into(), json!(merged_ts));
            }
        }
    }
    (out, conflicts, items)
}

/// 按业务字段的修改时间合并同一条台账。
/// - 只有一边有该字段的修改时间（或时间更晚）：直接取那一边，空值也取
///   （所以用户清空备注 / 销号日期能生效），不把旧值拼回来；
/// - 两边时间相同（同一秒保存过）：退回保守合并，保留双方内容；
/// - 都没有修改时间（升级前的存量数据，且两边都没动过）：保持原逻辑。
fn merge_ledger_record_fields(le: &Value, re: &Value, remote_newer: bool) -> (Value, usize) {
    let lts = le.get(FIELD_TS).and_then(|x| x.as_object());
    let rts = re.get(FIELD_TS).and_then(|x| x.as_object());
    // 先把“由字段时间裁决”的字段在两边临时对齐，这样 merge_value 不会
    // 把它们拼起来、也不会记成冲突；最后再写回胜方的原始值。
    let mut l2 = le.clone();
    let mut r2 = re.clone();
    let mut decided: Vec<(String, Value, bool)> = Vec::new();
    for k in LEDGER_FIELDS {
        let lt = lts
            .and_then(|m| m.get(k))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let rt = rts
            .and_then(|m| m.get(k))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        if lt == 0 && rt == 0 {
            continue;
        }
        if lt == rt {
            // 同一秒两边都保存过：保留保守合并（拼接双方内容）。
            continue;
        }
        let winner = if lt > rt {
            le.get(k).cloned().unwrap_or_else(|| json!(""))
        } else {
            re.get(k).cloned().unwrap_or_else(|| json!(""))
        };
        if let Some(o) = l2.as_object_mut() {
            o.insert(k.to_string(), winner.clone());
        }
        if let Some(o) = r2.as_object_mut() {
            o.insert(k.to_string(), winner.clone());
        }
        let conflict = lt > 0 && rt > 0 && le.get(k) != re.get(k);
        decided.push((k.to_string(), winner, conflict));
    }

    // 内部时间字段由本函数统一整理，不参与 merge_value 的冲突计数。
    for o in [l2.as_object_mut(), r2.as_object_mut()]
        .into_iter()
        .flatten()
    {
        o.remove(FIELD_TS);
        o.remove(LEGACY_SYNCED);
    }

    let (mut v, mut c) = merge_value(&l2, &r2, "", Some(remote_newer));
    let Some(vo) = v.as_object_mut() else {
        return (v, c);
    };
    let mut merged_ts: BTreeMap<String, u64> = BTreeMap::new();
    for k in LEDGER_FIELDS {
        let lt = lts
            .and_then(|m| m.get(k))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let rt = rts
            .and_then(|m| m.get(k))
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        if lt > 0 || rt > 0 {
            merged_ts.insert(k.to_string(), lt.max(rt));
        }
    }
    for (k, val, conflict) in decided {
        vo.insert(k, val);
        // 两边都改过同一字段、值又不同：才算一次真正的冲突。
        if conflict {
            c += 1;
        }
    }
    if merged_ts.is_empty() {
        vo.remove(FIELD_TS);
    } else {
        vo.insert(FIELD_TS.into(), json!(merged_ts));
    }
    vo.remove(LEGACY_SYNCED);
    (v, c)
}

fn collect_field_times(v: &Value) -> BTreeMap<String, BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    for e in v.as_array().cloned().unwrap_or_default() {
        let Some(id) = e.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let mut m = BTreeMap::new();
        if let Some(o) = e.get(FIELD_TS).and_then(|x| x.as_object()) {
            for (k, t) in o {
                if let Some(ts) = t.as_u64() {
                    if ts > 0 {
                        m.insert(k.clone(), ts);
                    }
                }
            }
        }
        out.insert(id.to_string(), m);
    }
    out
}

/// 按条目墓碑过滤集合字段。抽出来给台账和普通文档共用，
/// 避免两份删除判断慢慢走偏。
fn filter_tombstoned(
    file: &str,
    merged: &mut Value,
    l: &Value,
    r: &Value,
    tombs: &ItemTombs,
    local_mtime: u64,
    remote_mtime: u64,
) {
    if let Some(obj) = merged.as_object_mut() {
        for field in ["楼栋", "承租单位", "检查问题项", "记录"] {
            if let Some(arr) = obj.get_mut(field).and_then(|v| v.as_array_mut()) {
                let r_arr: Vec<Value> = r
                    .get(field)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let l_arr: Vec<Value> = l
                    .get(field)
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                arr.retain(|item| {
                    let k = item_key_text(item);
                    match tombs.get(&item_key(file, &k)) {
                        Some(t) => {
                            // 优先用条目自己的 _同步时间（台账/记录条目）；
                            // 字符串清单没有条目时间，退回顶层 map 或文件时间。
                            let item_time = if let Some(re) =
                                r_arr.iter().find(|x| item_key_text(x) == k)
                            {
                                re.get(ITEM_TS)
                                    .and_then(|x| x.as_u64())
                                    .or_else(|| {
                                        r.get(ITEM_TS)
                                            .and_then(|m| m.get(field))
                                            .and_then(|m| m.get(&k))
                                            .and_then(|x| x.as_u64())
                                    })
                                    .unwrap_or(remote_mtime)
                            } else if let Some(le) = l_arr.iter().find(|x| item_key_text(x) == k) {
                                le.get(ITEM_TS)
                                    .and_then(|x| x.as_u64())
                                    .or_else(|| {
                                        l.get(ITEM_TS)
                                            .and_then(|m| m.get(field))
                                            .and_then(|m| m.get(&k))
                                            .and_then(|x| x.as_u64())
                                    })
                                    .unwrap_or(local_mtime)
                            } else {
                                remote_mtime
                            };
                            // 删除之后这一项没再被改过，才算真删除
                            !(t.at >= item_time)
                        }
                        None => true,
                    }
                });
            }
        }
    }
}

/// 历史冲突留档数量（.sync/conflicts 下的文件）。只做展示，便于用户知道
/// “曾经有过需要人看一眼的冲突”，不是待处理任务。
fn conflict_file_count(root: &Path) -> usize {
    // 状态接口 10 秒一次；冲突目录很少变，按目录 mtime 缓存，避免反复扫描。
    static CACHE: OnceLock<Mutex<Option<(PathBuf, Option<SystemTime>, usize)>>> = OnceLock::new();
    let slot = CACHE.get_or_init(|| Mutex::new(None));
    let dir = sync_dir(root).join("conflicts");
    let mtime = fs::metadata(&dir).ok().and_then(|m| m.modified().ok());
    if let Ok(c) = slot.lock() {
        if let Some((r, t, n)) = c.as_ref() {
            if r == root && *t == mtime {
                return *n;
            }
        }
    }
    let n = fs::read_dir(&dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_file()).count())
        .unwrap_or(0);
    if let Ok(mut c) = slot.lock() {
        *c = Some((root.to_path_buf(), mtime, n));
    }
    n
}

fn save_merge_conflicts(root: &Path, file: &str, details: &[Value]) {    if details.is_empty() {
        return;
    }
    let dir = sync_dir(root).join("conflicts");
    let _ = fs::create_dir_all(&dir);
    let name = format!(
        "{}-{}.json",
        fmt_time(now_secs()).replace([':', ' '], "-"),
        file.replace('/', "_")
    );
    let _ = fs::write(
        dir.join(name),
        serde_json::to_string_pretty(&json!({"file": file, "details": details}))
            .unwrap_or_default(),
    );
}

/// 立即补齐"上次索引里有、现在磁盘上没有"的墓碑。
/// 与 build_manifest 的兜底逻辑一致，但独立提前执行，
/// 让"刚删除就同步"的轮次能正确把删除传播给对方，而不是把文件拉回来。
fn flush_missing_tombs(root: &Path, sync_photos: bool) {
    let old_index = load_index(root);
    let data = data_dir(root);
    let mut missing: Vec<String> = Vec::new();
    for rel in old_index.keys() {
        if !sync_photos && is_photo_path(rel) {
            continue;
        }
        if !data.join(rel).exists() {
            missing.push(rel.clone());
        }
    }
    if missing.is_empty() {
        return;
    }
    // 已经有墓碑的路径不要重写时间：真实删除时 delete_project 已经记了
    // 正确的删除时刻，索引兜底只是补漏。以前每次同步都把删除时间刷成“现在”，
    // 会把“从回收站恢复（文件时间比删除时间新）”误判成更旧的副本，再次删掉。
    let existing = load_tombs(root);
    let items: Vec<(String, String)> = missing
        .into_iter()
        .filter(|p| !existing.contains_key(p))
        .map(|p| (p, "文件已不在本机".to_string()))
        .collect();
    if !items.is_empty() {
        mark_deleted(root, &items);
    }
}

fn plan(remote: &Manifest, local: &Manifest, sync_photos: bool) -> Vec<Action> {
    let lm: BTreeMap<&str, &Entry> = local.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut out = Vec::new();
    for r in &remote.entries {
        if !sync_photos && is_photo_path(&r.path) {
            continue;
        }
        match lm.get(r.path.as_str()) {
            None => {
                if r.deleted_at > 0 {
                    // 双方都没有文件，只需要把墓碑落到本机，防止将来复活。
                    out.push(Action::Delete(r.clone()));
                } else {
                    out.push(Action::Pull(r.clone()));
                }
            }
            Some(l) => {
                if r.deleted_at > 0 {
                    if l.deleted_at > 0 {
                        continue;
                    }
                    if r.deleted_at > l.mtime {
                        out.push(Action::Delete(r.clone()));
                    }
                } else if l.deleted_at > 0 {
                    // 本地删过；对方文件比删除时间新，说明对方后来又建了同名文件。
                    if r.mtime > l.deleted_at {
                        out.push(Action::Pull(r.clone()));
                    }
                } else if l.hash != r.hash {
                    if is_merge_file(&r.path) {
                        // 两边都改过同一个记录文件：按楼栋/单位/字段合并，
                        // 不能因为文件时间谁新就整份覆盖掉另一边的修改。
                        out.push(Action::Merge(r.clone()));
                    } else if r.mtime > l.mtime {
                        out.push(Action::Conflict(r.clone()));
                    }
                    // 本地较新且不支持条目合并：等对方来拉，不覆盖本机
                }
            }
        }
    }
    out
}

fn safe_rel(p: &str) -> Option<PathBuf> {
    let norm = p.replace('\\', "/");
    let path = Path::new(&norm);
    if path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_file_name(format!(
        ".sync-tmp-{}-{}",
        std::process::id(),
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    fs::write(&tmp, bytes).map_err(|e| format!("写入失败：{e}"))?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path).map_err(|e| format!("替换失败：{e}"))
}

fn backup_conflict(root: &Path, rel: &str) -> Option<String> {
    let src = data_dir(root).join(safe_rel(rel)?);
    if !src.is_file() {
        return None;
    }
    let dir = sync_dir(root).join("conflicts");
    let _ = fs::create_dir_all(&dir);
    let name = format!(
        "{}-{}",
        fmt_time(now_secs()).replace([':', ' '], "-"),
        rel.replace('/', "_")
    );
    fs::copy(&src, dir.join(&name)).ok()?;
    Some(name)
}

/// 同步删除不永久抹掉：先把文件移到 `backups\sync_deleted\<时间>\` 下，
/// 用户误删或同步判断失误时还能找回。移动失败就返回 false，调用方
/// 选择“不删”——宁可留下文件，也不能无声丢数据。
fn backup_sync_deleted(root: &Path, rel: &Path) -> bool {
    let src = data_dir(root).join(rel);
    if !src.is_file() {
        return true;
    }
    let stamp = fmt_time(now_secs()).replace([':', ' '], "-");
    let dst = root
        .join("backups")
        .join("sync_deleted")
        .join(stamp)
        .join(rel);
    if let Some(parent) = dst.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    if fs::rename(&src, &dst).is_ok() {
        return true;
    }
    // 跨卷或文件被占用：退回复制后删除
    fs::copy(&src, &dst).is_ok() && fs::remove_file(&src).is_ok()
}

fn remove_thumbs_for(root: &Path, rel: &str) {
    // 照片被覆盖/删除后，缩略图缓存必须一起失效，否则界面还显示旧图。
    let p = data_dir(root).join(rel);
    if let Some(parent) = p.parent() {
        let _ = fs::remove_dir_all(parent.join(".thumbs"));
    }
}

fn describe_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["projects", f] => format!("项目基础信息「{}」", f.trim_end_matches(".json")),
        ["records", name, f] => format!("{} 的 {} 月实测记录", name, f.trim_end_matches(".json")),
        ["photos", name, month, building, f] => {
            format!("{} {} {} 的现场照片 {}", name, month, building, f)
        }
        ["tenant_base", f] => format!("承租单位基础信息「{}」", f.trim_end_matches(".json")),
        ["tenant_records", name, f] => {
            format!("{} 的 {} 月承租检查记录", name, f.trim_end_matches(".json"))
        }
        ["tenant_photos", name, month, tenant, f] => {
            format!("{} {} {} 的问题照片 {}", name, month, tenant, f)
        }
        ["ledger", f] => format!("隐患台账「{}」", f.trim_end_matches(".json")),
        _ => path.to_string(),
    }
}

// ---------- HTTP 客户端 ----------

pub(crate) fn split_peer(peer: &str, default_port: u16) -> Result<(String, u16), String> {
    let peer = peer
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    if peer.is_empty() {
        return Err("还没有填写对端地址".into());
    }
    // [IPv6]:port 或 [IPv6]
    if let Some(rest) = peer.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            if host.is_empty() {
                return Err("IPv6 地址不完整".into());
            }
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .unwrap_or(default_port);
            return Ok((host.to_string(), port));
        }
        return Err("IPv6 地址缺少右方括号".into());
    }
    // host:port（IPv4 / 域名，恰好一个冒号）
    if let Some((host, port)) = peer.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            if let Ok(p) = port.parse::<u16>() {
                return Ok((host.to_string(), p));
            }
        }
    }
    // 裸 IPv6（多个冒号）：整串当地址，用默认端口
    Ok((peer.to_string(), default_port))
}

/// IPv6 地址拼端口时必须加方括号，否则 to_socket_addrs 解析不了。
fn peer_socket(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 域名可能同时解析出 IPv6/IPv4，逐个尝试，别只认 IPv4。
fn connect_any(host: &str, port: u16) -> Result<TcpStream, String> {
    let addr = peer_socket(host, port);
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| format!("无法解析对端地址：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("对端地址没有可用的网络地址".to_string());
    }
    let mut last = String::new();
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(6)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!("连接对端失败：{last}（检查地址、端口和防火墙）"))
}

/// 读 HTTP 响应体时的缓冲读取器：把「已经随响应头一起读进来的字节」和
/// 后续 socket 读取统一起来，让上层可以按「读一行 / 读 N 字节」的方式解析。
struct RespReader<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a> RespReader<'a> {
    fn new(stream: &'a mut TcpStream, initial: Vec<u8>) -> Self {
        Self {
            stream,
            buf: initial,
            pos: 0,
        }
    }

    /// 缓冲区剩余字节；没有就再读一次，返回 false 表示对端已关闭。
    fn ensure(&mut self) -> Result<bool, String> {
        if self.pos < self.buf.len() {
            return Ok(true);
        }
        let mut tmp = [0u8; 16384];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf.clear();
                    self.pos = 0;
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(true);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("读取数据失败：{e}")),
            }
        }
    }

    /// 读一行（去掉行尾 \r\n），chunked 的分块长度行和结尾空行都用它。
    fn read_line(&mut self) -> Result<String, String> {
        let mut out = Vec::new();
        loop {
            if let Some(off) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let end = self.pos + off;
                out.extend_from_slice(&self.buf[self.pos..end]);
                self.pos = end + 1;
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return String::from_utf8(out)
                    .map_err(|_| "对端响应格式不正确（分块长度行不是文本）".to_string());
            }
            out.extend_from_slice(&self.buf[self.pos..]);
            self.pos = self.buf.len();
            if !self.ensure()? {
                return Err("对端提前关闭连接（分块数据不完整）".into());
            }
        }
    }

    /// 读最多 n 字节，返回实际读到的字节数（对端提前关闭时可能小于 n）。
    fn read_bytes(&mut self, n: usize, out: &mut Vec<u8>) -> Result<usize, String> {
        let mut remaining = n;
        while remaining > 0 {
            if !self.ensure()? {
                break;
            }
            let avail = self.buf.len() - self.pos;
            let take = avail.min(remaining);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            remaining -= take;
        }
        Ok(n - remaining)
    }

    /// 没有长度信息时读到连接关闭。
    fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        loop {
            if !self.ensure()? {
                return Ok(());
            }
            out.extend_from_slice(&self.buf[self.pos..]);
            self.pos = self.buf.len();
        }
    }
}

/// 读一个完整的 HTTP 响应：状态行 + 头 + body。
/// 支持 Content-Length、Transfer-Encoding: chunked（tiny_http 对超过 32KB
/// 的响应会自动改用 chunked）、以及无长度信息时读到连接关闭。
fn read_http_response(stream: &mut TcpStream, mut buf: Vec<u8>) -> Result<(u16, Vec<u8>), String> {
    let mut tmp = [0u8; 16384];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if n == 0 {
            return Err("对端提前关闭连接".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let content_length: Option<u64> = head.lines().find_map(|l| {
        let low = l.to_ascii_lowercase();
        low.strip_prefix("content-length:")
            .and_then(|v| v.trim().parse().ok())
    });
    let chunked = head.lines().any(|l| {
        let low = l.to_ascii_lowercase();
        low.strip_prefix("transfer-encoding:")
            .map(|v| v.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
    });
    if content_length.is_some_and(|n| n > MAX_FILE_BYTES) {
        return Err("对端文件过大".into());
    }

    let initial = buf.split_off(header_end);
    let mut reader = RespReader::new(stream, initial);
    let mut body = Vec::new();
    if chunked {
        read_chunked_body(&mut reader, &mut body)?;
    } else if let Some(len) = content_length {
        let got = reader.read_bytes(len as usize, &mut body)?;
        if (got as u64) < len {
            return Err(format!("对端数据不完整（收到 {got}/{len} 字节）"));
        }
    } else {
        reader.read_to_end(&mut body)?;
    }
    Ok((status, body))
}

/// 解析 chunked 编码：每块是「十六进制长度\r\n数据\r\n」，长度 0 表示结束。
fn read_chunked_body(reader: &mut RespReader, body: &mut Vec<u8>) -> Result<(), String> {
    loop {
        let line = reader.read_line()?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| format!("对端响应格式不正确（分块长度「{size_text}」无法解析）"))?;
        if size == 0 {
            // 结尾：读掉 trailer（若有）直到空行
            loop {
                let t = reader.read_line()?;
                if t.is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        if (body.len() + size) as u64 > MAX_FILE_BYTES {
            return Err("对端文件过大".into());
        }
        let got = reader.read_bytes(size, body)?;
        if got < size {
            return Err("对端数据不完整（分块数据提前结束）".into());
        }
        // 每块数据后面应跟 \r\n（容忍只有 \n 的实现）
        let mut eol = Vec::with_capacity(2);
        if reader.read_bytes(1, &mut eol)? < 1 {
            return Err("对端数据不完整（缺少分块结束符）".into());
        }
        if eol[0] == b'\r' {
            let mut lf = Vec::with_capacity(1);
            if reader.read_bytes(1, &mut lf)? < 1 || lf[0] != b'\n' {
                return Err("对端响应格式不正确（分块结束符错误）".into());
            }
        } else if eol[0] != b'\n' {
            return Err("对端响应格式不正确（分块结束符错误）".into());
        }
    }
}

fn http_get(
    host: &str,
    port: u16,
    path: &str,
    key: &str,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = connect_any(host, port)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {}\r\nX-Sync-Key: {key}\r\nConnection: close\r\n\r\n",
        peer_socket(host, port)
    );
    use std::io::Write;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;
    read_http_response(&mut stream, Vec::with_capacity(8192))
}

fn get_file(cfg: &Config, peer: &str, path: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let (host, port) = split_peer(peer, cfg.port)?;
    let encoded = url_encode(path);
    let (status, body) = http_get(
        &host,
        port,
        &format!("/sync2/file?path={encoded}"),
        &cfg.key,
        timeout,
    )?;
    if status != 200 {
        return Err(format!(
            "对端返回 {status}：{}",
            String::from_utf8_lossy(&body)
                .chars()
                .take(120)
                .collect::<String>()
        ));
    }
    Ok(body)
}

/// 预留的 POST JSON 客户端。配对当前走 GET 参数（更稳），这里保留给
/// 后续需要传大 body 的接口。
#[allow(dead_code)]
fn http_post_json(
    host: &str,
    port: u16,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = connect_any(host, port)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        peer_socket(host, port),
        body.len()
    );
    use std::io::Write;
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("发送请求失败：{e}"))?;
    stream
        .write_all(body)
        .map_err(|e| format!("发送数据失败：{e}"))?;
    read_http_response(&mut stream, Vec::with_capacity(4096))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------- 同步状态 ----------

/// 每台对端各自的状态。三台以上时，一台离线不影响其它台的显示。
#[derive(Clone, Default)]
struct PeerStat {
    addr: String,
    name: String,
    online: bool,
    last_sync: u64,
    last_error: String,
    pulled: usize,
    deleted: usize,
    conflicts: usize,
}

#[derive(Clone, Default)]
struct Status {
    running: bool,
    peer_online: bool,
    last_sync: u64,
    /// 上次「完整检查过一轮」的时间（即使没有数据变化也更新）。
    /// 界面用它显示「上次检查」，与「上次同步（真的有变化）」区分开，
    /// 不再每 20 秒把「上次同步」时间刷新一次、让人以为一直在同步数据。
    last_check: u64,
    /// 上次「尝试」同步的时间。失败时 last_sync 不会更新，
    /// 用它做节流，否则从未成功过时会每 2 秒重试一次。
    last_attempt: u64,
    last_result: String,
    last_error: String,
    phase: String,
    total: usize,
    done: usize,
    /// 本轮要下载的总字节数和已下载字节数，用来在界面上显示传输速度。
    bytes_total: u64,
    bytes_done: u64,
    pulled: usize,
    deleted: usize,
    conflicts: usize,
    /// 按对端分开的明细（自动发现配对后逐台显示）。
    peers: Vec<PeerStat>,
}

fn status_slot() -> &'static Mutex<Status> {
    static S: OnceLock<Mutex<Status>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Status::default()))
}

fn with_status<F: FnOnce(&mut Status)>(f: F) {
    let mut s = status_slot().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut s);
}

pub fn status_json(root: &Path) -> Value {
    let cfg = load_config(root);
    let m = machine(root);
    let s = status_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let peers: Vec<Value> = s
        .peers
        .iter()
        .map(|p| {
            json!({
                "addr": p.addr,
                "name": p.name,
                "online": p.online,
                "last_sync": p.last_sync,
                "last_sync_text": if p.last_sync == 0 { "尚未同步".to_string() } else { fmt_time(p.last_sync) },
                "last_error": p.last_error,
                "pulled": p.pulled,
                "deleted": p.deleted,
                "conflicts": p.conflicts,
            })
        })
        .collect();
    // 状态条用的「真失败」判断：对方关机只是等待，不算失败；
    // 清单格式错误、密钥错误、下载失败等才是用户需要立刻知道的问题（QA-004）。
    let sync_failed = s
        .peers
        .iter()
        .any(|p| !p.last_error.is_empty() && !p.last_error.contains("连接对端失败"))
        || (s.peers.is_empty()
            && !s.last_error.is_empty()
            && !s.last_error.contains("连接对端失败"));
    // 电脑列表：本机第 1 位；其余按“在线优先、有远程 IP 优先、名称”排序。
    let (self_lan, self_remote) = crate::netdirect::self_lan_remote();
    let mut comps: Vec<Value> = vec![json!({
        "name": m.name,
        "addr": format!("{}:{}", self_lan, cfg.port),
        "kind": "self",
        "online": true,
        "lan": self_lan,
        "remote": self_remote,
        "last_sync_text": "",
    })];
    let mut list: Vec<(bool, bool, String, Value)> = Vec::new();
    for addr in peer_list(&cfg) {
        let stat = s.peers.iter().find(|p| p.addr == addr);
        let online = stat.map(|p| p.online).unwrap_or(false);
        let meta = cfg.peer_meta.get(&addr).cloned().unwrap_or_default();
        let name = if meta.name.is_empty() {
            addr.clone()
        } else {
            meta.name.clone()
        };
        let has_remote = !meta.remote.is_empty();
        let kind = if meta.kind.is_empty() {
            "lan".to_string()
        } else {
            meta.kind.clone()
        };
        let last_sync = stat.map(|p| p.last_sync).unwrap_or(0);
        let item = json!({
            "name": name,
            "addr": addr,
            "kind": kind,
            "online": online,
            "lan": meta.lan,
            "remote": meta.remote,
            "last_sync": last_sync,
            "last_sync_text": if last_sync == 0 { "尚未同步".to_string() } else { fmt_time(last_sync) },
        });
        list.push((online, has_remote, name, item));
    }
    list.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    for (_, _, _, item) in list {
        comps.push(item);
    }
    let connected_count = comps
        .iter()
        .skip(1)
        .filter(|v| v.get("online").and_then(|x| x.as_bool()).unwrap_or(false))
        .count();
    let offline_count = comps.len().saturating_sub(1 + connected_count);
    json!({
        "enabled": cfg.enabled,
        "port": cfg.port,
        "peer": cfg.peers.first().cloned().unwrap_or_else(|| cfg.peer.clone()),
        "peer_list": peer_list(&cfg),
        "manual_peers": cfg.manual_peers.clone(),
        "peers": peers,
        "peer_count": peer_list(&cfg).len(),
        "computers": comps,
        "connected_count": connected_count,
        "offline_count": offline_count,
        "online_count": s.peers.iter().filter(|p| p.online).count(),
        "auto_discover": cfg.auto_discover,
        "sync_photos": cfg.sync_photos,
        // 最近一次看到的对端时间差（秒），以及历史冲突留档数量。
        "clock_skew": CLOCK_SKEW.load(Ordering::Relaxed),
        "conflict_files": conflict_file_count(root),
        // 本机本轮清单扫到的文件数；超过上限时 manifest_truncated 为 true，
        // 前端同步面板会提示「文件太多，本轮只同步了一部分」。
        "manifest_files": MANIFEST_FILES.load(Ordering::Relaxed),
        "manifest_truncated": MANIFEST_TRUNCATED.load(Ordering::Relaxed),
        "manifest_limit": MAX_ENTRIES,
        "machine": m.id,
        "name": m.name,
        "local_ips": local_ips(),
        "running": s.running,
        "paused": is_paused(),
        "peer_online": s.peer_online,
        "last_sync": s.last_sync,
        "last_sync_text": if s.last_sync == 0 { "尚未同步".to_string() } else { fmt_time(s.last_sync) },
        "last_check": s.last_check,
        "last_check_text": if s.last_check == 0 { "尚未检查".to_string() } else { fmt_time(s.last_check) },
        "last_result": s.last_result,
        "last_error": s.last_error,
        "sync_failed": sync_failed,
        "phase": s.phase,
        "total": s.total,
        "done": s.done,
        "bytes_total": s.bytes_total,
        "bytes_done": s.bytes_done,
        "pulled": s.pulled,
        "deleted": s.deleted,
        "conflicts": s.conflicts,
    })
}

fn local_ips() -> Vec<String> {
    // 解析网卡要跑 ipconfig，状态接口会频繁调用；网卡不会几秒一变，
    // 缓存 5 分钟，避免常驻后台每分钟拉起一个 ipconfig。
    static CACHE: std::sync::OnceLock<std::sync::Mutex<(u64, Vec<String>)>> =
        std::sync::OnceLock::new();
    let slot = CACHE.get_or_init(|| std::sync::Mutex::new((0, Vec::new())));
    let now = now_secs();
    if let Ok(c) = slot.lock() {
        if c.0 != 0 && now.saturating_sub(c.0) < 300 {
            return c.1.clone();
        }
    }
    let fresh = local_ips_now();
    if let Ok(mut c) = slot.lock() {
        *c = (now, fresh.clone());
    }
    fresh
}

fn local_ips_now() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |ip: &str| {
        let ip = ip.trim();
        if !ip.is_empty() && !out.iter().any(|x| x.as_str() == ip) {
            out.push(ip.to_string());
        }
    };
    // 默认出口（走默认路由的那块网卡）。
    if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if s.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = s.local_addr() {
                push(&a.ip().to_string());
            }
        }
    }
    // 多网卡电脑（有线 + 无线 / 虚拟网卡）默认出口只有一个，
    // 同机另一个实例可能从别的网卡进来，这里把本机所有 IPv4 都收进来。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("ipconfig");
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if let Ok(o) = cmd.output() {
            let text = String::from_utf8_lossy(&o.stdout);
            for line in text.lines() {
                // 只取 IPv4 地址行：英文 "IPv4 Address"，中文 "IPv4 地址"。
                if !line.contains("IPv4") || line.contains("IPv6") {
                    continue;
                }
                if let Some(ip) = first_ipv4(line) {
                    push(&ip);
                }
            }
        }
    }
    out
}

/// 从一行文本里取第一个形如 a.b.c.d 的地址，排除 0.0.0.0 / 255.x 掩码。
fn first_ipv4(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let cand = &line[start..i];
        let parts: Vec<&str> = cand.split('.').collect();
        if parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok()) {
            let first: u8 = parts[0].parse().unwrap_or(0);
            if first != 0 && first != 255 && first != 127 {
                return Some(cand.to_string());
            }
        }
    }
    None
}

// ---------- 同步执行 ----------

fn test_peer_timeout(
    root: &Path,
    peer_override: Option<&str>,
    key_override: Option<&str>,
    timeout: Duration,
) -> Value {
    let mut cfg = load_config(root);
    let peer = match peer_override {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => peer_list(&cfg).into_iter().next().unwrap_or_default(),
    };
    if peer.is_empty() {
        return json!({"ok": false, "error": "还没有可连接的电脑，请先开启异地同步"});
    }
    if let Some(k) = key_override {
        if !k.trim().is_empty() {
            cfg.key = k.to_string();
        }
    }
    match split_peer(&peer, cfg.port) {
        Ok((host, port)) => match http_get(&host, port, "/sync2/ping", &cfg.key, timeout) {
            Ok((200, body)) => match serde_json::from_slice::<Value>(&body) {
                Ok(v) => json!({"ok": true, "data": v}),
                Err(_) => json!({"ok": false, "error": "对端返回的不是同步数据，端口可能填错了"}),
            },
            Ok((code, body)) => json!({
                "ok": false,
                "error": if code == 401 { "密钥不正确".to_string() } else { format!("对端返回 {code}：{}", String::from_utf8_lossy(&body).chars().take(100).collect::<String>()) }
            }),
            Err(e) => json!({"ok": false, "error": e}),
        },
        Err(e) => json!({"ok": false, "error": e}),
    }
}

/// 轻量探测：只做 TCP 连接，不传数据。仅在同步详情打开时调用。
pub fn probe_peers(root: &Path) -> Value {
    let cfg = load_config(root);
    let peers = peer_list(&cfg);
    let mut handles = Vec::new();
    for addr in peers.into_iter().take(32) {
        let default_port = cfg.port;
        handles.push(std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let ok = match split_peer(&addr, default_port) {
                Ok((host, port)) => {
                    use std::net::ToSocketAddrs;
                    match (host.as_str(), port)
                        .to_socket_addrs()
                        .ok()
                        .and_then(|mut it| it.next())
                    {
                        Some(sa) => {
                            std::net::TcpStream::connect_timeout(&sa, Duration::from_millis(400))
                                .is_ok()
                        }
                        None => false,
                    }
                }
                Err(_) => false,
            };
            (addr, ok, started.elapsed().as_millis() as u64)
        }));
    }
    let mut results = Vec::new();
    for h in handles {
        if let Ok((addr, ok, ms)) = h.join() {
            with_peer_stat(&addr, |p| p.online = ok);
            results.push(json!({"addr": addr, "online": ok, "ms": ms}));
        }
    }
    json!({"ok": true, "results": results})
}

/// 按同步方式做一次连通性测试。
/// 返回的 targets 里，auto=true 表示这台对端握手成功、可以自动参与同步。
pub fn test_mode(root: &Path, mode: &str, key_override: Option<&str>) -> Value {
    let timeout = Duration::from_millis(2500);
    let mut targets: Vec<Value> = Vec::new();
    match mode {
        "lan" => {
            crate::netdirect::discover_now();
            let st = crate::netdirect::status_json(root);
            let devices = st
                .get("devices")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if devices.is_empty() {
                return json!({
                    "ok": false,
                    "mode": mode,
                    "summary": "没发现同一局域网的电脑",
                    "targets": [],
                    "note": "请确认对方也打开了软件，并且连的是同一个网络",
                });
            }
            for d in devices.into_iter().take(8) {
                let addr = d.get("addr").and_then(|v| v.as_str()).unwrap_or("");
                let name = d.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if addr.is_empty() {
                    continue;
                }
                targets.push(probe_target(root, addr, name, key_override, timeout));
            }
        }
        _ => return json!({"ok": false, "error": "未知的测试方式"}),
    }

    let ok_count = targets
        .iter()
        .filter(|t| t.get("ok").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let names: Vec<String> = targets
        .iter()
        .filter(|t| t.get("auto").and_then(|v| v.as_bool()).unwrap_or(false))
        .filter_map(|t| {
            t.get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| t.get("addr").and_then(|v| v.as_str()))
                .map(|s| s.to_string())
        })
        .collect();
    let summary = if ok_count > 0 {
        if names.is_empty() {
            format!("可用 · {ok_count} 台可以自动参与")
        } else {
            format!("可用 · 可以自动参与：{}", names.join("、"))
        }
    } else {
        let err = targets
            .iter()
            .find_map(|t| t.get("error").and_then(|v| v.as_str()))
            .unwrap_or("没有可测试的目标");
        format!("不可用：{err}")
    };
    json!({
        "ok": ok_count > 0,
        "mode": mode,
        "summary": summary,
        "targets": targets,
    })
}

/// 测一台目标：握手成功记 auto=true，名称优先用对端自报的电脑名。
fn probe_target(
    root: &Path,
    addr: &str,
    fallback_name: &str,
    key_override: Option<&str>,
    timeout: Duration,
) -> Value {
    let started = std::time::Instant::now();
    let r = test_peer_timeout(root, Some(addr), key_override, timeout);
    let ms = started.elapsed().as_millis() as u64;
    if r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let d = r.get("data").cloned().unwrap_or_else(|| json!({}));
        let name = d
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name);
        json!({
            "addr": addr,
            "name": name,
            "ok": true,
            "auto": true,
            "ms": ms,
            "version": d.get("version").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({
            "addr": addr,
            "name": fallback_name,
            "ok": false,
            "auto": false,
            "ms": ms,
            "error": r.get("error").and_then(|v| v.as_str()).unwrap_or("连接失败"),
        })
    }
}

static KICK: AtomicBool = AtomicBool::new(false);

/// 本机业务数据变化的计数。保存/上传/删除后 +1，
/// 后台通知线程看到变化就“按门铃”让对端立刻来拉（Dropbox/Syncthing 的
/// 变更通知思路）；门铃失败也没关系，原来的 20 秒轮询兜底。
static CHANGE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// 最近一次看到的“对端时间 - 本机时间”（秒）。只用于提示，不参与合并判断。
static CLOCK_SKEW: AtomicI64 = AtomicI64::new(0);
// 本轮清单实际扫到多少文件、有没有被上限截断（同步面板用）。
static MANIFEST_FILES: AtomicUsize = AtomicUsize::new(0);
static MANIFEST_TRUNCATED: AtomicBool = AtomicBool::new(false);
// 上次告警时的文件数，避免每 20 秒一轮刷一遍日志。
static MANIFEST_WARNED_AT: AtomicUsize = AtomicUsize::new(0);
static CLOCK_WARN_AT: AtomicU64 = AtomicU64::new(0);

/// 两台电脑时间差太大时提醒用户。15 分钟最多提醒一次，避免刷屏。
/// 先后判断已经不依赖时钟（有基线和字段时间），但差太多仍可能影响
/// 旧版本客户端和“两边都改过”时的取舍。
fn warn_clock_skew(root: &Path, peer_name: &str, skew: i64) {
    let now = now_secs();
    let last = CLOCK_WARN_AT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 900 {
        return;
    }
    if CLOCK_WARN_AT
        .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let mins = (skew.unsigned_abs() / 60).max(1);
    add_history(
        root,
        "警告",
        "",
        &format!(
            "两台电脑时间相差约 {mins} 分钟，修改先后可能判断不准；建议两台都开启自动校时"
        ),
        peer_name,
    );
}

/// 更新程序期间把自动同步停住：不再开启新一轮，避免升级替换文件时
/// 同步还在写 data。只停「新一轮」，正在跑的那一轮会到文件边界自然收尾；
/// 每个文件都是临时文件写完整再改名，所以停在哪都算完整，下一轮按清单
/// 只补缺的文件，等同于断点续传，不会留下半截垃圾。
static PAUSED: AtomicBool = AtomicBool::new(false);

/// 暂停/恢复自动同步。更新失败或取消时必须恢复，否则同步会一直停着。
pub fn pause(paused: bool) {
    PAUSED.store(paused, Ordering::Relaxed);
}

pub fn is_paused() -> bool {
    PAUSED.load(Ordering::Relaxed)
}

/// 保存/删除后调用，让后台尽快跑一次，而不是等下一个轮询周期。
pub fn kick() {
    KICK.store(true, Ordering::Relaxed);
}

/// 业务数据写盘成功时调用：本机尽快同步一次，并让对端也尽快来拉。
pub fn signal_local_change() {
    CHANGE_EPOCH.fetch_add(1, Ordering::Relaxed);
    kick();
}

/// 变更通知线程：合并短时间内的连续保存，逐个给已配对电脑“按门铃”。
/// 对端收到后只做一件事——立刻跑一轮同步。
fn start_notifier(st: Arc<AppState>) {
    std::thread::spawn(move || {
        let mut sent = 0u64;
        loop {
            // 只是看一个原子变量，1 秒一次足够；有变更才读配置、发通知。
            std::thread::sleep(Duration::from_secs(1));
            if is_paused() {
                continue;
            }
            let cur = CHANGE_EPOCH.load(Ordering::Relaxed);
            if cur == sent {
                continue;
            }
            // 一次粘贴多张照片会连续写很多文件：等一下再统一通知一次。
            std::thread::sleep(Duration::from_millis(400));
            sent = CHANGE_EPOCH.load(Ordering::Relaxed);
            let cfg = load_config(&st.root);
            if !cfg.enabled {
                continue;
            }
            for peer in peer_list(&cfg) {
                let Ok((host, port)) = split_peer(&peer, cfg.port) else {
                    continue;
                };
                let path = format!("/sync2/notify?key={}", url_encode(&cfg.key));
                let _ = http_get(&host, port, &path, &cfg.key, Duration::from_millis(900));
            }
        }
    });
}

/// 对一台对端跑一次同步。多台时由 run_once 逐个调用，单台失败不影响其它台。
fn run_peer(st: &AppState, cfg: &Config, peer: &str) -> Result<Value, String> {
    let root = st.root.as_path();
    let (host, port) = split_peer(peer, cfg.port)?;
    let me = machine(root);
    let started = std::time::Instant::now();

    with_status(|s| {
        s.phase = "连接对端".into();
        s.total = 0;
        s.done = 0;
        s.bytes_total = 0;
        s.bytes_done = 0;
        s.pulled = 0;
        s.deleted = 0;
        s.conflicts = 0;
    });

    let result = (|| -> Result<Value, String> {
        let (status, body) = http_get(
            &host,
            port,
            "/sync2/manifest",
            &cfg.key,
            Duration::from_secs(120),
        )?;
        if status == 401 {
            return Err("密钥不正确，请确认各台电脑填的是同一个同步密钥".into());
        }
        if status != 200 {
            return Err(format!("对端返回 {status}"));
        }
        let remote: Manifest =
            serde_json::from_slice(&body).map_err(|e| format!("对端清单格式不正确：{e}"))?;
        if remote.machine == me.id {
            return Err("对端地址填成了本机，请填写另一台电脑的地址".into());
        }
        // 时间差只做提示：合并判断靠基线 + 字段时间，不再靠“谁的文件更新”。
        if remote.now > 0 {
            let skew = remote.now as i64 - now_secs() as i64;
            CLOCK_SKEW.store(skew, Ordering::Relaxed);
            if skew.unsigned_abs() >= 120 {
                warn_clock_skew(root, &remote.name, skew);
            }
        }

        // 不在整个同步过程持写锁：首次同步几百兆照片可能要几十分钟，
        // 一直锁着会让用户点保存一直转圈。只在真正写/删单个文件时短暂加锁。
        // 先补齐"文件已不在本机"的兜底墓碑再算差异：否则"刚删除 + 立即同步"
        // 时本地清单里没有该文件、墓碑又还没落盘，会被当成缺失而从对方拉回，
        // 删除就被回滚了（build_manifest 内部的兜底写盘不覆盖这个时序）。
        flush_missing_tombs(root, cfg.sync_photos);
        let local = build_manifest(root, cfg.sync_photos);
        let mut idx = load_index(root);
        // 老安装第一次升级后还没有基线：双方清单哈希一致的文件才落基线。
        seed_bases(root, &local, &remote);
        let actions = plan(&remote, &local, cfg.sync_photos);
        with_status(|s| {
            s.total = actions.len();
            s.bytes_total = actions
                .iter()
                .map(|a| match a {
                    Action::Pull(e) | Action::Conflict(e) => e.size,
                    _ => 0,
                })
                .sum();
            s.bytes_done = 0;
            s.done = 0;
            // 只有真的算出有文件要传/合并时才宣布「正在同步」；
            // 空检查（拉取 0 项）不再把 running 置 true，界面就不会
            // 每 20 秒闪一次「同步中」却没有数据变化。
            if !actions.is_empty() {
                s.running = true;
                s.phase = "正在同步".to_string();
            }
        });

        let mut pulled = 0usize;
        let mut deleted = 0usize;
        let mut conflicts = 0usize;
        // 这一轮具体同步了哪些文件，汇总记录里直接列出来，
        // 不再只显示「更新 N 项」让人猜。
        let mut changed_files: Vec<String> = Vec::new();
        let mut deleted_files: Vec<String> = Vec::new();
        // 本轮从对方拉回来的路径：如果本机还留着“已删除”墓碑，要撤销掉，
        // 否则下一轮同步又会按墓碑把刚拉回来的文件删掉（回收站恢复后的场景）。
        let mut pulled_paths: Vec<String> = Vec::new();
        // 墓碑/索引都先在内存里改，循环结束各写一次盘：
        // 首次全量同步可能有 2000 多个文件，逐个重写大 JSON 会把同步拖到不可用。
        let mut pending_tombs: Vec<(String, Tomb)> = Vec::new();
        for (i, action) in actions.iter().enumerate() {
            match action {
                Action::Delete(r) => {
                    let rel = match safe_rel(&r.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    let target = data_dir(root).join(&rel);
                    // 本机本来就没有这个文件、墓碑也早就落过了：这条删除已经
                    // 处理完，不要每轮重复记一次“删除”。以前对端每次重发墓碑，
                    // 本机就再记一遍，同一批 61 个测试文件刷了 46 次历史。
                    if !target.is_file() {
                        if let Some(t) = load_tombs(root).get(&r.path) {
                            if t.at >= r.deleted_at {
                                continue;
                            }
                        }
                    }
                    {
                        let _g = st.lock_writes();
                        if target.is_file() {
                            // 先备份再删：同步误判（例如恢复项目被当成旧文件）
                            // 也不会把数据彻底抹掉。
                            if !backup_sync_deleted(root, &rel) {
                                add_history(
                                    root,
                                    "失败",
                                    &r.path,
                                    "删除前备份失败，已保留本机文件，下一轮再试",
                                    &remote.name,
                                );
                                continue;
                            }
                            remove_thumbs_for(root, &r.path);
                        }
                    }
                    // 文件删了，对应的共同祖先也一起清掉，避免以后重建时拿旧基线误判。
                    remove_base(root, &r.path);
                    pending_tombs.push((
                        r.path.clone(),
                        Tomb {
                            at: r.deleted_at,
                            by: remote.machine.clone(),
                            note: "对方已删除".to_string(),
                        },
                    ));
                    deleted += 1;
                    deleted_files.push(describe_path(&r.path));
                    add_history(
                        root,
                        "删除",
                        &r.path,
                        &format!("对方删除：{}", describe_path(&r.path)),
                        &remote.name,
                    );
                    crate::api::log_op(
                        st,
                        &format!("自动同步收到删除：{}", describe_path(&r.path)),
                    );
                }
                Action::Merge(entry) => {
                    let rel = match safe_rel(&entry.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    let local_path = data_dir(root).join(&rel);
                    with_status(|s| s.phase = format!("合并 {}", describe_path(&entry.path)));
                    let bytes = match get_file(cfg, peer, &entry.path, Duration::from_secs(300)) {
                        Ok(b) => b,
                        Err(e) => {
                            add_history(
                                root,
                                "失败",
                                &entry.path,
                                &format!("下载失败：{e}"),
                                &remote.name,
                            );
                            continue;
                        }
                    };
                    let local_bytes = fs::read(&local_path).unwrap_or_default();
                    let local_mtime = fs::metadata(&local_path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let lv = serde_json::from_slice::<Value>(&local_bytes).ok();
                    let rv = serde_json::from_slice::<Value>(&bytes).ok();
                    let mut tombs = load_item_tombs(root);
                    // 对端的条目删除墓碑也要落到本机，并按它删掉本地还留着的条目。
                    if !remote.item_tombs.is_empty() {
                        let mut merged_tombs = tombs.clone();
                        for (k, v) in &remote.item_tombs {
                            merged_tombs.insert(k.clone(), v.clone());
                        }
                        save_item_tombs(root, &merged_tombs);
                        tombs = merged_tombs;
                    }
                    let _g = st.lock_writes();
                    if let (Some(lv), Some(rv)) = (lv, rv) {
                        // 内容相同、只有数组顺序不同：不要再按字段合并。
                        // 合并总是“本地顺序优先”，两边顺序不同就会永远合不完。
                        // 用机器 id 小的一方的字节作为标准，两边执行同一规则后
                        // 落到完全相同的文件，下一轮指纹就一致了。
                        if same_json_ignoring_order(&lv, &rv) {
                            // 谁来定顺序：两边版本相同时按机器 id 小的一方；
                            // 版本不同则直接采用对端字节。这样即使只升级了一台，
                            // 旧版那台看到的文件和自己完全一样，也不会继续每轮刷合并。
                            let take_remote = if remote.version != env!("CARGO_PKG_VERSION") {
                                true
                            } else {
                                remote.machine < me.id
                            };
                            if take_remote && bytes != local_bytes {
                                if let Err(e) = write_atomic(&local_path, &bytes) {
                                    add_history(
                                        root,
                                        "失败",
                                        &entry.path,
                                        &format!("顺序对齐写入失败：{e}"),
                                        &remote.name,
                                    );
                                } else {
                                    let mtime = fs::metadata(&local_path)
                                        .ok()
                                        .and_then(|m| m.modified().ok())
                                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                        .map(|d| d.as_secs())
                                        .unwrap_or(local_mtime);
                                    idx.insert(
                                        entry.path.clone(),
                                        CacheEntry {
                                            size: bytes.len() as u64,
                                            mtime,
                                            hash: entry.hash.clone(),
                                        },
                                    );
                                    pulled += 1;
                                    changed_files.push(describe_path(&entry.path));
                                }
                            }
                            // 语义一致（只有顺序不同）：两边手里是同一份内容，
                            // 可以作为新的共同祖先，下一轮不用再靠时间判断。
                            if let Ok(text) = fs::read_to_string(&local_path) {
                                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                                    save_base(root, &entry.path, &v);
                                }
                            }
                            with_status(|s| s.done = i + 1);
                            continue;
                        }
                        let remote_newer = entry.mtime >= local_mtime;
                        let base = load_base(root, &entry.path);
                        let mut details: Vec<Value> = Vec::new();
                        let mut notes: Vec<String> = Vec::new();
                        let (merged, c) = if is_map_file(&entry.path) {
                            let (m, c, d) = merge_map_file(
                                &entry.path,
                                &lv,
                                &rv,
                                base.as_ref(),
                                remote_newer,
                                &tombs,
                                local_mtime,
                                entry.mtime,
                            );
                            details = d;
                            (m, c)
                        } else if entry.path.starts_with("ledger/") {
                            let (m, c, n) = merge_ledger_file(
                                &entry.path,
                                &lv,
                                &rv,
                                base.as_ref(),
                                remote_newer,
                                &tombs,
                                local_mtime,
                                entry.mtime,
                            );
                            notes = n;
                            (m, c)
                        } else {
                            let (m, c, d) = merge_doc_file(
                                &entry.path,
                                &lv,
                                &rv,
                                base.as_ref(),
                                remote_newer,
                                &tombs,
                                local_mtime,
                                entry.mtime,
                            );
                            details = d;
                            (m, c)
                        };
                        // 台账/项目文件是整份合并的，没有逐条明细：只要有差异，
                        // 就把本地、对方、合并三份都写进冲突留档，绝不静默丢版本。
                        if c > 0 && details.is_empty() {
                            details.push(json!({
                                "key": "整份文件",
                                "local": &lv,
                                "remote": &rv,
                                "merged": &merged,
                                "说明": format!("{c} 处两边差异，两个版本都已留档"),
                            }));
                        }
                        if !details.is_empty() {
                            save_merge_conflicts(root, &entry.path, &details);
                        }
                        let merged_bytes = serde_json::to_vec(&merged).unwrap_or_default();
                        let mut wrote = false;
                        if merged_bytes != local_bytes {
                            if let Err(e) = write_atomic(&local_path, &merged_bytes) {
                                add_history(
                                    root,
                                    "失败",
                                    &entry.path,
                                    &format!("写入合并结果失败：{e}"),
                                    &remote.name,
                                );
                                continue;
                            }
                            wrote = true;
                            let size = merged_bytes.len() as u64;
                            let mtime = fs::metadata(&local_path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(local_mtime);
                            let hash = fingerprint(&local_path, size, mtime);
                            idx.insert(entry.path.clone(), CacheEntry { size, mtime, hash });
                            pulled += 1;
                            changed_files.push(describe_path(&entry.path));
                        }
                        // 只有在能确定双方手里都是这份内容时，才把它推进成新的
                        // “共同祖先”；两边都改过、对方还没拿到合并结果时基线不动。
                        if can_advance_base(&lv, &rv, &merged, base.as_ref()) {
                            save_base(root, &entry.path, &merged);
                        }
                        if c > 0 {
                            conflicts += c;
                            let mut note = if entry.path.starts_with("ledger/") {
                                // 台账按字段合并：两边都改过同一项时取较晚的保存，
                                // 只有一边改过的字段保持那一边的内容（含清空）。
                                format!(
                                    "两边的台账条目已合并；{c} 处字段两边都改过且不同，已取修改时间较新的一次（另一方的修改未保留）"
                                )
                            } else {
                                format!(
                                    "两边都改过，已按条目自动合并；{c} 处同一项两边不同，已保留双方内容"
                                )
                            };
                            if notes.is_empty() {
                                notes = details
                                    .iter()
                                    .map(|d| {
                                        if let Some(s) = d.get("说明").and_then(|v| v.as_str()) {
                                            return s.to_string();
                                        }
                                        d.get("key")
                                            .and_then(|v| v.as_str())
                                            .map(|k| format!("更新：{k}"))
                                            .unwrap_or_default()
                                    })
                                    .filter(|s| !s.is_empty())
                                    .collect();
                            }
                            if !notes.is_empty() {
                                note.push_str(&format!("。具体：{}", notes.join("；")));
                            }
                            let mut hist_items = notes.clone();
                            hist_items.truncate(60);
                            add_history_items(
                                root,
                                "合并",
                                &entry.path,
                                &note,
                                &remote.name,
                                hist_items,
                            );
                        } else if wrote {
                            add_history_items(
                                root,
                                "合并",
                                &entry.path,
                                "已按修改时间合并对方的更新",
                                &remote.name,
                                notes,
                            );
                        }
                    } else if entry.mtime > local_mtime {
                        // 老数据/损坏文件无法解析：退回整文件，保留旧副本。
                        if let Some(name) = backup_conflict(root, &entry.path) {
                            add_history(
                                root,
                                "冲突",
                                &entry.path,
                                &format!("文件无法解析，保留旧副本 {name}，采用对方较新版本"),
                                &remote.name,
                            );
                            conflicts += 1;
                        }
                        if write_atomic(&local_path, &bytes).is_ok() {
                            pulled += 1;
                            if is_merge_file(&entry.path) {
                                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                                    save_base(root, &entry.path, &v);
                                }
                            }
                        }
                    }
                }
                Action::Pull(entry) | Action::Conflict(entry) => {
                    let is_conflict = matches!(action, Action::Conflict(_));
                    let rel = match safe_rel(&entry.path) {
                        Some(p) => p,
                        None => continue,
                    };
                    with_status(|s| s.phase = format!("下载 {}", describe_path(&entry.path)));
                    let bytes = match get_file(cfg, peer, &entry.path, Duration::from_secs(300)) {
                        Ok(b) => b,
                        Err(e) => {
                            add_history(
                                root,
                                "失败",
                                &entry.path,
                                &format!("下载失败：{e}"),
                                &remote.name,
                            );
                            continue;
                        }
                    };
                    let _g = st.lock_writes();
                    if is_conflict {
                        if let Some(name) = backup_conflict(root, &entry.path) {
                            add_history(
                                root,
                                "冲突",
                                &entry.path,
                                &format!("两边都改过，保留旧副本 {name}，采用对方较新版本"),
                                &remote.name,
                            );
                            conflicts += 1;
                        }
                    }
                    if let Err(e) = write_atomic(&data_dir(root).join(&rel), &bytes) {
                        add_history(
                            root,
                            "失败",
                            &entry.path,
                            &format!("写入失败：{e}"),
                            &remote.name,
                        );
                        continue;
                    }
                    with_status(|s| s.bytes_done += bytes.len() as u64);
                    remove_thumbs_for(root, &entry.path);
                    // 更新指纹缓存，避免下一次又当成“本地缺失”补墓碑
                    let mtime = fs::metadata(data_dir(root).join(&rel))
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(entry.mtime);
                    idx.insert(
                        entry.path.clone(),
                        CacheEntry {
                            size: bytes.len() as u64,
                            mtime,
                            hash: entry.hash.clone(),
                        },
                    );
                    pulled += 1;
                    changed_files.push(describe_path(&entry.path));
                    pulled_paths.push(entry.path.clone());
                    // 整份拉取后双方内容一致，这份内容就是新的共同祖先。
                    if is_merge_file(&entry.path) {
                        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                            save_base(root, &entry.path, &v);
                        }
                    }
                }
            }
            with_status(|s| s.done = i + 1);
        }
        if !pending_tombs.is_empty() {
            let mut tombs = load_tombs(root);
            for (path, t) in pending_tombs {
                tombs.insert(path, t);
            }
            save_tombs(root, &tombs);
        }
        if !pulled_paths.is_empty() {
            let mut tombs = load_tombs(root);
            let mut changed = false;
            for p in &pulled_paths {
                if tombs.remove(p).is_some() {
                    changed = true;
                }
            }
            if changed {
                save_tombs(root, &tombs);
            }
        }
        if pulled > 0 {
            save_index(root, &idx);
        }

        let summary = format!(
            "拉取 {pulled} 项，删除 {deleted} 项{}",
            if conflicts > 0 {
                format!("，冲突 {conflicts} 项")
            } else {
                String::new()
            }
        );
        let elapsed_secs = started.elapsed().as_secs_f64();
        if pulled > 0 {
            // 汇总里直接列文件，用户不用再点进去猜“1 项”是什么；
            // 同时带上本轮耗时，大文件同步时用户能直观看到进度花了多久。
            let mut items = changed_files.clone();
            for d in &deleted_files {
                items.push(format!("删除：{d}"));
            }
            items.truncate(40);
            add_history_items(
                root,
                "更新",
                "",
                &format!(
                    "同步更新 {pulled} 项{}，用时 {:.1} 秒",
                    if deleted > 0 {
                        format!("，删除 {deleted} 项")
                    } else {
                        String::new()
                    },
                    elapsed_secs
                ),
                &remote.name,
                items,
            );
        }
        if pulled + deleted + conflicts > 0 {
            crate::api::log_op(st, &format!("自动同步完成：{summary}"));
        }
        let now = now_secs();
        let changed = pulled + deleted + conflicts > 0;
        let peer_name = remote.name.clone();
        with_peer_stat(peer, |p| {
            p.name = peer_name;
            p.online = true;
            // 只有真的有数据变化才更新「上次同步」时间；空检查只更新
            // 全局的 last_check，界面才不会每 20 秒闪一次新时间。
            if changed {
                p.last_sync = now;
            }
            p.last_error.clear();
            p.pulled = pulled;
            p.deleted = deleted;
            p.conflicts = conflicts;
        });
        with_status(|s| {
            s.peer_online = true;
            s.last_check = now;
            if changed {
                s.last_sync = now;
            }
            s.last_result = if changed {
                summary.clone()
            } else {
                "没有数据变化".to_string()
            };
            s.last_error.clear();
            s.phase = "完成".into();
            s.pulled = pulled;
            s.deleted = deleted;
            s.conflicts = conflicts;
        });
        Ok(json!({
            "pulled": pulled,
            "deleted": deleted,
            "conflicts": conflicts,
            "summary": summary,
            "peer": remote.name,
        }))
    })();

    if let Err(e) = &result {
        let msg = e.clone();
        // 对端离线时每 20 秒重试一次；错误没变化就不重复写日志，
        // 否则一晚上能刷出几千条“连接失败”，把真正的操作记录埋掉。
        let changed = {
            let s = status_slot().lock().unwrap_or_else(|e| e.into_inner());
            s.last_error != msg
        };
        with_peer_stat(peer, |p| {
            p.online = !msg.contains("连接对端失败");
            p.last_error = msg.clone();
        });
        with_status(|s| {
            s.peer_online = !msg.contains("连接对端失败");
            s.last_error = msg.clone();
            s.last_check = now_secs();
            s.phase = "失败".into();
        });
        if changed {
            crate::api::log_warn(st, &format!("自动同步失败：{msg}"));
        }
    }
    result
}

fn with_peer_stat(addr: &str, f: impl FnOnce(&mut PeerStat)) {
    with_status(|s| {
        if let Some(p) = s.peers.iter_mut().find(|p| p.addr == addr) {
            f(p);
            return;
        }
        let mut p = PeerStat {
            addr: addr.to_string(),
            ..Default::default()
        };
        f(&mut p);
        s.peers.push(p);
    });
}

/// 汇总：逐台同步。任一台在线就算成功，避免一台离线把整体状态变成失败。
pub fn run_once(st: &AppState) -> Result<Value, String> {
    let cfg = load_config(&st.root);
    let peers = peer_list(&cfg);
    if peers.is_empty() {
        return Err("还没有可同步的电脑，请先在其他电脑上开启自动同步".into());
    }
    with_status(|s| {
        s.last_attempt = now_secs();
        s.phase = "检查中".into();
    });
    let mut ok = 0usize;
    let mut errs: Vec<String> = Vec::new();
    for peer in &peers {
        match run_peer(st, &cfg, peer) {
            Ok(_) => ok += 1,
            Err(e) => errs.push(format!("{peer}：{e}")),
        }
    }
    // 已经从对端列表里移除的旧状态一并清掉，界面不会留着“幽灵设备”。
    with_status(|s| {
        s.peers.retain(|p| peers.iter().any(|x| x == &p.addr));
        s.running = false;
        s.peer_online = ok > 0;
        if ok == 0 {
            s.last_error = errs.join("；");
            s.phase = "失败".into();
        }
    });
    if ok == 0 {
        return Err(errs.join("；"));
    }
    Ok(json!({"ok": ok, "total": peers.len(), "errors": errs}))
}

// ---------- 自动发现与配对 ----------

/// 与一台新设备交换密钥。双方各自记下对方密钥，之后互相信任，不用手填。
/// 只允许私网地址（同一局域网，或蒲公英这类虚拟内网）。
pub(crate) fn pair_with_lan(root: &Path, host: &str, port: u16) -> Result<(), String> {
    pair_request(root, host, port, Duration::from_secs(8), "lan")
}

/// 手动填多个 IP 时用短一点的超时，避免一台连不上就等太久。
pub(crate) fn pair_with_lan_quick(root: &Path, host: &str, port: u16) -> Result<(), String> {
    pair_request(root, host, port, Duration::from_secs(3), "remote")
}

fn pair_request(
    root: &Path,
    host: &str,
    port: u16,
    timeout: Duration,
    kind: &str,
) -> Result<(), String> {
    let cfg = load_config(root);
    let m = machine(root);
    let mut query = format!(
        "/sync2/pair?key={}&name={}&machine={}&port={}",
        url_encode(&cfg.key),
        url_encode(&m.name),
        url_encode(&m.id),
        cfg.port
    );
    query.push_str("&lan_auto=1");
    let (status, resp) = http_get(host, port, &query, "", timeout)?;
    if status != 200 {
        return Err(format!("对方拒绝配对（{status}）"));
    }
    let v: Value = serde_json::from_slice(&resp).unwrap_or(json!({}));
    let their_key = v
        .get("key")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if their_key.chars().count() < 6 {
        return Err("对方没有返回密钥".into());
    }
    let their_name = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let their_lan = v
        .get("lan")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let their_remote = v
        .get("remote")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let addr = peer_socket(host, port);
    // 注意：不在这里改 enabled —— 用户关掉「启用自动同步」后，
    // 不能被对方的配对请求偷偷打开。
    update_config(root, |cfg| {
        {
            let meta = cfg.peer_meta.entry(addr.clone()).or_default();
            if !their_name.is_empty() {
                meta.name = their_name;
            }
            if !their_lan.is_empty() {
                meta.lan = their_lan;
            }
            if !their_remote.is_empty() {
                meta.remote = their_remote;
            }
            meta.kind = kind.to_string();
        }
        if !cfg.peers.iter().any(|p| p == &addr) {
            if cfg.peers.len() >= 32 {
                cfg.peers.remove(0);
            }
            cfg.peers.push(addr);
        }
        if !cfg.trusted.iter().any(|k| constant_eq(k, &their_key)) {
            if cfg.trusted.len() >= 32 {
                cfg.trusted.remove(0);
            }
            cfg.trusted.push(their_key);
        }
    })
}

/// 在同 Tailscale 网络里找运行本软件的设备，自动配对并开始同步。
pub fn discover(_st: &AppState) -> Value {
    // 局域网广播与配对由 netdirect 后台线程持续处理；
    // 这里只在用户点「重新查找」时补发一次广播并返回当前设备。
    crate::netdirect::discover_now()
}

// ---------- 常驻服务 ----------

fn constant_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 是否私网/局域网地址。只对这类地址开放「同网自动配对」。
fn is_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            // 100.64.0.0/10 是运营商级 NAT 的共享地址段，Tailscale/NetBird
            // 这类组网软件常用，它不是公网地址，允许配对。
            let shared = o[0] == 100 && (64..=127).contains(&o[1]);
            v4.is_private() || v4.is_link_local() || v4.is_loopback() || shared
        }
        std::net::IpAddr::V6(v6) => {
            // fc00::/7 唯一本地地址、fe80::/10 链路本地、回环。
            let seg = v6.segments();
            (seg[0] & 0xfe00) == 0xfc00 || (seg[0] & 0xffc0) == 0xfe80 || v6.is_loopback()
        }
    }
}

fn sync_key_header(req: &tiny_http::Request) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("X-Sync-Key"))
        .map(|h| h.value.as_str().to_string())
}

fn respond_json(req: tiny_http::Request, code: u16, v: Value) {
    let body = serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string());
    let mut resp = tiny_http::Response::from_string(body);
    resp = resp.with_status_code(tiny_http::StatusCode(code));
    let _ = req.respond(resp);
}

/// 同时监听 IPv4 和 IPv6。Windows 的 IPv6 socket 默认只收 v6，
/// 所以不能只绑 [::]，必须两个都绑。
fn serve(st: Arc<AppState>, port: u16) {
    {
        let st = st.clone();
        std::thread::spawn(move || match tiny_http::Server::http(("0.0.0.0", port)) {
            Ok(s) => {
                crate::api::log(&st, &format!("自动同步服务已监听 0.0.0.0:{port}"));
                serve_on(st, s);
            }
            Err(e) => crate::api::log_warn(
                &st,
                &format!("自动同步端口 {port}（IPv4）启动失败：{e}（端口可能被占用）"),
            ),
        });
    }
    std::thread::spawn(move || {
        let addr = std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
        match tiny_http::Server::http(addr) {
            Ok(s) => {
                crate::api::log(&st, &format!("自动同步服务已监听 [::]:{port}"));
                serve_on(st, s);
            }
            Err(e) => crate::api::log_warn(&st, &format!("自动同步端口 {port}（IPv6）未启用：{e}")),
        }
    });
}

fn serve_on(st: Arc<AppState>, server: tiny_http::Server) {
    for mut req in server.incoming_requests() {
        let url = req.url().to_string();
        let (path, query) = match url.split_once('?') {
            Some((p, q)) => (p, q),
            None => (url.as_str(), ""),
        };
        if !path.starts_with("/sync2/") {
            respond_json(req, 404, json!({"ok": false, "error": "not found"}));
            continue;
        }

        // 自动配对：这两条必须放在密钥校验之前。
        // hello 只回显“我是本软件”，pair 只接受私有网段来的密钥交换，
        // 同一 Tailscale 账号本身就是信任边界，所以配对后两台不用再手填密钥。
        if path == "/sync2/hello" {
            let m = machine(&st.root);
            let (lan, remote) = crate::netdirect::self_lan_remote();
            respond_json(
                req,
                200,
                json!({
                    "ok": true,
                    "app": "itm-workben",
                    "name": m.name,
                    "machine": m.id,
                    "version": env!("CARGO_PKG_VERSION"),
                    "port": load_config(&st.root).port,
                    "lan": lan,
                    "remote": remote,
                }),
            );
            continue;
        }
        if path == "/sync2/pair" {
            let Some(remote) = req.remote_addr().copied() else {
                respond_json(req, 400, json!({"ok": false, "error": "无法识别来源地址"}));
                continue;
            };
            let mut buf = Vec::new();
            let _ = req.as_reader().read_to_end(&mut buf);
            let body: Value = serde_json::from_slice(&buf).unwrap_or(json!({}));
            // 正常走 POST JSON；兼容 GET 查询参数，方便排障和老版本调用。
            let key = body
                .get("key")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| query_param(query, "key"))
                .unwrap_or_default()
                .trim()
                .to_string();
            if key.chars().count() < 6 || key.chars().count() > 64 {
                respond_json(req, 400, json!({"ok": false, "error": "密钥长度不正确"}));
                continue;
            }
            // 同一台电脑上的另一个实例（开发版/测试实例）不允许配对，
            // 否则测试数据会通过自动同步混进真实数据。
            if is_self_ip(&remote.ip()) {
                respond_json(
                    req,
                    403,
                    json!({"ok": false, "error": "同一台电脑上的不同实例不会互相同步"}),
                );
                continue;
            }
            let cfg = load_config(&st.root);
            // 只接受来自私网地址的配对：同一局域网，或蒲公英这类虚拟内网。
            if !cfg.auto_discover || !is_private_ip(remote.ip()) {
                respond_json(
                    req,
                    403,
                    json!({"ok": false, "error": "只支持同一局域网或虚拟内网的电脑"}),
                );
                continue;
            }
            // 用对端地址的“源 IP + 对方端口”登记。对方端口与本机不同时，
            // 对方会在自己的 pair 请求里带上它自己的端口。
            let peer_port = body
                .get("port")
                .and_then(|v| v.as_u64())
                .or_else(|| query_param(query, "port").and_then(|p| p.parse().ok()))
                .filter(|p| (1024..=65535).contains(p))
                .unwrap_or(cfg.port as u64) as u16;
            let addr = peer_socket(&remote.ip().to_string(), peer_port);
            let peer_name = body
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| query_param(query, "name"))
                .unwrap_or_else(|| "另一台电脑".to_string());
            let kind = if crate::netdirect::is_same_lan(&remote.ip().to_string()) {
                "lan"
            } else {
                "remote"
            };
            // 基于最新配置修改，避免和后台配对线程互相覆盖。
            let our_key = match update_config(&st.root, |cfg| {
                if !cfg.peers.iter().any(|p| p == &addr) {
                    if cfg.peers.len() >= 32 {
                        cfg.peers.remove(0);
                    }
                    cfg.peers.push(addr.clone());
                }
                if !cfg.trusted.iter().any(|k| constant_eq(k, &key)) {
                    if cfg.trusted.len() >= 32 {
                        cfg.trusted.remove(0);
                    }
                    cfg.trusted.push(key);
                }
                let meta = cfg.peer_meta.entry(addr.clone()).or_default();
                meta.name = peer_name.clone();
                meta.kind = kind.to_string();
                // 保留用户「启用自动同步」的开关状态，不因为被请求配对就打开。
                cfg.key.clone()
            }) {
                Ok(k) => k,
                Err(e) => {
                    respond_json(req, 500, json!({"ok": false, "error": e}));
                    continue;
                }
            };
            crate::api::log_op(
                &st,
                &format!("自动同步：已与「{peer_name}」（{addr}）自动配对"),
            );
            kick();
            let m = machine(&st.root);
            let (lan, remote_ip) = crate::netdirect::self_lan_remote();
            respond_json(
                req,
                200,
                json!({
                    "ok": true,
                    "key": our_key,
                    "name": m.name,
                    "machine": m.id,
                    "port": cfg.port,
                    "lan": lan,
                    "remote": remote_ip,
                }),
            );
            continue;
        }

        let cfg = load_config(&st.root);
        let key = sync_key_header(&req)
            .or_else(|| query_param(query, "key"))
            .unwrap_or_default();
        let authed =
            constant_eq(&key, &cfg.key) || cfg.trusted.iter().any(|k| constant_eq(k, &key));
        if !authed {
            respond_json(req, 401, json!({"ok": false, "error": "密钥不正确"}));
            continue;
        }
        match path {
            "/sync2/ping" => {
                let m = machine(&st.root);
                let (lan, remote) = crate::netdirect::self_lan_remote();
                respond_json(
                    req,
                    200,
                    json!({
                        "ok": true,
                        "app": "itm-workben",
                        "name": m.name,
                        "machine": m.id,
                        "version": env!("CARGO_PKG_VERSION"),
                        "lan": lan,
                        "remote": remote,
                    }),
                );
            }
            "/sync2/notify" => {
                // 对端刚保存了数据，按了一下门铃：本机立刻跑一轮拉取。
                // 只触发同步，不做任何写入；密钥已在上面校验。
                kick();
                respond_json(req, 200, json!({"ok": true}));
            }
            "/sync2/manifest" => {
                let manifest = build_manifest(&st.root, cfg.sync_photos);
                respond_json(req, 200, json!(manifest));
            }
            "/sync2/file" => {
                let rel = query_param(query, "path").unwrap_or_default();
                let Some(safe) = safe_rel(&rel) else {
                    respond_json(req, 400, json!({"ok": false, "error": "路径不合法"}));
                    continue;
                };
                let p = data_dir(&st.root).join(safe);
                if !p.is_file() {
                    respond_json(req, 404, json!({"ok": false, "error": "文件不存在"}));
                    continue;
                }
                match fs::File::open(&p) {
                    Ok(f) => {
                        let mut resp = tiny_http::Response::from_file(f);
                        resp.add_header(
                            tiny_http::Header::from_bytes(
                                b"Content-Type",
                                b"application/octet-stream",
                            )
                            .unwrap(),
                        );
                        let _ = req.respond(resp);
                    }
                    Err(e) => respond_json(
                        req,
                        500,
                        json!({"ok": false, "error": format!("读取失败：{e}")}),
                    ),
                }
            }
            _ => respond_json(req, 404, json!({"ok": false, "error": "unknown"})),
        }
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == name {
            Some(url_decode(v))
        } else {
            None
        }
    })
}

/// 清掉上次中断留下的临时文件（.sync-tmp-*）。
/// write_atomic 是「写完整临时文件再改名」，被强杀时正式文件仍是旧的、
/// 临时文件是半截的；启动时删掉这些残留，既不会同步出去，也不会越积越多。
fn clean_stale_temp(root: &Path) {
    let mut stack = vec![data_dir(root)];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !is_skip_dir(&name) {
                    stack.push(e.path());
                }
            } else if name.starts_with(".sync-tmp-") {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

/// 启动常驻服务 + 后台同步循环。
pub fn start(st: Arc<AppState>) {
    // 上一轮进程如果在写文件时被更新/关机杀掉，这里把半截临时文件清掉。
    clean_stale_temp(&st.root);
    let cfg = load_config(&st.root);
    let port = cfg.port;
    let peers = peer_list(&cfg);
    crate::api::log(
        &st,
        &format!(
            "自动同步{}：端口 {port}，已配对 {} 台{}",
            if cfg.enabled {
                "已启用"
            } else {
                "未启用"
            },
            peers.len(),
            if peers.is_empty() {
                String::new()
            } else {
                format!("（{}）", peers.join("、"))
            }
        ),
    );
    {
        let st = st.clone();
        std::thread::spawn(move || serve(st, port));
    }
    // 局域网自动发现：持续广播、自动配对，不依赖任何第三方。
    crate::netdirect::start(st.clone());
    // 变更通知：本机保存后让对端立刻来拉；失败由下面的 120 秒轮询兜底。
    start_notifier(st.clone());
    std::thread::spawn(move || loop {
        // 更新程序期间把整轮自动同步停住：不读 config、不消费 KICK。
        // 恢复后第一次轮询会立刻补跑，等于从中断处继续，不丢数据。
        if is_paused() {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        }
        let cfg = load_config(&st.root);
        let kicked = KICK.swap(false, Ordering::Relaxed);
        let peers = peer_list(&cfg);
        let active = cfg.enabled && !peers.is_empty();
        if active {
            let due = {
                let s = status_slot().lock().unwrap_or_else(|e| e.into_inner());
                // 保存后会通过 notifier 立刻同步，这里的轮询只是兜底：
                // 对端在线 120 秒一轮，离线 300 秒。清单扫描要遍历全部数据，
                // 拉长间隔能明显降低常驻 CPU/磁盘；真正改数据仍会秒级通知。
                let interval = if s.peer_online { 120 } else { 300 };
                s.last_attempt == 0 || now_secs().saturating_sub(s.last_attempt) >= interval
            };
            if kicked || due {
                let _ = run_once(&st);
            }
        }
        // 有对端时 5 秒看一次门铃；没配置同步时 15 秒看一次即可，
        // 不再每 2 秒读一遍同步配置。
        std::thread::sleep(Duration::from_secs(if active { 5 } else { 15 }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fire_record(desc: &str, ts: u64) -> Value {
        json!({
            "_同步时间": 100,
            "日期": "2026-12-05",
            "照片": [],
            "系统": [{
                "名称": "消火栓系统",
                "状态": "部分异常",
                "异常": [{"id": "an_1", "描述": desc, "类型": "", "_同步时间": ts}]
            }]
        })
    }

    const LONG_DESC: &str = "全楼消报未通电、二楼北走道西侧2309房间旁消火栓柜门被桌椅遮挡。";
    const SHORT_DESC: &str = "二楼北走道西侧2309房间旁消火栓柜门被桌椅遮挡。";

    #[test]
    fn three_way_only_remote_changed_wins_without_any_timestamps() {
        // 模拟旧版客户端：改过的描述没有时间戳。有共同祖先就不靠时钟，
        // 直接判成“只有对方改过”。这正是 Git 三方合并的规则。
        let base = fire_record("旧描述", 0);
        let l = base.clone();
        let mut r = base.clone();
        r["系统"][0]["异常"][0]["描述"] = json!("对方改成的新描述");
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &json!({"勤政楼": l}),
            &json!({"勤政楼": r}),
            Some(&json!({"勤政楼": base})),
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(
            m["勤政楼"]["系统"][0]["异常"][0]["描述"],
            "对方改成的新描述"
        );
        assert_eq!(c, 0, "只有一边改过不算冲突");
    }

    #[test]
    fn three_way_only_local_changed_wins_even_if_remote_file_is_newer() {
        let base = fire_record("旧描述", 0);
        let mut l = base.clone();
        l["系统"][0]["异常"][0]["描述"] = json!("我改成的新描述");
        let r = base.clone();
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &json!({"勤政楼": l}),
            &json!({"勤政楼": r}),
            Some(&json!({"勤政楼": base})),
            true, // 文件时间看起来对方更新，但内容没变，不能听对方的
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(
            m["勤政楼"]["系统"][0]["异常"][0]["描述"],
            "我改成的新描述"
        );
        assert_eq!(c, 0);
    }

    #[test]
    fn three_way_both_changed_still_uses_field_times() {
        let base = fire_record("旧描述", 0);
        let l = fire_record("我改的", 100);
        let r = fire_record("对方改的", 200);
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &json!({"勤政楼": l}),
            &json!({"勤政楼": r}),
            Some(&json!({"勤政楼": base})),
            false,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["勤政楼"]["系统"][0]["异常"][0]["描述"], "对方改的");
        assert_eq!(c, 1, "两边都改过同一处，记一次冲突");
    }

    #[test]
    fn three_way_deletion_wins_when_the_other_side_is_unchanged() {
        let a = fire_record("旧描述", 0);
        let base = json!({"勤政楼": a.clone(), "求是楼": a.clone()});
        // 本机删了求是楼，对方没动。
        let l = json!({"勤政楼": a.clone()});
        let r = base.clone();
        let (m, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            Some(&base),
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert!(m.get("求是楼").is_none(), "本机的删除不能被对方旧文件带回来");
        // 反过来：对方删了求是楼，本机没动。
        let l2 = base.clone();
        let r2 = json!({"勤政楼": a});
        let (m2, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l2,
            &r2,
            Some(&base),
            false,
            &ItemTombs::new(),
            100,
            200,
        );
        assert!(m2.get("求是楼").is_none(), "对方删掉的条目本机要跟着删");
    }

    #[test]
    fn base_only_advances_when_the_other_side_can_have_the_result() {
        let b = json!({"x": 1});
        let l = json!({"x": 2});
        let r = json!({"x": 1});
        // 只有本机改：对方手里就是基线，合并结果本机马上能传给对方，可推进。
        assert!(can_advance_base(&l, &r, &l, Some(&b)));
        // 双方都改且结果既不是本机也不是对方：对方还没拿到，不能推进。
        let r2 = json!({"x": 3});
        let merged = json!({"x": 4});
        assert!(!can_advance_base(&l, &r2, &merged, Some(&b)));
        // 两边本来就一样：可以推进。
        assert!(can_advance_base(&l, &l.clone(), &l, Some(&b)));
        // 没有基线时只有完全一致才推进。
        assert!(!can_advance_base(&l, &r, &l, None));
    }

    #[test]
    fn changed_fields_brief_names_the_real_field() {
        let base = fire_record("旧描述", 0);
        let mut r = base.clone();
        r["系统"][0]["异常"][0]["描述"] = json!("新描述");
        let brief = changed_fields_brief(&base, &r);
        assert!(brief.contains("描述"), "应指出具体字段：{brief}");
    }

    #[test]
    fn content_eq_ignores_internal_timestamps() {
        let a = fire_record("同一句", 100);
        let b = fire_record("同一句", 900);
        assert!(content_eq(&a, &b));
    }

    #[test]
    fn content_eq_ignores_array_order() {
        // 合并结果以本地顺序优先，两边顺序不同很常见；不能因此判成“都改了”。
        let a = json!({"照片": ["a.jpg", "b.jpg"], "系统": [{"名称": "x"}, {"名称": "y"}]});
        let b = json!({"照片": ["b.jpg", "a.jpg"], "系统": [{"名称": "y"}, {"名称": "x"}]});
        assert!(content_eq(&a, &b));
    }

    #[test]
    fn three_way_ledger_only_remote_changed_without_timestamps() {
        let file = "ledger/p.json";
        let base = json!({"记录": [{"id": "a", "问题描述": "旧描述"}]});
        let l = base.clone();
        let r = json!({"记录": [{"id": "a", "问题描述": "对方改的新描述"}]});
        let (m, c, _) = merge_ledger_file(
            file,
            &l,
            &r,
            Some(&base),
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["记录"][0]["问题描述"], "对方改的新描述");
        assert_eq!(c, 0);
    }

    #[test]
    fn three_way_doc_only_remote_changed() {
        let file = "projects/p.json";
        let base = json!({"楼栋": [{"名称": "A"}]});
        let l = base.clone();
        let r = json!({"楼栋": [{"名称": "A"}, {"名称": "B"}]});
        let (m, c, _) = merge_doc_file(
            file,
            &l,
            &r,
            Some(&base),
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["楼栋"].as_array().unwrap().len(), 2);
        assert_eq!(c, 0);
    }

    #[test]
    fn seed_bases_only_when_both_sides_have_the_same_hash() {
        let root = crate::testutil::temp_dir("sync-base-seed");
        let rel = "records/p/2026-12.json";
        fs::create_dir_all(root.join("data/records/p")).unwrap();
        fs::write(root.join("data").join(rel), br#"{"a":1}"#).unwrap();
        let local = manifest(vec![entry(rel, "same", 100, 0)]);
        let remote_same = manifest(vec![entry(rel, "same", 100, 0)]);
        seed_bases(&root, &local, &remote_same);
        assert!(base_path(&root, rel).unwrap().exists(), "一致时应落基线");
        // 对方的哈希不同：说明还没共识，不能落基线。
        let rel2 = "records/p/2026-11.json";
        fs::write(root.join("data").join(rel2), br#"{"a":2}"#).unwrap();
        let local2 = manifest(vec![entry(rel2, "aaa", 100, 0)]);
        let remote2 = manifest(vec![entry(rel2, "bbb", 100, 0)]);
        seed_bases(&root, &local2, &remote2);
        assert!(!base_path(&root, rel2).unwrap().exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn signal_local_change_bumps_epoch() {
        let before = CHANGE_EPOCH.load(Ordering::Relaxed);
        signal_local_change();
        assert!(CHANGE_EPOCH.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn shortened_anomaly_text_wins_when_newer() {
        // 现场故障：用户把描述改短后，旧版按“谁长信谁”把前半句写回来了。
        let l = fire_record(LONG_DESC, 100);
        let r = fire_record(SHORT_DESC, 200);
        let tombs = ItemTombs::new();
        let file = "records/p/2026-12.json";
        let (m, _) = merge_fire_record(&l, &r, false, file, "勤政楼", &tombs);
        assert_eq!(m["系统"][0]["异常"][0]["描述"], SHORT_DESC);
        // 反过来（本机是新的）也要收敛到同一句，不能两台各自留住自己的。
        let (m2, _) = merge_fire_record(&r, &l, true, file, "勤政楼", &tombs);
        assert_eq!(m2["系统"][0]["异常"][0]["描述"], SHORT_DESC);
    }

    #[test]
    fn cleared_anomaly_text_sticks() {
        // 用户把描述清空也是一次修改，不能被对方的旧文本填回来。
        let l = fire_record("灭火器过期", 100);
        let r = fire_record("", 200);
        let (m, _) = merge_fire_record(
            &l,
            &r,
            false,
            "records/p/2026-12.json",
            "勤政楼",
            &ItemTombs::new(),
        );
        assert_eq!(m["系统"][0]["异常"][0]["描述"], "");
    }

    #[test]
    fn rewritten_anomaly_text_is_not_concatenated() {
        // 整句重写（两边互不包含）也按时间取较新的一方，不再拼成“新；旧”。
        let l = fire_record("一层消火栓箱玻璃破损", 100);
        let r = fire_record("二层消火栓箱玻璃破损", 200);
        let (m, _) = merge_fire_record(
            &l,
            &r,
            false,
            "records/p/2026-12.json",
            "勤政楼",
            &ItemTombs::new(),
        );
        assert_eq!(m["系统"][0]["异常"][0]["描述"], "二层消火栓箱玻璃破损");
    }

    #[test]
    fn deleted_anomaly_is_not_resurrected_by_sync() {
        let file = "records/p/2026-12.json";
        let l = json!({"_同步时间": 100, "系统": []});
        let r = fire_record("灭火器过期", 100);
        let mut tombs = ItemTombs::new();
        tombs.insert(
            item_key(file, &anomaly_tomb_key("勤政楼", "消火栓系统", "an_1")),
            ItemTomb {
                at: 300,
                by: "m1".into(),
                note: "删除实测异常项".into(),
            },
        );
        let (m, _) = merge_fire_record(&l, &r, false, file, "勤政楼", &tombs);
        assert_eq!(m["系统"][0]["异常"].as_array().unwrap().len(), 0);
        // 删除之后对方又改过（时间晚于墓碑），说明确实改动了，保留。
        let newer = fire_record("灭火器过期（已更换）", 400);
        let (m2, _) = merge_fire_record(&l, &newer, false, file, "勤政楼", &tombs);
        assert_eq!(m2["系统"][0]["异常"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn processing_note_uses_its_own_field_time() {
        let l = json!({
            "日期": "2026-12-05", "处理情况": "已上报，等待更换",
            "_字段时间": {"处理情况": 100}
        });
        let r = json!({
            "日期": "2026-12-05", "处理情况": "已更换",
            "_字段时间": {"处理情况": 200}
        });
        let (m, _) = merge_fire_record(
            &l,
            &r,
            false,
            "records/p/2026-12.json",
            "勤政楼",
            &ItemTombs::new(),
        );
        assert_eq!(m["处理情况"], "已更换");
    }

    #[test]
    fn tenant_problem_edit_by_same_id_wins() {
        let l = json!({
            "问题项": ["灭火器压力不足"], "问题项ID": ["p1"], "_同步时间": 100
        });
        let r = json!({
            "问题项": ["灭火器过期"], "问题项ID": ["p1"], "_同步时间": 200
        });
        let (m, _) = merge_tenant_record(&l, &r, true);
        assert_eq!(m["问题项"], json!(["灭火器过期"]));
        assert_eq!(m["问题项ID"], json!(["p1"]));
        // 本机较新时保留本机文本，不会多出一行旧问题。
        let (m2, _) = merge_tenant_record(&l, &r, false);
        assert_eq!(m2["问题项"], json!(["灭火器压力不足"]));
        assert_eq!(m2["问题项ID"], json!(["p1"]));
    }

    #[test]
    fn config_recovers_from_backup_instead_of_resetting_peers() {
        let root = crate::testutil::temp_dir("sync-cfg-recover");
        let _ = load_config(&root);
        update_config(&root, |c| {
            c.key = "abcdef123456".into();
            c.peers = vec!["172.16.2.150:17878".into()];
            c.manual_peers = vec!["172.16.2.150:17878".into()];
        })
        .unwrap();
        // 再写一次，让上一份（含远程 IP）进入 .bak
        update_config(&root, |c| c.port = DEFAULT_PORT).unwrap();
        // 模拟保存途中「正式文件先被移走、还没改名」的瞬间。
        fs::remove_file(config_path(&root)).unwrap();
        let got = load_config(&root);
        assert_eq!(got.key, "abcdef123456");
        assert!(got.peers.iter().any(|p| p == "172.16.2.150:17878"));
        assert!(config_path(&root).exists(), "恢复后必须把正式文件写回来");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_config_falls_back_to_backup() {
        let root = crate::testutil::temp_dir("sync-cfg-corrupt");
        let _ = load_config(&root);
        update_config(&root, |c| {
            c.key = "abcdef123456".into();
            c.peers = vec!["172.16.2.150:17878".into()];
        })
        .unwrap();
        update_config(&root, |c| c.port = DEFAULT_PORT).unwrap();
        fs::write(config_path(&root), "{ 这不是合法配置").unwrap();
        let got = load_config(&root);
        assert_eq!(got.key, "abcdef123456");
        assert!(got.peers.iter().any(|p| p == "172.16.2.150:17878"));
        let has_evidence = fs::read_dir(sync_dir(&root))
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("config.json.corrupt-")
                })
            })
            .unwrap_or(false);
        assert!(has_evidence, "坏配置要留证据，不能直接覆盖掉");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_config_updates_do_not_lose_peers() {
        let root = crate::testutil::temp_dir("sync-cfg-race");
        let _ = load_config(&root);
        let mut handles = Vec::new();
        for i in 0..12u32 {
            let r = root.clone();
            handles.push(std::thread::spawn(move || {
                update_config(&r, |c| {
                    c.peers.push(format!("10.0.0.{}:17878", i + 1));
                })
                .unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let got = load_config(&root);
        assert_eq!(
            got.peers.len(),
            12,
            "并发保存不能丢已配对的电脑：{:?}",
            got.peers
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_manifest_does_not_tombstone_existing_files() {
        let root = crate::testutil::temp_dir("sync-tomb");
        let rel = "photos/p/2026-12/b/x.jpg";
        let p = root.join("data").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"x").unwrap();
        // 先跑一次建索引
        let m = build_manifest(&root, true);
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].deleted_at, 0);
        // sync_photos=true 时不能把存在的文件误标成已删除（旧条件会短路）
        assert!(!load_tombs(&root).contains_key(rel), "存在的文件不该有墓碑");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_manifest_tombstones_missing_index_entry_and_prunes_stale() {
        let root = crate::testutil::temp_dir("sync-tomb-missing");
        let rel = "photos/p/2026-12/b/x.jpg";
        let p = root.join("data").join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"x").unwrap();
        // 索引里有一个已不存在的文件，外加一个存在的照片
        let mut idx = Index::new();
        idx.insert(
            "records/p/2026-12.json".into(),
            CacheEntry {
                size: 1,
                mtime: 1,
                hash: "h".into(),
            },
        );
        idx.insert(
            rel.into(),
            CacheEntry {
                size: 1,
                mtime: 1,
                hash: "h".into(),
            },
        );
        save_index(&root, &idx);
        // 给存在的照片塞一条旧墓碑，构建清单时应被清掉
        let mut tombs = BTreeMap::new();
        tombs.insert(
            rel.to_string(),
            Tomb {
                at: 1,
                by: "m".into(),
                note: "旧墓碑".into(),
            },
        );
        save_tombs(&root, &tombs);

        let _m = build_manifest(&root, true);
        let after = load_tombs(&root);
        assert!(
            after.contains_key("records/p/2026-12.json"),
            "缺失的文件要补墓碑"
        );
        assert!(!after.contains_key(rel), "回到磁盘的旧墓碑要清掉");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn load_tombs_falls_back_to_backup_when_main_is_missing() {
        let root = crate::testutil::temp_dir("sync-tomb-backup");
        let mut first = BTreeMap::new();
        first.insert(
            "a".to_string(),
            Tomb {
                at: 1,
                by: "m".into(),
                note: "x".into(),
            },
        );
        let mut second = first.clone();
        second.insert(
            "b".to_string(),
            Tomb {
                at: 2,
                by: "m".into(),
                note: "y".into(),
            },
        );
        save_tombs(&root, &first);
        save_tombs(&root, &second); // first 进 .bak
        fs::remove_file(tombs_path(&root)).unwrap();
        let got = load_tombs(&root);
        assert_eq!(got.len(), 1, "正式文件缺失时应从 .bak 恢复");
        assert!(got.contains_key("a"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hist_item_reads_old_records_without_peer() {
        // v1.4.6 之前的记录没有 peer 字段，必须按空字符串兼容，不能整行读不出来。
        let old: HistItem =
            serde_json::from_str(r#"{"ts":1,"kind":"更新","path":"a.json","note":"x"}"#).unwrap();
        assert_eq!(old.peer, "");
        let new: HistItem = serde_json::from_str(
            r#"{"ts":1,"kind":"更新","path":"a.json","note":"x","peer":"DESKTOP-1"}"#,
        )
        .unwrap();
        assert_eq!(new.peer, "DESKTOP-1");
    }

    #[test]
    fn split_peer_supports_ipv6_and_ipv4() {
        assert_eq!(
            split_peer("[2408:8207::1]:17878", 1).unwrap(),
            ("2408:8207::1".to_string(), 17878)
        );
        assert_eq!(
            split_peer("[2408:8207::1]", 17878).unwrap(),
            ("2408:8207::1".to_string(), 17878)
        );
        assert_eq!(
            split_peer("2408:8207::1", 17878).unwrap(),
            ("2408:8207::1".to_string(), 17878)
        );
        assert_eq!(
            split_peer("192.168.1.5:17879", 1).unwrap(),
            ("192.168.1.5".to_string(), 17879)
        );
        assert_eq!(
            split_peer("192.168.1.5", 17878).unwrap(),
            ("192.168.1.5".to_string(), 17878)
        );
        assert!(split_peer("  ", 1).is_err());
    }

    /// 2026-12-10 现场回归：用户把文本改短（删掉前半句），必须保留短版。
    ///
    /// 这里直接测 `merge_text`——`处理情况`、`整改建议` 等字段走的就是它。
    /// 旧规则是"谁长信谁"，短版永远赢不了，所以下面同时断言旧行为会失败。
    #[test]
    fn shortened_text_wins_when_timestamp_says_local_is_newer() {
        let long = "全楼消报未通电、二楼北走道西侧2309房间旁消火栓柜门被桌椅遮挡。";
        let short = "二楼北走道西侧2309房间旁消火栓柜门被桌椅遮挡。";

        // 本机较新：本机（l）已是短版，对端（r）还是旧长版 → 必须保留短版。
        let (got, changed) = merge_text(short, long, Some(false));
        assert_eq!(got, short, "本机改短的文本被旧长文本覆盖");
        assert!(changed);

        // 反方向：对端较新且对端是短版，本机仍留长版 → 取对端短版。
        let (got, _) = merge_text(long, short, Some(true));
        assert_eq!(got, short);

        // 对照：旧规则（谁长信谁）在同样输入下会选 long —— 证明本用例能抓住原 bug。
        let old_rule = if short.trim().contains(long.trim()) { short } else { long };
        assert_eq!(old_rule, long, "旧规则应当选更长的旧文本");
        assert_ne!(got, old_rule, "新逻辑必须与旧规则结果不同");
    }

    /// 对端确实更晚改过时，即使内容更短也以对端为准。
    #[test]
    fn newer_remote_shorter_text_is_accepted() {
        let local = "已经全部整改完毕，等待复查确认";
        let remote = "已整改";
        let (got, _) = merge_text(local, remote, Some(true));
        assert_eq!(got, remote);
    }

    /// 没有时间依据的旧数据：退回保守合并，两边内容都要保留，不能丢。
    #[test]
    fn legacy_text_without_timestamp_keeps_both() {
        let (got, changed) = merge_text("已通知物业", "等待配件", None);
        assert!(changed);
        assert!(got.contains("已通知物业"), "丢了本机内容：{got}");
        assert!(got.contains("等待配件"), "丢了对端内容：{got}");
    }

    fn entry(path: &str, hash: &str, mtime: u64, deleted: u64) -> Entry {
        Entry {
            path: path.into(),
            size: 1,
            mtime,
            hash: hash.into(),
            deleted_at: deleted,
        }
    }

    fn manifest(entries: Vec<Entry>) -> Manifest {
        Manifest {
            machine: "m".into(),
            name: "n".into(),
            version: "1".into(),
            entries,
            item_tombs: BTreeMap::new(),
            now: 0,
        }
    }

    #[test]
    fn delete_remote_wins_over_older_local_file() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "", 0, 200)]);
        let local = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "h", 100, 0)]);
        let actions = plan(&remote, &local, true);
        assert!(matches!(actions[0], Action::Delete(_)));
    }

    #[test]
    fn local_file_newer_than_remote_delete_is_kept() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "", 0, 100)]);
        let local = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "h", 200, 0)]);
        assert!(plan(&remote, &local, true).is_empty());
    }

    #[test]
    fn newer_remote_record_file_is_merged_by_item() {
        let remote = manifest(vec![entry("records/p/2026-12.json", "b", 200, 0)]);
        let local = manifest(vec![entry("records/p/2026-12.json", "a", 100, 0)]);
        // 记录文件不能整份覆盖：即使对方较新，也要按楼栋/字段合并。
        assert!(matches!(plan(&remote, &local, true)[0], Action::Merge(_)));
    }

    #[test]
    fn older_remote_record_file_is_still_merged() {
        let remote = manifest(vec![entry("records/p/2026-12.json", "a", 100, 0)]);
        let local = manifest(vec![entry("records/p/2026-12.json", "b", 200, 0)]);
        // 对方文件较旧也可能有本机没有的楼栋，仍需合并后取并集。
        assert!(matches!(plan(&remote, &local, true)[0], Action::Merge(_)));
    }

    #[test]
    fn photos_can_be_excluded() {
        let remote = manifest(vec![entry("photos/p/2026-12/b/x.jpg", "a", 200, 0)]);
        let local = manifest(vec![]);
        assert!(plan(&remote, &local, false).is_empty());
    }

    /// P0：从回收站恢复的文件比对方的删除墓碑新，不能再被删掉。
    #[test]
    fn restored_file_newer_than_remote_tombstone_is_kept() {
        let remote = manifest(vec![entry("ledger/p.json", "h", 100, 1000)]);
        let local = manifest(vec![entry("ledger/p.json", "h", 2000, 0)]);
        assert!(
            plan(&remote, &local, true).is_empty(),
            "恢复出来的文件比删除墓碑新，应保留"
        );
    }

    /// P0：本地留着旧墓碑、远端文件比墓碑新时，要拉回来（随后撤销墓碑）。
    #[test]
    fn newer_remote_file_overrides_stale_local_tombstone() {
        let remote = manifest(vec![entry("ledger/p.json", "h", 2000, 0)]);
        let local = manifest(vec![entry("ledger/p.json", "h", 100, 1000)]);
        let actions = plan(&remote, &local, true);
        assert!(
            matches!(actions.as_slice(), [Action::Pull(_)]),
            "{actions:?}"
        );
    }

    /// P0：同步删除前先把文件挪进 backups/sync_deleted，不直接永久删除。
    #[test]
    fn sync_delete_backs_up_before_removing() {
        let dir = crate::testutil::temp_dir("sync-deleted");
        let data = dir.join("data");
        fs::create_dir_all(data.join("ledger")).unwrap();
        fs::write(data.join("ledger/p.json"), b"{}").unwrap();

        assert!(backup_sync_deleted(&dir, Path::new("ledger/p.json")));
        assert!(!data.join("ledger/p.json").exists(), "原文件应已移走");
        let mut found = false;
        if let Ok(rd) = fs::read_dir(dir.join("backups").join("sync_deleted")) {
            for d in rd.flatten() {
                if d.path().join("ledger/p.json").is_file() {
                    found = true;
                }
            }
        }
        assert!(found, "备份目录里应有这份文件");
        let _ = fs::remove_dir_all(&dir);
    }

    /// QA-007：关闭照片同步时，photos/ 和 tenant_photos/ 根目录下的文件也要排除。
    #[test]
    fn photo_toggle_excludes_root_level_photos() {
        let dir = crate::testutil::temp_dir("sync-walk-photos");
        let data = dir.join("data");
        fs::create_dir_all(data.join("photos/p/2026-12/b")).unwrap();
        fs::create_dir_all(data.join("tenant_photos/p/2026-12")).unwrap();
        fs::create_dir_all(data.join("ledger")).unwrap();
        fs::write(data.join("photos/root.jpg"), b"x").unwrap();
        fs::write(data.join("photos/p/2026-12/b/x.jpg"), b"x").unwrap();
        fs::write(data.join("tenant_photos/root2.jpg"), b"x").unwrap();
        fs::write(data.join("tenant_photos/p/2026-12/y.jpg"), b"x").unwrap();
        fs::write(data.join("ledger/p.json"), b"{}").unwrap();

        let mut off = Vec::new();
        walk(&data, &data, &mut off, false);
        let off_paths: Vec<&str> = off.iter().map(|x| x.0.as_str()).collect();
        assert!(off_paths.contains(&"ledger/p.json"));
        assert!(
            off_paths
                .iter()
                .all(|p| !p.starts_with("photos/") && !p.starts_with("tenant_photos/")),
            "关闭照片同步后仍有照片漏网：{off_paths:?}"
        );

        let mut on = Vec::new();
        walk(&data, &data, &mut on, true);
        assert!(on.iter().any(|x| x.0 == "photos/root.jpg"));
        assert!(on.iter().any(|x| x.0 == "tenant_photos/root2.jpg"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_package_is_never_synced() {
        // 升级包只属于本机：两边同时下载会在每次同步时互相覆盖、反复冲突。
        assert!(is_local_only_name("update-1.3.0.zip"));
        assert!(is_local_only_name("update-1.2.1.zip"));
        // 正常业务文件不受影响。
        assert!(!is_local_only_name("records.json"));
        assert!(!is_local_only_name("update-notes.txt"));
    }

    #[test]
    fn path_traversal_is_rejected() {
        assert!(safe_rel("../x").is_none());
        assert!(safe_rel("C:/x").is_none());
        assert!(safe_rel("photos/../../x").is_none());
        assert!(safe_rel("photos/p/x.jpg").is_some());
    }

    #[test]
    fn merge_different_buildings_keeps_both() {
        let l = json!({"1号楼": {"日期": "2026-12-01", "系统": [], "照片": []}});
        let r = json!({"2号楼": {"日期": "2026-12-02", "系统": [], "照片": []}});
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            None,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert!(m.get("1号楼").is_some());
        assert!(m.get("2号楼").is_some());
        assert_eq!(c, 0);
    }

    #[test]
    fn merge_same_building_different_fields() {
        let l = json!({"1号楼": {"日期": "2026-12-01", "处理情况": "已处理", "系统": []}});
        let r = json!({"1号楼": {"日期": "2026-12-03", "处理情况": "", "系统": []}});
        let (m, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            None,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["1号楼"]["日期"], "2026-12-03");
        assert_eq!(m["1号楼"]["处理情况"], "已处理");
    }

    #[test]
    fn merge_same_field_keeps_both_texts() {
        let l = json!({"1号楼": {"处理情况": "已更换灭火器"}});
        let r = json!({"1号楼": {"处理情况": "已补装安全出口标识"}});
        let (m, c, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            None,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        let text = m["1号楼"]["处理情况"].as_str().unwrap();
        assert!(text.contains("灭火器"));
        assert!(text.contains("安全出口"));
        assert!(c > 0);
    }

    #[test]
    fn merge_abnormal_state_beats_normal() {
        let l = json!({"1号楼": {"系统": [{"名称": "消火栓系统", "异常": [], "状态": "正常"}]}});
        let r = json!({"1号楼": {"系统": [{"名称": "消火栓系统", "异常": [{"id": "a1", "描述": "漏水"}], "状态": "部分异常"}]}});
        let (m, _, _) = merge_map_file(
            "records/p/2026-12.json",
            &l,
            &r,
            None,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        assert_eq!(m["1号楼"]["系统"][0]["状态"], "部分异常");
        assert_eq!(m["1号楼"]["系统"][0]["异常"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn merge_tenant_deleted_item_does_not_come_back() {
        let file = "tenant_records/p/2026-12.json";
        let l = json!({});
        let r = json!({"平价超市": {"状态": "正常"}});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "平价超市"),
            ItemTomb {
                at: 300,
                by: "x".into(),
                note: String::new(),
            },
        );
        // 对方文件比删除时间旧：真删除，不能带回
        let (m, _, _) = merge_map_file(file, &l, &r, None, true, &t, 100, 200);
        assert!(m.get("平价超市").is_none());
        // 对方在删除之后又改过这一项：保留对方的修改
        let (m2, _, _) = merge_map_file(file, &l, &r, None, true, &t, 100, 400);
        assert!(m2.get("平价超市").is_some());
    }

    #[test]
    fn merge_tenant_problem_ids_stay_aligned() {
        let l = json!({"问题项": ["灭火器过期"], "问题项ID": ["idA"], "照片": []});
        let r = json!({"问题项": ["安全出口堵塞"], "问题项ID": ["idB"], "照片": []});
        let (m, _, _) = merge_map_file(
            "tenant_records/p/2026-12.json",
            &json!({"超市": l}),
            &json!({"超市": r}),
            None,
            true,
            &ItemTombs::new(),
            100,
            200,
        );
        let rec = &m["超市"];
        let ps = rec["问题项"].as_array().unwrap();
        let ids = rec["问题项ID"].as_array().unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().any(|x| x == "idA"));
        assert!(ids.iter().any(|x| x == "idB"));
    }

    #[test]
    fn merge_local_only_item_removed_by_remote_tomb() {
        // A 删了 2 号楼，B 只改了同文件的 1 号楼。B 的文件整体更新，
        // 但 2 号楼这一条自己的时间还是旧的，必须按条目墓碑删掉。
        let file = "records/p/2026-12.json";
        let l = json!({
            "1号楼": {"_同步时间": 100},
            "2号楼": {"_同步时间": 100},
        });
        let r = json!({"1号楼": {"_同步时间": 200}});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "2号楼"),
            ItemTomb {
                at: 300,
                by: "a".into(),
                note: String::new(),
            },
        );
        let (m, _, _) = merge_map_file(file, &l, &r, None, true, &t, 250, 200);
        assert!(m.get("1号楼").is_some());
        assert!(m.get("2号楼").is_none());
    }

    #[test]
    fn merge_ledger_fields_from_both_sides() {
        let file = "ledger/p.json";
        let l = json!({"版本": 1, "记录": [
            {"id": "a", "销号日期": "2026-12-01", "维修人员": "", "备注": ""}
        ]});
        let r = json!({"版本": 1, "记录": [
            {"id": "a", "销号日期": "", "维修人员": "张三", "备注": "已整改"},
            {"id": "b", "销号日期": ""}
        ]});
        let (m, _, _) = merge_doc_file(file, &l, &r, None, true, &ItemTombs::new(), 100, 200);
        let rows = m["记录"].as_array().unwrap();
        let a = rows.iter().find(|x| x["id"] == "a").unwrap();
        assert_eq!(a["销号日期"], "2026-12-01");
        assert_eq!(a["维修人员"], "张三");
        assert_eq!(a["备注"], "已整改");
        assert!(rows.iter().any(|x| x["id"] == "b"));
    }

    #[test]
    fn merge_ledger_deleted_entry_does_not_come_back() {
        let file = "ledger/p.json";
        let l = json!({"记录": []});
        let r = json!({"记录": [{"id": "a", "_同步时间": 100}]});
        let mut t = ItemTombs::new();
        t.insert(
            item_key(file, "a"),
            ItemTomb {
                at: 300,
                by: "x".into(),
                note: String::new(),
            },
        );
        let (m, _, _) = merge_doc_file(file, &l, &r, None, true, &t, 250, 200);
        assert!(m["记录"].as_array().unwrap().is_empty());
    }

    #[test]
    fn ledger_id_collision_keeps_two_hazards() {
        // 两台电脑各自新建了不同楼层的隐患，id 恰好相同：
        // 必须保留两条，绝不能拼成「4F…；5F…」一条。
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "lg_same", "创建时间": "20261204_084202",
            "楼宇名称": "活动中心", "楼层": "4F", "问题描述": "4F东南角应急灯脱落"
        }]});
        let r = json!({"记录": [{
            "id": "lg_same", "创建时间": "20261204_084203",
            "楼宇名称": "活动中心", "楼层": "5F", "问题描述": "5F东南角应急灯脱落"
        }]});
        let (m, c, items) = merge_ledger_file(file, &l, &r, None, true, &ItemTombs::new(), 100, 200);
        let rows = m["记录"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|x| !x["问题描述"].as_str().unwrap().contains('；')));
        assert_eq!(c, 1);
        assert!(items.iter().any(|s| s.contains("保留两条")));
    }

    #[test]
    fn ledger_description_change_takes_newer_not_concat() {
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000", "_同步时间": 100,
            "问题描述": "4F东南角应急灯脱落", "销号日期": ""
        }]});
        let r = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000", "_同步时间": 200,
            "问题描述": "5F东南角应急灯脱落", "销号日期": "2026-12-02"
        }]});
        let (m, c, _) = merge_ledger_file(file, &l, &r, None, true, &ItemTombs::new(), 100, 200);
        let rows = m["记录"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["问题描述"], "5F东南角应急灯脱落");
        assert_eq!(rows[0]["销号日期"], "2026-12-02");
        assert_eq!(c, 1);
    }

    #[test]
    fn ledger_item_ts_does_not_count_as_conflict() {
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "_同步时间": 100
        }]});
        let r = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "_同步时间": 200
        }]});
        let (m, c, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 100, 200);
        assert_eq!(c, 0);
        assert_eq!(m["记录"][0]["_同步时间"], 200);
    }

    #[test]
    fn ledger_local_edit_wins_over_stale_peer_copy() {
        // A 改了备注 v2，本机记下“备注在 200 秒改过”；B 还是旧值 v1，没有该字段时间。
        // 必须取 A 的 v2，不能拼成「v2；v1」越积越长。
        let file = "ledger/p.json";
        for remote_newer in [false, true] {
            let l = json!({"记录": [{
                "id": "a", "创建时间": "20261201_100000",
                "问题描述": "灭火器过期", "备注": "v2", "_同步时间": 200,
                                    "_字段时间": {"备注": 200}
            }]});
            let r = json!({"记录": [{
                "id": "a", "创建时间": "20261201_100000",
                "问题描述": "灭火器过期", "备注": "v1", "_同步时间": 100
            }]});
            let (m, c, _) =
                merge_ledger_file(file, &l, &r, None, remote_newer, &ItemTombs::new(), 200, 100);
            assert_eq!(m["记录"][0]["备注"], "v2", "remote_newer={remote_newer}");
            assert_eq!(c, 0, "只有一边改过，不算冲突");
            assert_eq!(m["记录"][0][FIELD_TS]["备注"], 200);
        }
        // 反过来：远端是新值，本地是旧副本。
        let l = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000",
            "问题描述": "灭火器过期", "备注": "v1", "_同步时间": 100
        }]});
        let r = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000",
            "问题描述": "灭火器过期", "备注": "v2", "_同步时间": 200,
            "_字段时间": {"备注": 200}
        }]});
        let (m, _, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 100, 200);
        assert_eq!(m["记录"][0]["备注"], "v2");
    }

    #[test]
    fn ledger_clearing_a_field_sticks() {
        // 清空备注也是一次修改：较晚的一方为空，就保持为空，不能把旧值还原。
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "", "_同步时间": 300,
            "_字段时间": {"备注": 300}
        }]});
        let r = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "旧备注", "_同步时间": 100,
            "_字段时间": {"备注": 100}
        }]});
        let (m, _, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 300, 100);
        assert_eq!(m["记录"][0]["备注"], "");
    }

    #[test]
    fn ledger_different_fields_edited_on_both_sides_are_kept() {
        // A 只改备注、B 只改销号日期：两个字段各自取改过的一方，都保留。
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "新备注",
            "销号日期": "", "_同步时间": 200,
            "_字段时间": {"备注": 200}
        }]});
        let r = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "旧备注",
            "销号日期": "2026-12-02", "_同步时间": 300,
            "_字段时间": {"销号日期": 300}
        }]});
        let (m, c, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 200, 300);
        assert_eq!(m["记录"][0]["备注"], "新备注");
        assert_eq!(m["记录"][0]["销号日期"], "2026-12-02");
        assert_eq!(c, 0, "改的是不同字段，不算冲突");
    }

    #[test]
    fn ledger_both_edited_same_field_takes_later() {
        // 两端都改了备注：取保存时间较晚的一次（v3），不再拼接。
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000",
            "问题描述": "灭火器过期", "备注": "v2", "_同步时间": 200,
            "_字段时间": {"备注": 200}
        }]});
        let r = json!({"记录": [{
            "id": "a", "创建时间": "20261201_100000",
            "问题描述": "灭火器过期", "备注": "v3", "_同步时间": 300,
            "_字段时间": {"备注": 300}
        }]});
        let (m, c, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 200, 300);
        assert_eq!(m["记录"][0]["备注"], "v3");
        assert_eq!(c, 1, "两边都改了同一字段，记一次冲突");
    }

    #[test]
    fn ledger_field_times_are_stable_across_directions() {
        // 两端各自合并出来的字段时间必须一致，否则下一轮会来回写。
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "v2", "_同步时间": 200,
            "_字段时间": {"备注": 200}
        }]});
        let r = json!({"记录": [{
            "id": "a", "问题描述": "灭火器过期", "备注": "v1", "_同步时间": 100
        }]});
        let (a, _, _) = merge_ledger_file(file, &l, &r, None, false, &ItemTombs::new(), 200, 100);
        let (b, _, _) = merge_ledger_file(file, &r, &l, None, true, &ItemTombs::new(), 100, 200);
        assert_eq!(a["记录"][0][FIELD_TS], b["记录"][0][FIELD_TS]);
        assert_eq!(a["记录"][0]["备注"], b["记录"][0]["备注"]);
    }

    #[test]
    fn json_equality_ignores_array_order() {
        let a = json!({"记录": [{"id": "a"}, {"id": "b"}], "版本": 1});
        let b = json!({"版本": 1, "记录": [{"id": "b"}, {"id": "a"}]});
        assert_eq!(a, a);
        assert!(same_json_ignoring_order(&a, &b));
        let c = json!({"版本": 1, "记录": [{"id": "b"}, {"id": "c"}]});
        assert!(!same_json_ignoring_order(&a, &c));
    }

    #[test]
    fn ledger_order_only_difference_is_semantically_stable() {
        let file = "ledger/p.json";
        let l = json!({"版本": 1, "记录": [
            {"id": "a", "问题描述": "A", "_同步时间": 100},
            {"id": "b", "问题描述": "B", "_同步时间": 101}
        ]});
        let r = json!({"版本": 1, "记录": [
            {"id": "b", "问题描述": "B", "_同步时间": 101},
            {"id": "a", "问题描述": "A", "_同步时间": 100}
        ]});
        assert!(same_json_ignoring_order(&l, &r));
        let (m1, c1, _) = merge_ledger_file(file, &l, &r, None, true, &ItemTombs::new(), 100, 101);
        let (m2, c2, _) = merge_ledger_file(file, &r, &l, None, true, &ItemTombs::new(), 101, 100);
        assert_eq!(c1, 0);
        assert_eq!(c2, 0);
        // 两边合并结果不再产生新的业务差异，下一轮会按机器 id 对齐字节。
        assert!(same_json_ignoring_order(&m1, &m2));
    }

    #[test]
    fn ledger_id_collision_extra_does_not_multiply() {
        let file = "ledger/p.json";
        let l = json!({"记录": [{
            "id": "same", "创建时间": "20261201_100000", "_同步时间": 100,
            "问题描述": "4F 应急灯脱落"
        }]});
        let r = json!({"记录": [{
            "id": "same", "创建时间": "20261202_090000", "_同步时间": 200,
            "问题描述": "5F 应急灯脱落"
        }]});
        let (m1, _, _) = merge_ledger_file(file, &l, &r, None, true, &ItemTombs::new(), 100, 200);
        assert_eq!(m1["记录"].as_array().unwrap().len(), 2);
        // 再合一次同一份数据，不能每轮又 push 一条同名副本。
        let (m2, _, _) = merge_ledger_file(file, &m1, &r, None, true, &ItemTombs::new(), 100, 200);
        assert_eq!(m2["记录"].as_array().unwrap().len(), 2);
    }
}
