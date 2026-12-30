//! 存储层：SQLite（WAL）。
//!
//! 当前承接台账的人工字段；后续实体、操作日志、同步游标都在这一个库里扩表。
//! 单写连接、显式 SQL、迁移用 `user_version` 严格递增。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use itm_core::op::{Hash32, Stamp, ZERO_HASH};
use sha2::Digest;
use itm_core::{Clock, Deps, DeviceId, Entity, EntityKind, FieldState, Hlc, Id128, Op, Value};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// 操作签名器：由上层（itm-sync）提供 Ed25519 实现，store 不持有私钥类型。
pub trait OpSigner: Send {
    fn device(&self) -> DeviceId;
    fn sign(&self, bytes: &[u8]) -> [u8; 64];
    /// 本机 Ed25519 公钥（用于向其他设备声明，以便验证转发的本机操作）。
    fn ed25519_public(&self) -> [u8; 32];
}

/// 已配对设备（公钥固定，换钥必须重新配对）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerRow {
    pub device: [u8; 16],
    pub ed25519_pub: [u8; 32],
    pub x25519_pub: [u8; 32],
    pub name: String,
    pub paired_at: i64,
    pub last_seen_at: Option<i64>,
    pub last_seq: u64,
}

/// 某设备操作链的连续头部。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogHead {
    pub device: DeviceId,
    pub seq: u64,
    pub hash: Hash32,
}

pub const SCHEMA_VERSION: i64 = 22;

/// 单条本地写入操作日志（`op_log.record`）的最大字节数（约 1.8 MB）。
/// 必须严格小于 `itm-sync` 单帧最大负载 `frame::MAX_PAYLOAD`（2 MiB 减 14 字节帧头与 16 字节 AEAD tag，
/// 约 2.097 MB），保证任何合法落库的本地 Op 都能单条装进一帧经 `itm-sync` 发送，不会卡死同步队列。
pub const MAX_OP_RECORD_BYTES: usize = 1_800_000;

/// 字段级冲突收件箱条目（由 op_log 重建，本地派生，不参与同步）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRow {
    pub entity_id: String,
    pub entity_key: String,
    pub kind: String,
    pub field: String,
    pub winner_value: String,
    pub winner_device: String,
    pub winner_seq: u64,
    pub winner_ms: u64,
    pub loser_value: String,
    pub loser_device: String,
    pub loser_seq: u64,
    pub loser_ms: u64,
}

fn encode_value(v: &Value) -> (i64, String) {
    match v {
        Value::Null => (0, String::new()),
        Value::Bool(b) => (1, if *b { "1".to_string() } else { "0".to_string() }),
        Value::Int(i) => (2, i.to_string()),
        Value::Text(s) => (3, s.clone()),
    }
}

fn decode_value(tag: i64, text: &str) -> Value {
    match tag {
        0 => Value::Null,
        1 => Value::Bool(text == "1"),
        2 => Value::Int(text.parse().unwrap_or(0)),
        3 => Value::Text(text.to_string()),
        _ => Value::Null,
    }
}

fn display_value(tag: i64, text: &str) -> String {
    match decode_value(tag, text) {
        Value::Null => "（空）".to_string(),
        Value::Bool(b) => if b { "是" } else { "否" }.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Text(s) => s,
    }
}

fn causally_after(a: &Stamp, a_deps: &Deps, b: &Stamp) -> bool {
    if a.device == b.device {
        a.seq > b.seq
    } else {
        a_deps.knows(&b.device, b.seq)
    }
}

fn entity_key_from_fields(kind: EntityKind, get: &dyn Fn(&str) -> String) -> String {
    match kind {
        EntityKind::LedgerOverride => get("source_key"),
        EntityKind::LedgerManual
        | EntityKind::Inspection
        | EntityKind::TenantVisit
        | EntityKind::Finding
        | EntityKind::TenantIssue => get("id"),
        EntityKind::Project => {
            let id = get("id");
            if id.is_empty() { get("project_key") } else { id }
        }
        EntityKind::Building | EntityKind::Tenant => {
            let id = get("id");
            if !id.is_empty() {
                id
            } else {
                format!("{}|{}", get("project_id"), get("name"))
            }
        }
        EntityKind::InspectionSystem => get("inspection_id"),
        EntityKind::System | EntityKind::Person => get("id"),
        EntityKind::PhotoTombstone => {
            let path = get("path");
            let hash = get("hash");
            if path.is_empty() {
                hash
            } else {
                format!("{path}|{hash}")
            }
        }
        EntityKind::Library => get("kind"),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantVisitEntry {
    pub id: String,
    pub project: String,
    pub tenant: String,
    pub month: String,
    pub date: String,
    pub status: String,
    pub advice: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectionEntry {
    pub id: String,
    pub project: String,
    pub building: String,
    pub month: String,
    pub date: String,
    pub handling: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManualLedger {
    pub id: String,
    pub project: String,
    pub building: String,
    pub month: String,
    pub system: String,
    pub desc: String,
    pub found_date: String,
}

#[derive(Clone, Debug)]
pub struct FindingSave {
    pub id: String,
    pub system: String,
    pub desc: String,
    pub deleted: bool,
    /// true 表示覆盖导入基线的异常项（编辑或删除），false 表示新增。
    pub overlay: bool,
}

#[derive(Clone, Debug)]
pub struct IssueSave {
    pub id: String,
    pub desc: String,
    pub deleted: bool,
    pub overlay: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LedgerEdit {
    pub remark: String,
    pub repairer: String,
    pub close_date: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectEditRow {
    pub key: String,
    pub legacy_key: String,
    pub name: String,
    pub maint_unit: String,
    pub maint_people: String,
    pub tech_lead: String,
    pub staff: String,
    pub ignored_months: String,
    pub ignored_tenants: String,
    pub deleted: bool,
    /// 承租单位自定义排序：单位 UUID，换行分隔；空 = 名称自然序。
    pub tenant_order: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildingEntity {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub systems: String,
    pub deleted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantEntity {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub deleted: bool,
}

/// 带稳定引用 ID 的巡检新增记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InspectionRecord {
    pub entry: InspectionEntry,
    pub project_id: String,
    pub building_id: String,
}

/// 带稳定引用 ID 的走访新增记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantVisitRecord {
    pub entry: TenantVisitEntry,
    pub project_id: String,
    pub tenant_id: String,
}

/// 带项目稳定 ID 的手工台账记录。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManualLedgerRecord {
    pub entry: ManualLedger,
    pub project_id: String,
}

pub struct Store {
    conn: Connection,
    path: std::path::PathBuf,
    signer: Option<Box<dyn OpSigner>>,
    clock: Clock,
    device: DeviceId,
}

/// SQLite/Rusqlite 错误统一中文化，界面只看到可理解的中文提示。
pub fn db_err(e: rusqlite::Error) -> String {
    use rusqlite::ffi::ErrorCode as C;
    use rusqlite::Error as E;
    match e {
        E::SqliteFailure(err, _) => match err.code {
            C::DatabaseBusy | C::DatabaseLocked => "数据库被占用，请稍后重试".to_string(),
            C::ReadOnly => "数据库文件是只读的，无法写入".to_string(),
            C::DiskFull => "磁盘空间不足，无法保存数据".to_string(),
            C::DatabaseCorrupt => "数据库文件已损坏，请从备份恢复".to_string(),
            C::NotFound => "找不到对应的数据记录".to_string(),
            C::CannotOpen => "无法打开数据库文件".to_string(),
            C::PermissionDenied => "没有权限访问数据库文件".to_string(),
            C::ConstraintViolation => "数据不符合约束（重复记录或缺少必填项）".to_string(),
            C::SystemIoFailure => "数据库磁盘读写出错，请检查磁盘状态".to_string(),
            C::OutOfMemory => "内存不足，数据库操作失败".to_string(),
            C::TooBig => "数据过大，超出数据库限制".to_string(),
            C::TypeMismatch => "数据类型不匹配".to_string(),
            C::SchemaChanged => "数据库结构已变化，请重启程序".to_string(),
            C::OperationInterrupted => "操作已被中断".to_string(),
            C::OperationAborted => "操作已中止".to_string(),
            _ => "数据库操作失败，请稍后重试".to_string(),
        },
        E::QueryReturnedNoRows => "没有找到对应记录".to_string(),
        E::InvalidQuery => "数据库操作语句无效".to_string(),
        E::InvalidColumnIndex(_) | E::InvalidColumnName(_) => "数据库字段不存在".to_string(),
        E::InvalidColumnType(..)
        | E::FromSqlConversionFailure(..)
        | E::IntegralValueOutOfRange(..)
        | E::Utf8Error(_) => "读取到的数据格式不正确".to_string(),
        E::ExecuteReturnedResults => "数据库语句执行结果不符合预期".to_string(),
        E::MultipleStatement => "数据库语句包含多条命令".to_string(),
        E::InvalidParameterCount(..) => "数据库参数数量不匹配".to_string(),
        E::InvalidParameterName(_) => "数据库参数名无效".to_string(),
        E::NulError(_) => "数据包含非法空字符".to_string(),
        E::InvalidPath(_) => "数据库路径非法".to_string(),
        E::SqliteSingleThreadedMode => "数据库连接模式不支持并发".to_string(),
        _ => "数据库操作失败，请稍后重试".to_string(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 生成新的 UUIDv7 形状实体 ID（时间前缀 + 进程/随机尾部），用于新建项目/楼栋/单位。
pub fn new_entity_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ms = now_ms();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(ms);
    hasher.write_u64(seq);
    hasher.write_u32(std::process::id());
    let a = hasher.finish();
    let mut sha = sha2::Sha256::new();
    sha.update(a.to_le_bytes());
    sha.update(ms.to_le_bytes());
    sha.update(seq.to_le_bytes());
    sha.update(std::process::id().to_le_bytes());
    let digest = sha.finalize();
    let mut rand = [0u8; 10];
    rand.copy_from_slice(&digest[..10]);
    Id128::v7(ms, rand).to_hex()
}

/// 旧项目键（文件名 stem 或旧版本地项目 key）到稳定项目 UUID 的确定性映射。
pub fn canonical_project_id(project_ref: &str) -> String {
    if Id128::from_hex(project_ref).is_ok() {
        project_ref.to_string()
    } else {
        Id128::derive("project", &[project_ref]).to_hex()
    }
}

/// 旧库迁移：楼栋/单位的稳定 UUID 与导入器用「项目旧键 + 名称」派生的基线实体 ID 一致。
pub fn legacy_building_id(project_legacy_key: &str, name: &str) -> String {
    Id128::derive("building", &[project_legacy_key, name]).to_hex()
}

pub fn legacy_tenant_id(project_legacy_key: &str, name: &str) -> String {
    Id128::derive("tenant", &[project_legacy_key, name]).to_hex()
}

fn is_uuid_text(text: &str) -> bool {
    Id128::from_hex(text).is_ok()
}

fn has_table_column(
    tx: &rusqlite::Transaction,
    table: &str,
    column: &str,
) -> Result<bool, String> {
    let mut stmt = tx
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(db_err)?;
    let mut rows = stmt.query([]).map_err(db_err)?;
    while let Some(row) = rows.next().map_err(db_err)? {
        let name: String = row.get(1).map_err(db_err)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}
fn canonical_project_ref(raw: &str) -> String {
    if raw.is_empty() {
        String::new()
    } else if is_uuid_text(raw) {
        raw.to_string()
    } else {
        Id128::derive("project", &[raw]).to_hex()
    }
}

fn project_entity_ref(raw: &str) -> (Id128, String, String) {
    if is_uuid_text(raw) {
        let entity = Id128::from_hex(raw).unwrap_or(Id128::ZERO);
        (entity, raw.to_string(), String::new())
    } else {
        let id = Id128::derive("project", &[raw]);
        (id, id.to_hex(), raw.to_string())
    }
}

/// 把可能是旧项目 key 或稳定 UUID 的引用归一成稳定项目 UUID。
fn resolve_project_ref(tx: &Transaction<'_>, raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if let Ok(Some(id)) = tx
        .query_row(
            "SELECT id FROM project_entity WHERE id = ?1 OR legacy_key = ?1 LIMIT 1",
            params![raw],
            |row| row.get::<_, String>(0),
        )
        .optional()
    {
        return id;
    }
    if is_uuid_text(raw) {
        return raw.to_string();
    }
    Id128::derive("project", &[raw]).to_hex()
}

/// 楼栋/单位的稳定 UUID 由「项目旧键 + 名称」派生：项目引用可能已被归一成 UUID，
/// 这里还原出项目旧键，保证旧操作、旧表迁移与导入器算出的实体 ID 完全一致。
fn project_legacy_key(tx: &Transaction<'_>, raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if let Ok(Some((id, legacy))) = tx
        .query_row(
            "SELECT id, legacy_key FROM project_entity WHERE id = ?1 OR legacy_key = ?1 LIMIT 1",
            params![raw],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
    {
        if !legacy.is_empty() {
            return legacy;
        }
        return id;
    }
    raw.to_string()
}

/// 旧楼栋/单位操作没有 `id` 字段：按「旧项目键 + 名称」算稳定实体 ID，并登记旧操作实体别名。
fn resolve_entity_target(
    tx: &Transaction<'_>,
    entity: Id128,
    kind: EntityKind,
    fields: &BTreeMap<String, Value>,
) -> Result<Id128, String> {
    let text = |key: &str| -> String {
        fields
            .get(key)
            .and_then(|v| v.as_text())
            .unwrap_or("")
            .to_string()
    };
    match kind {
        EntityKind::Project => {
            let id = text("id");
            if is_uuid_text(&id) {
                Ok(Id128::from_hex(&id).map_err(|e| e.to_string())?)
            } else {
                let key = text("project_key");
                if key.is_empty() {
                    Ok(entity)
                } else if is_uuid_text(&key) {
                    Ok(Id128::from_hex(&key).map_err(|e| e.to_string())?)
                } else {
                    Ok(Id128::derive("project", &[&key]))
                }
            }
        }
        EntityKind::Building | EntityKind::Tenant => {
            let id = text("id");
            if is_uuid_text(&id) {
                let target = Id128::from_hex(&id).map_err(|e| e.to_string())?;
                if target != entity {
                    tx.execute(
                        "INSERT OR REPLACE INTO entity_alias(legacy_id, canonical_id, kind) VALUES(?1,?2,?3)",
                        params![entity.to_hex(), target.to_hex(), kind.tag()],
                    )
                    .map_err(db_err)?;
                }
                return Ok(target);
            }
            if let Ok(Some(canonical)) = tx
                .query_row(
                    "SELECT canonical_id FROM entity_alias WHERE legacy_id = ?1 AND kind = ?2",
                    params![entity.to_hex(), kind.tag()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            {
                if let Ok(id) = Id128::from_hex(&canonical) {
                    return Ok(id);
                }
            }
            let project_raw = text("project_id");
            let name = text("name");
            if project_raw.is_empty() || name.is_empty() {
                return Ok(entity);
            }
            let legacy = project_legacy_key(tx, &project_raw);
            let target = Id128::derive(kind.tag(), &[&legacy, &name]);
            if target != entity {
                tx.execute(
                    "INSERT OR REPLACE INTO entity_alias(legacy_id, canonical_id, kind) VALUES(?1,?2,?3)",
                    params![entity.to_hex(), target.to_hex(), kind.tag()],
                )
                .map_err(db_err)?;
            }
            Ok(target)
        }
        _ => Ok(entity),
    }
}

fn heads_on(conn: &Connection) -> Result<Vec<LogHead>, String> {
    // 快路径：SQL 覆盖索引分组取每个设备的 COUNT 与 MAX(seq)（不逐行拉 op_hash 回 Rust），
    // 若无空洞（COUNT == MAX(seq)）只需对每台设备做一次主键点查拿最新一行。
    // 旧实现每次写一条 op 都把全表 2 万+ 行 op_log 的 hex/哈希逐个拉进 Rust 分配解码（单次 ~100ms），
    // 改为聚合后正常只有几台设备几行结果（<1ms）；一旦发现某设备序号有空洞（COUNT != MAX），回退原精确逐行算法。
    {
        let mut agg_stmt = conn
            .prepare("SELECT device_id, COUNT(*), MAX(seq) FROM op_log GROUP BY device_id")
            .map_err(db_err)?;
        let agg_rows = agg_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(db_err)?;
        let mut aggs: Vec<(String, i64, i64)> = Vec::new();
        for r in agg_rows {
            aggs.push(r.map_err(db_err)?);
        }
        if aggs.iter().all(|(_, cnt, max_seq)| *cnt > 0 && cnt == max_seq) {
            let mut out = Vec::with_capacity(aggs.len());
            for (dev_hex, _, max_seq) in aggs {
                let device = DeviceId::from_hex(&dev_hex).map_err(|e| e.to_string())?;
                let (seq, op_hash): (i64, Vec<u8>) = conn
                    .query_row(
                        "SELECT seq, op_hash FROM op_log WHERE device_id = ?1 AND seq = ?2",
                        params![dev_hex, max_seq],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(db_err)?;
                let hash: Hash32 = op_hash.try_into().map_err(|_| "哈希长度错误".to_string())?;
                out.push(LogHead {
                    device,
                    seq: seq.max(0) as u64,
                    hash,
                });
            }
            // 与原实现输出顺序保持一致（按 device_id 字符串排序），避免任何顺序敏感差异。
            out.sort_by_key(|h| h.device.to_hex());
            return Ok(out);
        }
    }

    let mut stmt = conn
        .prepare("SELECT device_id, seq, op_hash FROM op_log ORDER BY device_id, seq")
        .map_err(db_err)?;
    let mut rows = stmt.query([]).map_err(db_err)?;
    let mut out = Vec::new();
    let mut cur: Option<DeviceId> = None;
    let mut expected = 1u64;
    let mut last_hash = ZERO_HASH;
    while let Some(row) = rows.next().map_err(db_err)? {
        let hex: String = row.get(0).map_err(db_err)?;
        let device = DeviceId::from_hex(&hex).map_err(|e| e.to_string())?;
        let seq: i64 = row.get(1).map_err(db_err)?;
        let hash: Vec<u8> = row.get(2).map_err(db_err)?;
        let hash: Hash32 = hash.try_into().map_err(|_| "哈希长度错误".to_string())?;
        if cur != Some(device) {
            if let Some(d) = cur {
                out.push(LogHead {
                    device: d,
                    seq: expected - 1,
                    hash: last_hash,
                });
            }
            cur = Some(device);
            expected = 1;
            last_hash = ZERO_HASH;
        }
        if seq as u64 == expected {
            last_hash = hash;
            if let Some(next) = expected.checked_add(1) {
                expected = next;
            }
        }
    }
    if let Some(d) = cur {
        out.push(LogHead {
            device: d,
            seq: expected - 1,
            hash: last_hash,
        });
    }
    Ok(out)
}

/// 只扫描单个设备的操作链头部（走主键 `(device_id, seq)` 索引，不扫其他设备）。
fn head_for_device(conn: &Connection, device: DeviceId) -> Result<Option<LogHead>, String> {
    let mut stmt = conn
        .prepare("SELECT seq, op_hash FROM op_log WHERE device_id = ?1 ORDER BY seq")
        .map_err(db_err)?;
    let mut rows = stmt
        .query(params![device.to_hex()])
        .map_err(db_err)?;
    let mut expected = 1u64;
    let mut last_seq = 0u64;
    let mut last_hash = ZERO_HASH;
    while let Some(row) = rows.next().map_err(db_err)? {
        let seq: i64 = row.get(0).map_err(db_err)?;
        let hash: Vec<u8> = row.get(1).map_err(db_err)?;
        let hash: Hash32 = hash.try_into().map_err(|_| "哈希长度错误".to_string())?;
        if seq as u64 == expected {
            last_seq = expected;
            last_hash = hash;
            match expected.checked_add(1) {
                Some(next) => expected = next,
                None => break,
            }
        }
    }
    if last_seq == 0 {
        Ok(None)
    } else {
        Ok(Some(LogHead {
            device,
            seq: last_seq,
            hash: last_hash,
        }))
    }
}

fn write_op_in_tx(
    tx: &Transaction,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    kind: EntityKind,
    entity_key: &str,
    fields: BTreeMap<String, Value>,
) -> Result<(), String> {
    let entity = Id128::derive(kind.tag(), &[entity_key]);
    write_op_in_tx_entity(tx, signer, clock, device, kind, entity, fields)
}

fn write_op_in_tx_entity(
    tx: &Transaction,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    kind: EntityKind,
    entity: Id128,
    fields: BTreeMap<String, Value>,
) -> Result<(), String> {
    let now = now_ms();
    if signer.is_none() {
        let mut op = Op::new(
            DeviceId::ZERO,
            0,
            Hlc::new(now, 0),
            Deps::new(),
            kind,
            entity,
            fields,
            ZERO_HASH,
        );
        if matches!(kind, EntityKind::Project | EntityKind::Building | EntityKind::Tenant) {
            op.entity = resolve_entity_target(tx, op.entity, kind, &op.fields)?;
        }
        apply_op_projection(tx, &op)?;
        return Ok(());
    }
    let mut heads = heads_on(tx)?;
    write_op_in_tx_with_heads(tx, signer, clock, device, now, kind, entity, fields, Some(&mut heads))
}

/// 批量写入事务内可传入已缓存的 `heads`，每条写完后原地更新本机链头，避免重复全表扫描 `op_log`。
#[allow(clippy::too_many_arguments)]
fn write_op_in_tx_with_heads(
    tx: &Transaction,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    now: u64,
    kind: EntityKind,
    entity: Id128,
    fields: BTreeMap<String, Value>,
    cached_heads: Option<&mut Vec<LogHead>>,
) -> Result<(), String> {
    if signer.is_none() {
        let mut op = Op::new(
            DeviceId::ZERO,
            0,
            Hlc::new(now, 0),
            Deps::new(),
            kind,
            entity,
            fields,
            ZERO_HASH,
        );
        if matches!(kind, EntityKind::Project | EntityKind::Building | EntityKind::Tenant) {
            op.entity = resolve_entity_target(tx, op.entity, kind, &op.fields)?;
        }
        apply_op_projection(tx, &op)?;
        return Ok(());
    }
    let mut owned_heads;
    let heads: &mut Vec<LogHead> = match cached_heads {
        Some(h) => h,
        None => {
            owned_heads = heads_on(tx)?;
            &mut owned_heads
        }
    };
    let (seq, prev) = match heads.iter().find(|h| h.device == device) {
        Some(h) => (
            h.seq
                .checked_add(1)
                .ok_or_else(|| "本机操作序号已达上限".to_string())?,
            h.hash,
        ),
        None => (1, ZERO_HASH),
    };
    let mut deps = Deps::new();
    for head in heads.iter() {
        deps.observe(head.device, head.seq);
    }
    let hlc = clock.send(now);
    let mut op = Op::new(device, seq, hlc, deps, kind, entity, fields, prev);
    let sig = signer.expect("已检查").sign(&op.signing_bytes());
    op.sig = Some(sig);
    let op_hash = op.hash();
    let record = op.encode_record();
    if record.len() > MAX_OP_RECORD_BYTES {
        // 在插入 op_log / 更新链头 / 提交事务前直接返回 Err：调用方事务随之回滚，
        // 不写半条日志、不更新投影、不占 seq，下一条正常写入仍沿用原链头 seq+1。
        return Err(
            "单条修改内容过大（超过约 1.8MB 上限），请拆分为多条操作或精简内容后再保存".to_string(),
        );
    }
    let hlc_value = format!("{}:{}", hlc.ms, hlc.counter).into_bytes();
    tx.execute(
        "INSERT INTO op_log(device_id, seq, op_hash, entity_id, kind, record, received_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![
            device.to_hex(),
            seq as i64,
            &op_hash[..],
            entity.to_hex(),
            kind.tag(),
            &record,
            now as i64
        ],
    )
    .map_err(|e| format!("写入操作日志失败：{}", db_err(e)))?;
    tx.execute(
        "INSERT INTO sync_meta(key, value) VALUES('hlc', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![hlc_value],
    )
    .map_err(db_err)?;
    rebuild_entity_projection(tx, entity, kind)?;
    if let Some(slot) = heads.iter_mut().find(|h| h.device == device) {
        slot.seq = seq;
        slot.hash = op_hash;
    } else {
        heads.push(LogHead {
            device,
            seq,
            hash: op_hash,
        });
    }
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
            }
        }
        let conn = Connection::open(path).map_err(|e| format!("打开数据库失败：{}", db_err(e)))?;
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA wal_autocheckpoint = 1000;
             PRAGMA journal_size_limit = 67108864;",
        )
        .map_err(|e| format!("设置数据库参数失败：{}", db_err(e)))?;

        // 启动即做快速完整性检查，损坏库在进入界面前拦下，避免继续写入扩大损坏。
        let check: String = conn
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .map_err(|e| format!("数据库完整性检查失败：{}", db_err(e)))?;
        if check != "ok" {
            return Err(format!("数据库已损坏（{check}），请从备份恢复或联系维护人员"));
        }
        let mut store = Self {
            conn,
            path: path.to_path_buf(),
            signer: None,
            clock: Clock::new(DeviceId::ZERO),
            device: DeviceId::ZERO,
        };
        store.migrate()?;
        Ok(store)
    }

    /// 记录/刷新已配对设备（公钥固定；已存在时只更新最近见到时间）。
    pub fn save_peer(
        &mut self,
        device: &[u8; 16],
        ed25519_pub: &[u8; 32],
        x25519_pub: &[u8; 32],
        name: &str,
    ) -> Result<(), String> {
        let now = now_ms() as i64;
        let id = DeviceId::from_bytes(*device);
        self.conn
            .execute(
                "INSERT INTO peer(device_id, ed25519_pub, x25519_pub, name, paired_at, last_seen_at, last_seq)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?5, 0)
                 ON CONFLICT(device_id) DO UPDATE SET last_seen_at = excluded.last_seen_at, name = CASE WHEN excluded.name <> '' AND excluded.name <> '附近电脑' THEN excluded.name ELSE peer.name END",
                params![id.to_hex(), &ed25519_pub[..], &x25519_pub[..], name, now],
            )
            .map_err(|e| format!("记录对端失败：{}", db_err(e)))?;
        Ok(())
    }

    pub fn peer_by_id(&self, device: &[u8; 16]) -> Result<Option<PeerRow>, String> {
        let id = DeviceId::from_bytes(*device);
        self.conn
            .query_row(
                "SELECT device_id, ed25519_pub, x25519_pub, name, paired_at, last_seen_at, last_seq
                 FROM peer WHERE device_id = ?1",
                params![id.to_hex()],
                |row| {
                    let dev: String = row.get(0)?;
                    let ed: Vec<u8> = row.get(1)?;
                    let x: Vec<u8> = row.get(2)?;
                    Ok(PeerRow {
                        device: DeviceId::from_hex(&dev)
                            .map(|d| *d.as_bytes())
                            .unwrap_or([0u8; 16]),
                        ed25519_pub: ed.try_into().unwrap_or([0u8; 32]),
                        x25519_pub: x.try_into().unwrap_or([0u8; 32]),
                        name: row.get(3)?,
                        paired_at: row.get(4)?,
                        last_seen_at: row.get(5)?,
                        last_seq: row.get::<_, i64>(6)? as u64,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub fn peers(&self) -> Result<Vec<PeerRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT device_id, ed25519_pub, x25519_pub, name, paired_at, last_seen_at, last_seq
                 FROM peer ORDER BY last_seen_at DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let dev: String = row.get(0)?;
                let ed: Vec<u8> = row.get(1)?;
                let x: Vec<u8> = row.get(2)?;
                Ok(PeerRow {
                    device: DeviceId::from_hex(&dev)
                        .map(|d| *d.as_bytes())
                        .unwrap_or([0u8; 16]),
                    ed25519_pub: ed.try_into().unwrap_or([0u8; 32]),
                    x25519_pub: x.try_into().unwrap_or([0u8; 32]),
                    name: row.get(3)?,
                    paired_at: row.get(4)?,
                    last_seen_at: row.get(5)?,
                    last_seq: row.get::<_, i64>(6)? as u64,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn remove_peer(&mut self, device: &[u8; 16]) -> Result<(), String> {
        let id = DeviceId::from_bytes(*device);
        self.conn
            .execute("DELETE FROM peer WHERE device_id = ?1", params![id.to_hex()])
            .map_err(db_err)?;
        Ok(())
    }

    /// 数据库文件路径（供快照备份与相邻目录定位）。
    pub fn db_path(&self) -> &std::path::Path {
        &self.path
    }

    /// 启用同步：注入设备签名器，并从库里恢复 HLC 与设备身份。
    pub fn enable_sync(&mut self, signer: Box<dyn OpSigner>) -> Result<(), String> {
        let device = signer.device();
        let last = self.stored_hlc()?;
        self.device = device;
        self.clock = Clock::restore(device, last);
        self.signer = Some(signer);
        Ok(())
    }

    /// 本机设备 ID 与 Ed25519 公钥（未启用同步时为空）。
    pub fn local_device_key(&self) -> Option<([u8; 16], [u8; 32])> {
        self.signer
            .as_ref()
            .map(|s| (*s.device().as_bytes(), s.ed25519_public()))
    }

    pub fn sync_enabled(&self) -> bool {
        self.signer.is_some()
    }

    /// 首次启用同步或存在未转成 Op 的本机投影数据时，增量把尚未被 `op_log` 覆盖的实体补成 Op。
    ///
    /// 按 `op_log`（含别名归并后的稳定 ID）已覆盖的实体集合判断，避免：
    /// 1. 空设备先同步对端数据后，因全局 `op_count() > 0` 而漏推本机尚未入库为 Op 的历史数据；
    /// 2. 重启时把从对端同步过来的数据重新用本机私钥重复签发。
    pub fn ensure_initial_ops(&mut self) -> Result<usize, String> {
        if !self.sync_enabled() {
            return Ok(0);
        }
        let mut covered: BTreeSet<String> = BTreeSet::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT entity_id FROM op_log
                     UNION
                     SELECT DISTINCT canonical_id FROM entity_alias",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db_err)?;
            for row in rows {
                covered.insert(row.map_err(db_err)?);
            }
        }
        let mut pending: Vec<(EntityKind, Id128, BTreeMap<String, Value>)> = Vec::new();
        let mut push = |kind: EntityKind, entity: Id128, fields: BTreeMap<String, Value>| {
            if covered.contains(&entity.to_hex()) {
                return;
            }
            pending.push((kind, entity, fields));
        };
        for (key, edit) in self.all_ledger_edits()? {
            push(
                EntityKind::LedgerOverride,
                Id128::derive(EntityKind::LedgerOverride.tag(), &[&key]),
                fields_of(&[
                    ("source_key", key.as_str()),
                    ("remark", edit.remark.as_str()),
                    ("repairer", edit.repairer.as_str()),
                    ("close_date", edit.close_date.as_str()),
                ]),
            );
        }
        for record in self.all_manual_ledger_records()? {
            let entry = &record.entry;
            let mut fields = fields_of(&[
                ("id", entry.id.as_str()),
                ("project", entry.project.as_str()),
                ("building", entry.building.as_str()),
                ("month", entry.month.as_str()),
                ("system", entry.system.as_str()),
                ("desc", entry.desc.as_str()),
                ("found_date", entry.found_date.as_str()),
                ("project_id", record.project_id.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            push(
                EntityKind::LedgerManual,
                Id128::derive(EntityKind::LedgerManual.tag(), &[&entry.id]),
                fields,
            );
        }
        for id in self.all_manual_ledger_tombstones()? {
            let mut fields = fields_of(&[("id", id.as_str())]);
            fields.insert("deleted".into(), Value::Bool(true));
            push(
                EntityKind::LedgerManual,
                Id128::derive(EntityKind::LedgerManual.tag(), &[&id]),
                fields,
            );
        }
        for record in self.all_inspections_extra_refs()? {
            let entry = &record.entry;
            let mut fields = fields_of(&[
                ("id", entry.id.as_str()),
                ("project", entry.project.as_str()),
                ("building", entry.building.as_str()),
                ("month", entry.month.as_str()),
                ("date", entry.date.as_str()),
                ("handling", entry.handling.as_str()),
                ("project_id", record.project_id.as_str()),
                ("building_id", record.building_id.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            push(
                EntityKind::Inspection,
                Id128::derive(EntityKind::Inspection.tag(), &[&entry.id]),
                fields,
            );
        }
        for (id, (date, handling, extra_dates)) in self.all_inspection_edits_full()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("date", date.as_str()),
                ("handling", handling.as_str()),
                ("extra_dates", extra_dates.as_str()),
            ]);
            fields.insert("edit".into(), Value::Bool(true));
            push(
                EntityKind::Inspection,
                Id128::derive(EntityKind::Inspection.tag(), &[&id]),
                fields,
            );
        }
        for (id, inspection_id, system, desc) in self.all_findings_extra_full()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("inspection_id", inspection_id.as_str()),
                ("system", system.as_str()),
                ("desc", desc.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            push(
                EntityKind::Finding,
                Id128::derive(EntityKind::Finding.tag(), &[&id]),
                fields,
            );
        }
        for (id, (inspection_id, system, desc, deleted)) in self.all_finding_overlays()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("inspection_id", inspection_id.as_str()),
                ("system", system.as_str()),
                ("desc", desc.as_str()),
            ]);
            fields.insert("overlay".into(), Value::Bool(true));
            fields.insert("deleted".into(), Value::Bool(deleted));
            push(
                EntityKind::Finding,
                Id128::derive(EntityKind::Finding.tag(), &[&id]),
                fields,
            );
        }
        // 未开签名时期本地软删的非基线异常（未进 op_log）：首次开同步补发 deleted=true Op，
        // 已在 op_log 覆盖的实体会被 push 自动跳过，不会重复或复活。
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, inspection_id, system, desc FROM finding_extra WHERE deleted = 1")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (id, inspection_id, system, desc) = row.map_err(db_err)?;
                let mut fields = fields_of(&[
                    ("id", id.as_str()),
                    ("inspection_id", inspection_id.as_str()),
                    ("system", system.as_str()),
                    ("desc", desc.as_str()),
                ]);
                fields.insert("deleted".into(), Value::Bool(true));
                push(
                    EntityKind::Finding,
                    Id128::derive(EntityKind::Finding.tag(), &[&id]),
                    fields,
                );
            }
        }
        for (inspection_id, systems_json) in self.all_inspection_systems_edits()? {
            push(
                EntityKind::InspectionSystem,
                Id128::derive(EntityKind::InspectionSystem.tag(), &[&inspection_id]),
                fields_of(&[
                    ("inspection_id", inspection_id.as_str()),
                    ("systems_json", systems_json.as_str()),
                ]),
            );
        }
        for record in self.all_tenant_visits_extra_refs()? {
            let entry = &record.entry;
            let mut fields = fields_of(&[
                ("id", entry.id.as_str()),
                ("project", entry.project.as_str()),
                ("tenant", entry.tenant.as_str()),
                ("month", entry.month.as_str()),
                ("date", entry.date.as_str()),
                ("status", entry.status.as_str()),
                ("advice", entry.advice.as_str()),
                ("project_id", record.project_id.as_str()),
                ("tenant_id", record.tenant_id.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            push(
                EntityKind::TenantVisit,
                Id128::derive(EntityKind::TenantVisit.tag(), &[&entry.id]),
                fields,
            );
        }
        for (id, (date, status, advice, advice_src)) in self.all_tenant_visit_edits_full()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("date", date.as_str()),
                ("status", status.as_str()),
                ("advice", advice.as_str()),
                ("advice_src", advice_src.as_str()),
            ]);
            fields.insert("edit".into(), Value::Bool(true));
            push(
                EntityKind::TenantVisit,
                Id128::derive(EntityKind::TenantVisit.tag(), &[&id]),
                fields,
            );
        }
        for (id, visit_id, desc) in self.all_tenant_issues_extra_full()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("visit_id", visit_id.as_str()),
                ("desc", desc.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            push(
                EntityKind::TenantIssue,
                Id128::derive(EntityKind::TenantIssue.tag(), &[&id]),
                fields,
            );
        }
        for (id, (visit_id, desc, deleted)) in self.all_tenant_issue_overlays()? {
            let mut fields = fields_of(&[
                ("id", id.as_str()),
                ("visit_id", visit_id.as_str()),
                ("desc", desc.as_str()),
            ]);
            fields.insert("overlay".into(), Value::Bool(true));
            fields.insert("deleted".into(), Value::Bool(deleted));
            push(
                EntityKind::TenantIssue,
                Id128::derive(EntityKind::TenantIssue.tag(), &[&id]),
                fields,
            );
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, visit_id, desc FROM tenant_issue_extra WHERE deleted = 1")
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let (id, visit_id, desc) = row.map_err(db_err)?;
                let mut fields = fields_of(&[
                    ("id", id.as_str()),
                    ("visit_id", visit_id.as_str()),
                    ("desc", desc.as_str()),
                ]);
                fields.insert("deleted".into(), Value::Bool(true));
                push(
                    EntityKind::TenantIssue,
                    Id128::derive(EntityKind::TenantIssue.tag(), &[&id]),
                    fields,
                );
            }
        }
        for row in self.all_building_entities()? {
            let Ok(entity) = Id128::from_hex(&row.id) else { continue };
            let mut fields = fields_of(&[
                ("id", row.id.as_str()),
                ("project_id", row.project_id.as_str()),
                ("name", row.name.as_str()),
                ("systems", row.systems.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(row.deleted));
            push(EntityKind::Building, entity, fields);
        }
        for row in self.all_tenant_entities()? {
            let Ok(entity) = Id128::from_hex(&row.id) else { continue };
            let mut fields = fields_of(&[
                ("id", row.id.as_str()),
                ("project_id", row.project_id.as_str()),
                ("name", row.name.as_str()),
            ]);
            fields.insert("deleted".into(), Value::Bool(row.deleted));
            push(EntityKind::Tenant, entity, fields);
        }
        for row in self.all_project_edits()? {
            let Ok(entity) = Id128::from_hex(&row.key) else { continue };
            let mut fields = fields_of(&[
                ("id", row.key.as_str()),
                ("name", row.name.as_str()),
                ("maint_unit", row.maint_unit.as_str()),
                ("maint_people", row.maint_people.as_str()),
                ("tech_lead", row.tech_lead.as_str()),
                ("staff", row.staff.as_str()),
                ("ignored_months", row.ignored_months.as_str()),
                ("ignored_tenants", row.ignored_tenants.as_str()),
                ("tenant_order", row.tenant_order.as_str()),
            ]);
            if !row.legacy_key.is_empty() {
                fields.insert("project_key".into(), Value::text(&row.legacy_key));
            }
            fields.insert("deleted".into(), Value::Bool(row.deleted));
            push(EntityKind::Project, entity, fields);
        }
        for (path, hash) in self.photo_tombstones_with_path()? {
            let mut fields = fields_of(&[("hash", hash.as_str())]);
            if !path.is_empty() {
                fields.insert("path".into(), Value::text(path.as_str()));
            }
            fields.insert("deleted".into(), Value::Bool(true));
            let entity = if path.is_empty() {
                Id128::derive(EntityKind::PhotoTombstone.tag(), &[&hash])
            } else {
                Id128::derive(EntityKind::PhotoTombstone.tag(), &[&path, &hash])
            };
            push(EntityKind::PhotoTombstone, entity, fields);
        }
        for (kind, fields) in self.library_ops_pending()? {
            push(
                EntityKind::Library,
                Id128::derive(EntityKind::Library.tag(), &[kind.as_str()]),
                fields,
            );
        }
        if pending.is_empty() {
            return Ok(0);
        }
        let count = pending.len();
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        for (kind, entity, fields) in pending {
            write_op_in_tx_with_heads(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                now_ms(),
                kind,
                entity,
                fields,
                Some(&mut heads),
            )?;
        }
        tx.commit().map_err(db_err)?;
        Ok(count)
    }

    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    fn stored_hlc(&self) -> Result<Hlc, String> {
        let value: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT value FROM sync_meta WHERE key = 'hlc'", [], |row| {
                row.get(0)
            })
            .optional()
            .map_err(db_err)?;
        let Some(bytes) = value else {
            return Ok(Hlc::ZERO);
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut parts = text.split(':');
        let ms = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let counter = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok(Hlc::new(ms, counter))
    }

    fn migrate(&mut self) -> Result<(), String> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|e| format!("读取 schema 版本失败：{}", db_err(e)))?;
        if version > SCHEMA_VERSION {
            return Err(format!(
                "数据库版本 {version} 高于程序支持的 {SCHEMA_VERSION}，请升级程序"
            ));
        }
        // 旧版库升级结构前自动留一份一致性快照（VACUUM INTO），让用户退回旧版 exe 时仍有旧格式库可用。
        // 全新库（version == 0）首次建表不算旧版迁移，不做留底；快照写失败立即中止迁移，绝不在无备份下改结构。
        if version >= 1 && version < SCHEMA_VERSION {
            self.backup_before_migrate(version)?;
        }
        if version < 1 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS ledger_edit(
                    source_key TEXT PRIMARY KEY,
                    remark     TEXT NOT NULL DEFAULT '',
                    repairer   TEXT NOT NULL DEFAULT '',
                    close_date TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 1;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 2 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS ledger_manual_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    building   TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    system     TEXT NOT NULL DEFAULT '',
                    desc       TEXT NOT NULL,
                    found_date TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 2;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 6 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS tenant_visit_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    tenant     TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    date       TEXT NOT NULL DEFAULT '',
                    status     TEXT NOT NULL DEFAULT '',
                    advice     TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_visit_edit(
                    visit_id   TEXT PRIMARY KEY,
                    date       TEXT NOT NULL DEFAULT '',
                    status     TEXT NOT NULL DEFAULT '',
                    advice     TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_issue_extra(
                    id         TEXT PRIMARY KEY,
                    visit_id   TEXT NOT NULL,
                    desc       TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 6;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 5 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS finding_extra(
                    id            TEXT PRIMARY KEY,
                    inspection_id TEXT NOT NULL,
                    system        TEXT NOT NULL DEFAULT '',
                    desc          TEXT NOT NULL,
                    created_at    INTEGER NOT NULL
                 );
                 PRAGMA user_version = 5;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 4 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS inspection_edit(
                    inspection_id TEXT PRIMARY KEY,
                    date          TEXT NOT NULL DEFAULT '',
                    handling      TEXT NOT NULL DEFAULT '',
                    updated_at    INTEGER NOT NULL
                 );
                 PRAGMA user_version = 4;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 3 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS inspection_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    building   TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    date       TEXT NOT NULL DEFAULT '',
                    handling   TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 3;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        // 旧迁移块的判断顺序是 1→2→6→5→4→3，全新库可能停在 3~5。
        // 这里用幂等建表统一补齐所有表，并把版本推到当前值；不再依赖块的顺序。
        if version < SCHEMA_VERSION {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS ledger_edit(
                    source_key TEXT PRIMARY KEY,
                    remark     TEXT NOT NULL DEFAULT '',
                    repairer   TEXT NOT NULL DEFAULT '',
                    close_date TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS ledger_manual_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    building   TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    system     TEXT NOT NULL DEFAULT '',
                    desc       TEXT NOT NULL,
                    found_date TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS inspection_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    building   TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    date       TEXT NOT NULL DEFAULT '',
                    handling   TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS inspection_edit(
                    inspection_id TEXT PRIMARY KEY,
                    date          TEXT NOT NULL DEFAULT '',
                    handling      TEXT NOT NULL DEFAULT '',
                    updated_at    INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS finding_extra(
                    id            TEXT PRIMARY KEY,
                    inspection_id TEXT NOT NULL,
                    system        TEXT NOT NULL DEFAULT '',
                    desc          TEXT NOT NULL,
                    created_at    INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_visit_extra(
                    id         TEXT PRIMARY KEY,
                    project    TEXT NOT NULL,
                    tenant     TEXT NOT NULL,
                    month      TEXT NOT NULL,
                    date       TEXT NOT NULL DEFAULT '',
                    status     TEXT NOT NULL DEFAULT '',
                    advice     TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_visit_edit(
                    visit_id   TEXT PRIMARY KEY,
                    date       TEXT NOT NULL DEFAULT '',
                    status     TEXT NOT NULL DEFAULT '',
                    advice     TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_issue_extra(
                    id         TEXT PRIMARY KEY,
                    visit_id   TEXT NOT NULL,
                    desc       TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS op_log(
                    device_id  TEXT NOT NULL,
                    seq        INTEGER NOT NULL,
                    op_hash    BLOB NOT NULL,
                    entity_id  TEXT NOT NULL,
                    kind       TEXT NOT NULL,
                    record     BLOB NOT NULL,
                    received_at INTEGER NOT NULL,
                    PRIMARY KEY(device_id, seq)
                 );
                 CREATE INDEX IF NOT EXISTS op_log_hash ON op_log(op_hash);
                 CREATE INDEX IF NOT EXISTS op_log_entity ON op_log(entity_id);
                 CREATE TABLE IF NOT EXISTS peer(
                    device_id    TEXT PRIMARY KEY,
                    ed25519_pub  BLOB NOT NULL,
                    x25519_pub   BLOB NOT NULL,
                    name         TEXT NOT NULL DEFAULT '',
                    paired_at    INTEGER NOT NULL,
                    last_seen_at INTEGER,
                    last_seq     INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE IF NOT EXISTS sync_meta(
                    key   TEXT PRIMARY KEY,
                    value BLOB NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS blob(
                    hash       TEXT PRIMARY KEY,
                    size       INTEGER NOT NULL,
                    mime       TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS blob_ref(
                    hash       TEXT NOT NULL,
                    owner_type TEXT NOT NULL,
                    owner_id   TEXT NOT NULL,
                    kind       TEXT NOT NULL,
                    PRIMARY KEY(hash, owner_type, owner_id, kind)
                 );
                 CREATE INDEX IF NOT EXISTS blob_ref_owner ON blob_ref(owner_type, owner_id);
                 CREATE TABLE IF NOT EXISTS quarantine_confirm(
                    quarantine_id TEXT PRIMARY KEY,
                    ledger_id     TEXT NOT NULL,
                    created_at    INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS device_key(
                    device_id   TEXT PRIMARY KEY,
                    ed25519_pub BLOB NOT NULL,
                    updated_at  INTEGER NOT NULL
                 );
                 PRAGMA user_version = 9;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 10 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let has_column = |tx: &rusqlite::Transaction, table: &str, column: &str| -> Result<bool, String> {
                let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})")).map_err(db_err)?;
                let mut rows = stmt.query([]).map_err(db_err)?;
                while let Some(row) = rows.next().map_err(db_err)? {
                    let name: String = row.get(1).map_err(db_err)?;
                    if name == column {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if !has_column(&tx, "inspection_edit", "extra_dates")? {
                tx.execute(
                    "ALTER TABLE inspection_edit ADD COLUMN extra_dates TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(db_err)?;
            }
            if !has_column(&tx, "tenant_visit_edit", "advice_src")? {
                tx.execute(
                    "ALTER TABLE tenant_visit_edit ADD COLUMN advice_src TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(db_err)?;
            }
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS inspection_systems_edit(
                    inspection_id TEXT PRIMARY KEY,
                    systems_json  TEXT NOT NULL DEFAULT '',
                    updated_at    INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS finding_overlay(
                    id            TEXT PRIMARY KEY,
                    inspection_id TEXT NOT NULL,
                    system        TEXT NOT NULL DEFAULT '',
                    desc          TEXT NOT NULL DEFAULT '',
                    deleted       INTEGER NOT NULL DEFAULT 0,
                    updated_at    INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS tenant_issue_overlay(
                    id         TEXT PRIMARY KEY,
                    visit_id   TEXT NOT NULL,
                    desc       TEXT NOT NULL DEFAULT '',
                    deleted    INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 10;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 11 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS building_edit(
                    project_id TEXT NOT NULL,
                    name       TEXT NOT NULL,
                    systems    TEXT NOT NULL DEFAULT '',
                    deleted    INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY(project_id, name)
                 );
                 CREATE TABLE IF NOT EXISTS tenant_edit(
                    project_id TEXT NOT NULL,
                    name       TEXT NOT NULL,
                    deleted    INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY(project_id, name)
                 );
                 PRAGMA user_version = 11;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 12 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS library_edit(
                    kind       TEXT NOT NULL,
                    position   INTEGER NOT NULL,
                    phrase     TEXT NOT NULL,
                    advice     TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY(kind, position)
                 );
                 PRAGMA user_version = 12;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 13 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS project_edit(
                    project_key   TEXT PRIMARY KEY,
                    name          TEXT NOT NULL DEFAULT '',
                    maint_unit    TEXT NOT NULL DEFAULT '',
                    maint_people  TEXT NOT NULL DEFAULT '',
                    tech_lead     TEXT NOT NULL DEFAULT '',
                    staff         TEXT NOT NULL DEFAULT '',
                    ignored_months TEXT NOT NULL DEFAULT '',
                    ignored_tenants TEXT NOT NULL DEFAULT '',
                    deleted       INTEGER NOT NULL DEFAULT 0,
                    updated_at    INTEGER NOT NULL
                 );
                 PRAGMA user_version = 13;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 14 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS conflict(
                    entity_id       TEXT NOT NULL,
                    entity_key      TEXT NOT NULL DEFAULT '',
                    kind            TEXT NOT NULL,
                    field           TEXT NOT NULL,
                    winner_value_tag INTEGER NOT NULL DEFAULT 0,
                    winner_value    TEXT NOT NULL DEFAULT '',
                    winner_device   TEXT NOT NULL,
                    winner_seq      INTEGER NOT NULL,
                    winner_ms       INTEGER NOT NULL,
                    winner_counter  INTEGER NOT NULL DEFAULT 0,
                    loser_value_tag INTEGER NOT NULL DEFAULT 0,
                    loser_value     TEXT NOT NULL DEFAULT '',
                    loser_device    TEXT NOT NULL,
                    loser_seq       INTEGER NOT NULL,
                    loser_ms        INTEGER NOT NULL,
                    loser_counter   INTEGER NOT NULL DEFAULT 0,
                    created_at      INTEGER NOT NULL,
                    PRIMARY KEY(entity_id, field, loser_device, loser_seq)
                 );
                 CREATE TABLE IF NOT EXISTS conflict_resolution(
                    entity_id     TEXT NOT NULL,
                    field         TEXT NOT NULL,
                    loser_device  TEXT NOT NULL,
                    loser_seq     INTEGER NOT NULL,
                    choice        TEXT NOT NULL,
                    resolved_at   INTEGER NOT NULL,
                    PRIMARY KEY(entity_id, field, loser_device, loser_seq)
                 );
                 PRAGMA user_version = 14;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 15 {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS project_entity(
                    id              TEXT PRIMARY KEY,
                    legacy_key      TEXT NOT NULL DEFAULT '',
                    name            TEXT NOT NULL DEFAULT '',
                    maint_unit      TEXT NOT NULL DEFAULT '',
                    maint_people    TEXT NOT NULL DEFAULT '',
                    tech_lead       TEXT NOT NULL DEFAULT '',
                    staff           TEXT NOT NULL DEFAULT '',
                    ignored_months  TEXT NOT NULL DEFAULT '',
                    ignored_tenants TEXT NOT NULL DEFAULT '',
                    deleted         INTEGER NOT NULL DEFAULT 0,
                    updated_at      INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS project_entity_legacy ON project_entity(legacy_key);
                 CREATE TABLE IF NOT EXISTS building_entity(
                    id         TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    name       TEXT NOT NULL DEFAULT '',
                    systems    TEXT NOT NULL DEFAULT '',
                    deleted    INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS building_entity_project ON building_entity(project_id);
                 CREATE TABLE IF NOT EXISTS tenant_entity(
                    id         TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    name       TEXT NOT NULL DEFAULT '',
                    deleted    INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS tenant_entity_project ON tenant_entity(project_id);
                 CREATE TABLE IF NOT EXISTS entity_alias(
                    legacy_id    TEXT PRIMARY KEY,
                    canonical_id TEXT NOT NULL,
                    kind         TEXT NOT NULL
                 );
                 PRAGMA user_version = 15;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            for (table, column) in [
                ("inspection_extra", "project_id"),
                ("inspection_extra", "building_id"),
                ("tenant_visit_extra", "project_id"),
                ("tenant_visit_extra", "tenant_id"),
                ("ledger_manual_extra", "project_id"),
            ] {
                if !has_table_column(&tx, table, column)? {
                    tx.execute(
                        &format!("ALTER TABLE {table} ADD COLUMN {column} TEXT NOT NULL DEFAULT ''"),
                        [],
                    )
                    .map_err(db_err)?;
                }
            }
            // project_edit → project_entity：旧 key 一次性确定性映射为稳定 UUID。
            let project_rows: Vec<(String, String, String, String, String, String, String, String, i64, i64)> = {
                let mut stmt = tx
                    .prepare("SELECT project_key, name, maint_unit, maint_people, tech_lead, staff, ignored_months, ignored_tenants, deleted, updated_at FROM project_edit")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                            row.get(9)?,
                        ))
                    })
                    .map_err(db_err)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
                out
            };
            for (raw_key, name, unit, people, lead, staff, ign_b, ign_t, deleted, updated) in project_rows {
                let (id, stored_legacy) = if is_uuid_text(&raw_key) {
                    (raw_key, String::new())
                } else {
                    (Id128::derive("project", &[&raw_key]).to_hex(), raw_key)
                };
                tx.execute(
                    "INSERT INTO project_entity(id, legacy_key, name, maint_unit, maint_people, tech_lead, staff, ignored_months, ignored_tenants, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                     ON CONFLICT(id) DO UPDATE SET legacy_key = CASE WHEN project_entity.legacy_key = '' THEN excluded.legacy_key ELSE project_entity.legacy_key END",
                    params![id, stored_legacy, name, unit, people, lead, staff, ign_b, ign_t, deleted, updated],
                )
                .map_err(db_err)?;
            }
            // building_edit → building_entity（项目、楼栋都改为稳定 UUID；旧操作实体登记别名）。
            let building_rows: Vec<(String, String, String, i64, i64)> = {
                let mut stmt = tx
                    .prepare("SELECT project_id, name, systems, deleted, updated_at FROM building_edit")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                    })
                    .map_err(db_err)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
                out
            };
            for (old_project, name, systems, deleted, updated) in building_rows {
                let project_id = resolve_project_ref(&tx, &old_project);
                let legacy = project_legacy_key(&tx, &old_project);
                let canonical = Id128::derive("building", &[&legacy, &name]).to_hex();
                let old_op_entity = Id128::derive("building", &[&format!("{old_project}|{name}")]).to_hex();
                tx.execute(
                    "INSERT INTO building_entity(id, project_id, name, systems, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET project_id = excluded.project_id",
                    params![canonical, project_id, name, systems, deleted, updated],
                )
                .map_err(db_err)?;
                if old_op_entity != canonical {
                    tx.execute(
                        "INSERT OR REPLACE INTO entity_alias(legacy_id, canonical_id, kind) VALUES(?1,?2,'building')",
                        params![old_op_entity, canonical],
                    )
                    .map_err(db_err)?;
                }
            }
            let tenant_rows: Vec<(String, String, i64, i64)> = {
                let mut stmt = tx
                    .prepare("SELECT project_id, name, deleted, updated_at FROM tenant_edit")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                    .map_err(db_err)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
                out
            };
            for (old_project, name, deleted, updated) in tenant_rows {
                let project_id = resolve_project_ref(&tx, &old_project);
                let legacy = project_legacy_key(&tx, &old_project);
                let canonical = Id128::derive("tenant", &[&legacy, &name]).to_hex();
                let old_op_entity = Id128::derive("tenant", &[&format!("{old_project}|{name}")]).to_hex();
                tx.execute(
                    "INSERT INTO tenant_entity(id, project_id, name, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(id) DO UPDATE SET project_id = excluded.project_id",
                    params![canonical, project_id, name, deleted, updated],
                )
                .map_err(db_err)?;
                if old_op_entity != canonical {
                    tx.execute(
                        "INSERT OR REPLACE INTO entity_alias(legacy_id, canonical_id, kind) VALUES(?1,?2,'tenant')",
                        params![old_op_entity, canonical],
                    )
                    .map_err(db_err)?;
                }
            }
            // 兼容 op_log 中早于本次迁移的楼栋/单位操作：旧实体 ID 映射到稳定 UUID。
            let old_ops: Vec<Vec<u8>> = {
                let mut stmt = tx
                    .prepare("SELECT record FROM op_log WHERE kind IN ('building','tenant')")
                    .map_err(db_err)?;
                let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)).map_err(db_err)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
                out
            };
            for bytes in old_ops {
                let Ok(op) = Op::decode_record(&bytes) else { continue };
                if let Some(id) = op.fields.get("id").and_then(|v| v.as_text()) {
                    if is_uuid_text(id) {
                        continue;
                    }
                }
                let project_raw = op
                    .fields
                    .get("project_id")
                    .and_then(|v| v.as_text())
                    .unwrap_or("");
                let name = op.fields.get("name").and_then(|v| v.as_text()).unwrap_or("");
                if project_raw.is_empty() || name.is_empty() {
                    continue;
                }
                let legacy = project_legacy_key(&tx, project_raw);
                let canonical = Id128::derive(op.kind.tag(), &[&legacy, name]).to_hex();
                if canonical != op.entity.to_hex() {
                    tx.execute(
                        "INSERT OR REPLACE INTO entity_alias(legacy_id, canonical_id, kind) VALUES(?1,?2,?3)",
                        params![op.entity.to_hex(), canonical, op.kind.tag()],
                    )
                    .map_err(db_err)?;
                }
            }
            tx.commit().map_err(db_err)?;
        }
        if version < 16 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            if !has_table_column(&tx, "project_entity", "tenant_order")? {
                tx.execute(
                    "ALTER TABLE project_entity ADD COLUMN tenant_order TEXT NOT NULL DEFAULT ''",
                    [],
                )
                .map_err(db_err)?;
            }
            tx.execute_batch("PRAGMA user_version = 16;").map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 17 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS manual_ledger_tombstone(
                    id         TEXT PRIMARY KEY,
                    created_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 17;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 18 {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS photo_tombstone(
                    hash       TEXT PRIMARY KEY,
                    deleted_at INTEGER NOT NULL
                 );
                 PRAGMA user_version = 18;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 19 {
            // v19：词库「已清空」墓碑列。用户主动删光词库时写一行 is_empty = 1，
            // 用来和「从没编辑过（沿用导入基线）」区分开。
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            let has_col = tx
                .prepare("PRAGMA table_info(library_edit)")
                .map_err(db_err)?
                .query_map([], |row| row.get::<_, String>(1))
                .map_err(db_err)?
                .flatten()
                .any(|name| name == "is_empty");
            if !has_col {
                tx.execute_batch(
                    "ALTER TABLE library_edit ADD COLUMN is_empty INTEGER NOT NULL DEFAULT 0;",
                )
                .map_err(|e| format!("升级词库表失败：{}", db_err(e)))?;
            }
            tx.execute_batch("PRAGMA user_version = 19;")
                .map_err(|e| format!("写入版本号失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 20 {
            // v20：照片删除墓碑升级为 (hash, path) 复合主键，保留所有旧无路径行（path = ''）。
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE photo_tombstone_v20(
                    hash       TEXT NOT NULL,
                    path       TEXT NOT NULL DEFAULT '',
                    deleted_at INTEGER NOT NULL,
                    PRIMARY KEY(hash, path)
                 );
                 INSERT INTO photo_tombstone_v20(hash, path, deleted_at)
                 SELECT hash, '', deleted_at FROM photo_tombstone;
                 DROP TABLE photo_tombstone;
                 ALTER TABLE photo_tombstone_v20 RENAME TO photo_tombstone;
                 PRAGMA user_version = 20;",
            )
            .map_err(|e| format!("升级照片墓碑表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 21 {
            // v21：巡检/走访软删除墓碑表。删除父实体时不再物理删除子表，
            // 读取子表时按父墓碑过滤，保证离线并发「删巡检 + 加异常」多端纯 CRDT 收敛，且恢复后子项完整回归。
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS inspection_tombstone(
                    id         TEXT PRIMARY KEY,
                    created_at TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE IF NOT EXISTS tenant_visit_tombstone(
                    id         TEXT PRIMARY KEY,
                    created_at TEXT NOT NULL DEFAULT ''
                 );
                 PRAGMA user_version = 21;",
            )
            .map_err(|e| format!("建表失败：{}", db_err(e)))?;
            tx.commit().map_err(db_err)?;
        }
        if version < 22 {
            // v22：单条新增异常/问题删除改为本地软删（deleted=1 保留在投影子表），
            // 供台账「源已删除」追溯；活跃查询统一过滤 deleted = 0，重放 op_log 可重建。
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            if !has_table_column(&tx, "finding_extra", "deleted")? {
                tx.execute(
                    "ALTER TABLE finding_extra ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(db_err)?;
            }
            if !has_table_column(&tx, "tenant_issue_extra", "deleted")? {
                tx.execute(
                    "ALTER TABLE tenant_issue_extra ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0",
                    [],
                )
                .map_err(db_err)?;
            }
            tx.execute_batch("PRAGMA user_version = 22;")
                .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
        }
        Ok(())
    }

    /// 所有设备操作链的连续头部。
    pub fn heads(&self) -> Result<Vec<LogHead>, String> {
        heads_on(&self.conn)
    }

    /// 按 seq 升序取某设备的操作（用于复制）。
    pub fn ops_after(&self, device: DeviceId, after: u64, limit: usize) -> Result<Vec<Op>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT record FROM op_log WHERE device_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![device.to_hex(), after as i64, limit as i64],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let bytes = row.map_err(db_err)?;
            out.push(Op::decode_record(&bytes).map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn op_count(&self) -> Result<u64, String> {
        self.conn
            .query_row("SELECT COUNT(*) FROM op_log", [], |row| row.get::<_, i64>(0))
            .map_err(db_err)
            .map(|v| v as u64)
    }

    /// 应用远端操作：幂等、要求序号连续且 prev 匹配。
    /// 查重、链头校验、写 op_log、持久化 HLC 与投影重建在同一 `BEGIN IMMEDIATE` 事务内完成。
    /// 调用方必须先验证 Ed25519 签名与设备身份（store 不做密码学校验）。
    pub fn apply_remote_op(&mut self, op: &Op) -> Result<bool, String> {
        let now = now_ms();
        let op_hash = op.hash();
        let record = op.encode_record();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let existing: Option<Vec<u8>> = tx
            .query_row(
                "SELECT record FROM op_log WHERE device_id = ?1 AND seq = ?2",
                params![op.device.to_hex(), op.seq as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if let Some(bytes) = existing {
            let known = Op::decode_record(&bytes).map_err(|e| e.to_string())?;
            if known.hash() == op_hash {
                return Ok(false);
            }
            return Err(format!("序号冲突：{} #{}", op.device.to_hex(), op.seq));
        }
        let head = head_for_device(&tx, op.device)?;
        let (expect_seq, expect_prev) = match head {
            Some(h) => (
                h.seq
                    .checked_add(1)
                    .ok_or_else(|| "远端操作序号已达上限".to_string())?,
                h.hash,
            ),
            None => (1, ZERO_HASH),
        };
        if op.seq != expect_seq {
            return Err(format!(
                "操作序号不连续：期望 {expect_seq}，收到 {}",
                op.seq
            ));
        }
        if op.prev != expect_prev {
            return Err("操作链 prev 哈希不匹配".into());
        }
        let mut next_clock = self.clock.clone();
        let new_hlc = next_clock.receive(op.hlc, now);
        let hlc_value = format!("{}:{}", new_hlc.ms, new_hlc.counter).into_bytes();
        tx.execute(
            "INSERT INTO op_log(device_id, seq, op_hash, entity_id, kind, record, received_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                op.device.to_hex(),
                op.seq as i64,
                &op_hash[..],
                op.entity.to_hex(),
                op.kind.tag(),
                &record,
                now as i64
            ],
        )
        .map_err(|e| format!("写入操作日志失败：{}", db_err(e)))?;
        tx.execute(
            "INSERT INTO sync_meta(key, value) VALUES('hlc', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![hlc_value],
        )
        .map_err(db_err)?;
        if matches!(op.kind, EntityKind::Project | EntityKind::Building | EntityKind::Tenant) {
            let _ = resolve_entity_target(&tx, op.entity, op.kind, &op.fields)?;
        }
        rebuild_entity_projection(&tx, op.entity, op.kind)?;
        tx.commit().map_err(db_err)?;
        self.clock = next_clock;
        Ok(true)
    }

    /// 写操作的唯一入口：构造 Op、签名、写日志与投影（同一事务）。
    /// 未启用同步时只更新投影，便于导入器与测试复用同一路径。
    fn write_op(
        &mut self,
        kind: EntityKind,
        entity_key: &str,
        fields: BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
        write_op_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            kind,
            entity_key,
            fields,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    fn write_op_entity(
        &mut self,
        kind: EntityKind,
        entity: Id128,
        fields: BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        write_op_in_tx_explicit(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            kind,
            entity,
            fields,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 同一事务内保存巡检编辑并可选新增一条隐患，避免“主记录已存、隐患失败”的部分保存。
    pub fn save_inspection_edit_with_finding(
        &mut self,
        inspection_id: &str,
        date: &str,
        handling: &str,
        finding: Option<(&str, &str, &str)>,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
        let mut fields = fields_of(&[
            ("id", inspection_id),
            ("date", date),
            ("handling", handling),
        ]);
        fields.insert("edit".into(), Value::Bool(true));
        write_op_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            EntityKind::Inspection,
            inspection_id,
            fields,
        )?;
        if let Some((id, system, desc)) = finding {
            let mut f = fields_of(&[
                ("id", id),
                ("inspection_id", inspection_id),
                ("system", system),
                ("desc", desc),
            ]);
            f.insert("deleted".into(), Value::Bool(false));
            write_op_in_tx(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                EntityKind::Finding,
                id,
                f,
            )?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 同一事务内保存走访编辑并可选新增一条问题。
    pub fn save_tenant_visit_edit_with_issue(
        &mut self,
        visit_id: &str,
        date: &str,
        status: &str,
        advice: &str,
        issue: Option<(&str, &str)>,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
        let mut fields = fields_of(&[
            ("id", visit_id),
            ("date", date),
            ("status", status),
            ("advice", advice),
        ]);
        fields.insert("edit".into(), Value::Bool(true));
        write_op_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            EntityKind::TenantVisit,
            visit_id,
            fields,
        )?;
        if let Some((id, desc)) = issue {
            let mut f = fields_of(&[("id", id), ("visit_id", visit_id), ("desc", desc)]);
            f.insert("deleted".into(), Value::Bool(false));
            write_op_in_tx(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                EntityKind::TenantIssue,
                id,
                f,
            )?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn all_inspections_extra(&self) -> Result<Vec<InspectionEntry>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.id, e.project, e.building, e.month, e.date, e.handling FROM inspection_extra e LEFT JOIN inspection_tombstone m ON m.id = e.id WHERE m.id IS NULL ORDER BY e.date DESC, e.building, e.id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(InspectionEntry {
                    id: row.get(0)?,
                    project: row.get(1)?,
                    building: row.get(2)?,
                    month: row.get(3)?,
                    date: row.get(4)?,
                    handling: row.get(5)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 带稳定项目/楼栋 ID 的新增巡检列表。
    pub fn all_inspections_extra_refs(&self) -> Result<Vec<InspectionRecord>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.id, e.project, e.building, e.month, e.date, e.handling, e.project_id, e.building_id FROM inspection_extra e LEFT JOIN inspection_tombstone m ON m.id = e.id WHERE m.id IS NULL ORDER BY e.date DESC, e.building, e.id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(InspectionRecord {
                    entry: InspectionEntry {
                        id: row.get(0)?,
                        project: row.get(1)?,
                        building: row.get(2)?,
                        month: row.get(3)?,
                        date: row.get(4)?,
                        handling: row.get(5)?,
                    },
                    project_id: row.get(6)?,
                    building_id: row.get(7)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn add_inspection(&mut self, entry: &InspectionEntry) -> Result<(), String> {
        self.add_inspection_with_building(entry, &entry.project, None)
    }

    /// 同一事务内新增巡检，并在需要时一并写入新楼栋实体（避免重启后楼栋消失或只写一半）。
    pub fn add_inspection_with_building(
        &mut self,
        entry: &InspectionEntry,
        project_id: &str,
        new_building: Option<&str>,
    ) -> Result<(), String> {
        let project_canonical = canonical_project_ref(project_id);
        let building_id = Id128::derive("building", &[project_id, &entry.building]).to_hex();
        let new_building_owned = new_building.map(|name| {
            (
                Id128::derive("building", &[project_id, name]).to_hex(),
                name.to_string(),
            )
        });
        self.add_inspection_with_refs(
            entry,
            &project_canonical,
            &building_id,
            new_building_owned
                .as_ref()
                .map(|(id, name)| (id.as_str(), name.as_str())),
        )
    }

    /// 新增巡检（同事务可选新建楼栋）；所有引用一律使用稳定 UUID。
    pub fn add_inspection_with_refs(
        &mut self,
        entry: &InspectionEntry,
        project_id: &str,
        building_id: &str,
        new_building: Option<(&str, &str)>,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        add_inspection_with_refs_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            entry,
            project_id,
            building_id,
            new_building,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 新建巡检单事务原子保存：refs（可选新楼栋）与 full（日期/处理/系统/异常）只开一个 BEGIN IMMEDIATE。
    /// 任一步失败整笔回滚，不留空壳巡检；entry 内须带好新巡检 id 与基础字段。
    pub fn save_new_inspection_atomic(
        &mut self,
        entry: &InspectionEntry,
        project_id: &str,
        building_id: &str,
        new_building: Option<(&str, &str)>,
        extra_dates: &str,
        systems_json: Option<&str>,
        findings: &[FindingSave],
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        add_inspection_with_refs_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            entry,
            project_id,
            building_id,
            new_building,
            &mut heads,
        )?;
        save_inspection_full_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            &entry.id,
            &entry.date,
            &entry.handling,
            extra_dates,
            systems_json,
            findings,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 一致性快照：先 `VACUUM INTO` 到同目录 `.tmp` 文件，落盘 `sync_all` 后原子改名，避免中途失败破坏已有快照。
    /// 迁移前自动留底：写到 `db 所在目录/backups/pre-migrate/pre_migrate_v{旧}_to_v{新}_{时间戳}.db`，
    /// 写成功且确认非空后清理目录下最旧的同类快照，只保留最近 3 份（绝不碰其它目录/文件）。
    fn backup_before_migrate(&self, old_version: i64) -> Result<(), String> {
        let parent = self
            .db_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let dir = parent.join("backups").join("pre-migrate");
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("数据库升级前自动备份失败（未改动原数据库）：创建备份目录失败：{e}"))?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut target = dir.join(format!("pre_migrate_v{old_version}_to_v{SCHEMA_VERSION}_{now}.db"));
        let mut seq = 1u32;
        while target.exists() {
            target = dir.join(format!(
                "pre_migrate_v{old_version}_to_v{SCHEMA_VERSION}_{now}_{seq}.db"
            ));
            seq += 1;
        }

        self.backup_snapshot(&target)
            .map_err(|e| format!("数据库升级前自动备份失败（未改动原数据库）：{e}"))?;
        let ok_nonempty = std::fs::metadata(&target)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if !ok_nonempty {
            return Err("数据库升级前自动备份失败（未改动原数据库）：备份文件不存在或为空".to_string());
        }

        // 只保留最近 3 份：按修改时间升序（同时间按文件名升序）删最旧，严格限定本目录的 pre_migrate_v*_to_v*.db。
        let mut existing: Vec<(std::time::SystemTime, String, std::path::PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("pre_migrate_v")
                    || !name.contains("_to_v")
                    || !name.ends_with(".db")
                {
                    continue;
                }
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                existing.push((mtime, name, p));
            }
        }
        existing.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let excess = existing.len().saturating_sub(3);
        for (_, _, old_path) in existing.into_iter().take(excess) {
            let _ = std::fs::remove_file(old_path);
        }
        Ok(())
    }

    pub fn backup_snapshot(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("创建快照目录失败：{e}"))?;
            }
        }
        let tmp = path.with_extension("db.tmp");
        if tmp.exists() {
            let _ = std::fs::remove_file(&tmp);
        }
        let target = tmp.to_string_lossy().replace('\\', "/");
        let write_res = (|| -> Result<(), String> {
            self.conn
                .execute("VACUUM INTO ?1", params![target])
                .map_err(|e| format!("数据库快照失败：{}", db_err(e)))?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tmp)
                .map_err(|e| format!("打开临时快照失败：{e}"))?;
            file.sync_all()
                .map_err(|e| format!("快照落盘失败：{e}"))?;
            drop(file);
            std::fs::rename(&tmp, path).map_err(|e| format!("保存快照失败：{e}"))?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    pub fn all_tenant_visits_extra(&self) -> Result<Vec<TenantVisitEntry>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.id, e.project, e.tenant, e.month, e.date, e.status, e.advice FROM tenant_visit_extra e LEFT JOIN tenant_visit_tombstone m ON m.id = e.id WHERE m.id IS NULL ORDER BY e.date DESC, e.tenant, e.id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(TenantVisitEntry {
                    id: row.get(0)?,
                    project: row.get(1)?,
                    tenant: row.get(2)?,
                    month: row.get(3)?,
                    date: row.get(4)?,
                    status: row.get(5)?,
                    advice: row.get(6)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 带稳定项目/承租单位 ID 的新增走访列表。
    pub fn all_tenant_visits_extra_refs(&self) -> Result<Vec<TenantVisitRecord>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.id, e.project, e.tenant, e.month, e.date, e.status, e.advice, e.project_id, e.tenant_id FROM tenant_visit_extra e LEFT JOIN tenant_visit_tombstone m ON m.id = e.id WHERE m.id IS NULL ORDER BY e.date DESC, e.tenant, e.id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(TenantVisitRecord {
                    entry: TenantVisitEntry {
                        id: row.get(0)?,
                        project: row.get(1)?,
                        tenant: row.get(2)?,
                        month: row.get(3)?,
                        date: row.get(4)?,
                        status: row.get(5)?,
                        advice: row.get(6)?,
                    },
                    project_id: row.get(7)?,
                    tenant_id: row.get(8)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn add_tenant_visit(&mut self, entry: &TenantVisitEntry) -> Result<(), String> {
        let project_id = canonical_project_ref(&entry.project);
        let tenant_id = Id128::derive("tenant", &[&entry.project, &entry.tenant]).to_hex();
        self.add_tenant_visit_refs(entry, &project_id, &tenant_id)
    }

    /// 新增走访，项目与承租单位引用一律使用稳定 UUID。
    pub fn add_tenant_visit_refs(
        &mut self,
        entry: &TenantVisitEntry,
        project_id: &str,
        tenant_id: &str,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        add_tenant_visit_refs_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            entry,
            project_id,
            tenant_id,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 新建走访单事务原子保存：refs 与 full（含整改建议来源与问题项）只开一个 BEGIN IMMEDIATE。
    pub fn save_new_tenant_visit_atomic(
        &mut self,
        entry: &TenantVisitEntry,
        project_id: &str,
        tenant_id: &str,
        advice_src: &str,
        issues: &[IssueSave],
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        add_tenant_visit_refs_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            entry,
            project_id,
            tenant_id,
            &mut heads,
        )?;
        save_tenant_visit_full_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            &entry.id,
            &entry.date,
            &entry.status,
            &entry.advice,
            advice_src,
            issues,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn all_tenant_visit_edits(&self) -> Result<BTreeMap<String, (String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.visit_id, e.date, e.status, e.advice FROM tenant_visit_edit e LEFT JOIN tenant_visit_tombstone m ON m.id = e.visit_id WHERE m.id IS NULL")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    pub fn save_tenant_visit_edit(
        &mut self,
        visit_id: &str,
        date: &str,
        status: &str,
        advice: &str,
    ) -> Result<(), String> {
        let mut fields = fields_of(&[
            ("id", visit_id),
            ("date", date),
            ("status", status),
            ("advice", advice),
        ]);
        fields.insert("edit".into(), Value::Bool(true));
        self.write_op(EntityKind::TenantVisit, visit_id, fields)
    }

    /// 已软删除巡检的墓碑 ID（其子表记录保留在库中，查询按此表过滤）。
    pub fn all_inspection_tombstones(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM inspection_tombstone ORDER BY id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 已软删除承租走访的墓碑 ID（其子表记录保留在库中，查询按此表过滤）。
    pub fn all_tenant_visit_tombstones(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM tenant_visit_tombstone ORDER BY id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn all_tenant_issues_extra(&self) -> Result<Vec<(String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.visit_id, t.desc
                 FROM tenant_issue_extra t
                 LEFT JOIN tenant_visit_tombstone m ON m.id = t.visit_id
                 WHERE t.deleted = 0 AND m.id IS NULL
                 ORDER BY t.created_at, t.id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn add_tenant_issue(&mut self, id: &str, visit_id: &str, desc: &str) -> Result<(), String> {
        let mut fields = fields_of(&[("id", id), ("visit_id", visit_id), ("desc", desc)]);
        fields.insert("deleted".into(), Value::Bool(false));
        self.write_op(EntityKind::TenantIssue, id, fields)
    }

    pub fn delete_tenant_visit(&mut self, id: &str) -> Result<(), String> {
        let mut fields = fields_of(&[("id", id)]);
        fields.insert("deleted".into(), Value::Bool(true));
        self.write_op(EntityKind::TenantVisit, id, fields)
    }

    pub fn delete_manual_ledger(&mut self, id: &str) -> Result<(), String> {
        let mut fields = fields_of(&[("id", id)]);
        fields.insert("deleted".into(), Value::Bool(true));
        self.write_op(EntityKind::LedgerManual, id, fields)
    }

    pub fn delete_inspection(&mut self, id: &str) -> Result<(), String> {
        let mut fields = fields_of(&[("id", id)]);
        fields.insert("deleted".into(), Value::Bool(true));
        self.write_op(EntityKind::Inspection, id, fields)
    }

    pub fn all_findings_extra(&self) -> Result<Vec<(String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.inspection_id, f.system, f.desc
                 FROM finding_extra f
                 LEFT JOIN inspection_tombstone m ON m.id = f.inspection_id
                 WHERE f.deleted = 0 AND m.id IS NULL
                 ORDER BY f.created_at, f.id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 已删除的异常项（父巡检整单删除下的子项，或父巡检仍在但单条异常被移除），供台账保留「源已删除」追溯行。
    /// 返回 (finding_id, inspection_id, system, desc, project, building, month, date)。
    pub fn deleted_findings_for_ledger(
        &self,
    ) -> Result<Vec<(String, String, String, String, String, String, String, String)>, String> {
        type Row8 = (String, String, String, String, String, String, String, String);
        let mut by_id = BTreeMap::<String, Row8>::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT f.id, f.inspection_id, f.system, f.desc,
                            e.project, e.building, e.month, e.date
                     FROM finding_extra f
                     LEFT JOIN inspection_tombstone m ON m.id = f.inspection_id
                     LEFT JOIN inspection_extra e ON e.id = f.inspection_id
                     WHERE f.deleted = 1 OR m.id IS NOT NULL
                     ORDER BY f.created_at, f.id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let item = row.map_err(db_err)?;
                by_id.entry(item.0.clone()).or_insert(item);
            }
        }
        // 基线覆盖项（overlay=1）删除时落在 finding_overlay，不在 finding_extra，也要能追溯。
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT f.id, f.inspection_id, f.system, f.desc,
                            e.project, e.building, e.month, e.date
                     FROM finding_overlay f
                     LEFT JOIN inspection_tombstone m ON m.id = f.inspection_id
                     LEFT JOIN inspection_extra e ON e.id = f.inspection_id
                     WHERE f.deleted = 1 OR m.id IS NOT NULL
                     ORDER BY f.updated_at, f.id",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let item = row.map_err(db_err)?;
                by_id.entry(item.0.clone()).or_insert(item);
            }
        }
        Ok(by_id.into_values().collect())
    }

    /// 已删除的问题项（父走访整单删除或单条被移除），供台账追溯。
    /// 返回 (issue_id, visit_id, desc, project, tenant, month, date)。
    pub fn deleted_issues_for_ledger(
        &self,
    ) -> Result<Vec<(String, String, String, String, String, String, String)>, String> {
        type Row7 = (String, String, String, String, String, String, String);
        let mut by_id = BTreeMap::<String, Row7>::new();
        for sql in [
            "SELECT t.id, t.visit_id, t.desc,
                    e.project, e.tenant, e.month, e.date
             FROM tenant_issue_extra t
             LEFT JOIN tenant_visit_tombstone m ON m.id = t.visit_id
             LEFT JOIN tenant_visit_extra e ON e.id = t.visit_id
             WHERE t.deleted = 1 OR m.id IS NOT NULL
             ORDER BY t.created_at, t.id",
            "SELECT t.id, t.visit_id, t.desc,
                    e.project, e.tenant, e.month, e.date
             FROM tenant_issue_overlay t
             LEFT JOIN tenant_visit_tombstone m ON m.id = t.visit_id
             LEFT JOIN tenant_visit_extra e ON e.id = t.visit_id
             WHERE t.deleted = 1 OR m.id IS NOT NULL
             ORDER BY t.updated_at, t.id",
        ] {
            let mut stmt = self.conn.prepare(sql).map_err(db_err)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    ))
                })
                .map_err(db_err)?;
            for row in rows {
                let item = row.map_err(db_err)?;
                by_id.entry(item.0.clone()).or_insert(item);
            }
        }
        Ok(by_id.into_values().collect())
    }

    pub fn add_finding(&mut self, id: &str, inspection_id: &str, system: &str, desc: &str) -> Result<(), String> {
        let mut fields = fields_of(&[
            ("id", id),
            ("inspection_id", inspection_id),
            ("system", system),
            ("desc", desc),
        ]);
        fields.insert("deleted".into(), Value::Bool(false));
        self.write_op(EntityKind::Finding, id, fields)
    }

    pub fn all_inspection_edits(&self) -> Result<BTreeMap<String, (String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.inspection_id, e.date, e.handling FROM inspection_edit e LEFT JOIN inspection_tombstone m ON m.id = e.inspection_id WHERE m.id IS NULL")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, value) = row.map_err(db_err)?;
            out.insert(key, value);
        }
        Ok(out)
    }

    /// 一条巡检异常项的保存意图：overlay=true 表示覆盖导入基线（含删除）；false 表示新增。
    pub fn save_inspection_full(
        &mut self,
        inspection_id: &str,
        date: &str,
        handling: &str,
        extra_dates: &str,
        systems_json: Option<&str>,
        findings: &[FindingSave],
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        save_inspection_full_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            inspection_id,
            date,
            handling,
            extra_dates,
            systems_json,
            findings,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    /// 巡检编辑（含补测日期）。
    pub fn all_inspection_edits_full(
        &self,
    ) -> Result<BTreeMap<String, (String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.inspection_id, e.date, e.handling, e.extra_dates FROM inspection_edit e LEFT JOIN inspection_tombstone m ON m.id = e.inspection_id WHERE m.id IS NULL")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// 巡检系统清单覆盖：inspection_id → systems_json（过滤已软删除巡检）。
    pub fn all_inspection_systems_edits(&self) -> Result<BTreeMap<String, String>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT e.inspection_id, e.systems_json
                 FROM inspection_systems_edit e
                 LEFT JOIN inspection_tombstone m ON m.id = e.inspection_id
                 WHERE m.id IS NULL",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// 新增异常项（带 id；过滤已软删除巡检）。
    pub fn all_findings_extra_full(&self) -> Result<Vec<(String, String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.id, f.inspection_id, f.system, f.desc
                 FROM finding_extra f
                 LEFT JOIN inspection_tombstone m ON m.id = f.inspection_id
                 WHERE f.deleted = 0 AND m.id IS NULL
                 ORDER BY f.created_at, f.id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 异常项覆盖：id → (inspection_id, system, desc, deleted)（过滤已软删除巡检）。
    pub fn all_finding_overlays(
        &self,
    ) -> Result<BTreeMap<String, (String, String, String, bool)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT f.id, f.inspection_id, f.system, f.desc, f.deleted
                 FROM finding_overlay f
                 LEFT JOIN inspection_tombstone m ON m.id = f.inspection_id
                 WHERE m.id IS NULL",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)? != 0,
                    ),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// 承租走访编辑（含整改建议来源）。
    pub fn all_tenant_visit_edits_full(
        &self,
    ) -> Result<BTreeMap<String, (String, String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT e.visit_id, e.date, e.status, e.advice, e.advice_src FROM tenant_visit_edit e LEFT JOIN tenant_visit_tombstone m ON m.id = e.visit_id WHERE m.id IS NULL")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// 新增走访问题项（带 id；过滤已软删除走访）。
    pub fn all_tenant_issues_extra_full(&self) -> Result<Vec<(String, String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.id, t.visit_id, t.desc
                 FROM tenant_issue_extra t
                 LEFT JOIN tenant_visit_tombstone m ON m.id = t.visit_id
                 WHERE t.deleted = 0 AND m.id IS NULL
                 ORDER BY t.created_at, t.id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 走访问题项覆盖：id → (visit_id, desc, deleted)（过滤已软删除走访）。
    pub fn all_tenant_issue_overlays(
        &self,
    ) -> Result<BTreeMap<String, (String, String, bool)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.id, t.visit_id, t.desc, t.deleted
                 FROM tenant_issue_overlay t
                 LEFT JOIN tenant_visit_tombstone m ON m.id = t.visit_id
                 WHERE m.id IS NULL",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, i64>(3)? != 0),
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (k, v) = row.map_err(db_err)?;
            out.insert(k, v);
        }
        Ok(out)
    }

    pub fn save_tenant_visit_full(
        &mut self,
        visit_id: &str,
        date: &str,
        status: &str,
        advice: &str,
        advice_src: &str,
        issues: &[IssueSave],
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        save_tenant_visit_full_in_tx(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            visit_id,
            date,
            status,
            advice,
            advice_src,
            issues,
            &mut heads,
        )?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    pub fn save_inspection_edit(
        &mut self,
        inspection_id: &str,
        date: &str,
        handling: &str,
    ) -> Result<(), String> {
        let mut fields = fields_of(&[
            ("id", inspection_id),
            ("date", date),
            ("handling", handling),
        ]);
        fields.insert("edit".into(), Value::Bool(true));
        self.write_op(EntityKind::Inspection, inspection_id, fields)
    }

    pub fn all_ledger_edits(&self) -> Result<BTreeMap<String, LedgerEdit>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT source_key, remark, repairer, close_date FROM ledger_edit")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    LedgerEdit {
                        remark: row.get(1)?,
                        repairer: row.get(2)?,
                        close_date: row.get(3)?,
                    },
                ))
            })
            .map_err(db_err)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (key, edit) = row.map_err(db_err)?;
            out.insert(key, edit);
        }
        Ok(out)
    }

    pub fn ledger_edit(&self, source_key: &str) -> Result<Option<LedgerEdit>, String> {
        self.conn
            .query_row(
                "SELECT remark, repairer, close_date FROM ledger_edit WHERE source_key = ?1",
                params![source_key],
                |row| {
                    Ok(LedgerEdit {
                        remark: row.get(0)?,
                        repairer: row.get(1)?,
                        close_date: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    pub fn all_manual_ledger(&self) -> Result<Vec<ManualLedger>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, project, building, month, system, desc, found_date FROM ledger_manual_extra ORDER BY month DESC, building, id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ManualLedger {
                    id: row.get(0)?,
                    project: row.get(1)?,
                    building: row.get(2)?,
                    month: row.get(3)?,
                    system: row.get(4)?,
                    desc: row.get(5)?,
                    found_date: row.get(6)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 已删除手工台账的墓碑 ID（含导入基线里被删除的行）。
    pub fn all_manual_ledger_tombstones(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM manual_ledger_tombstone ORDER BY id")
            .map_err(db_err)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    fn normalize_photo_hash(hash: &str) -> Result<String, String> {
        let hash = hash.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("照片哈希格式无效".to_string());
        }
        Ok(hash)
    }

    fn normalize_photo_path(path: &str) -> String {
        path.trim().replace('\\', "/").trim_start_matches('/').to_string()
    }

    fn photo_tombstone_entity(path: &str, hash: &str) -> Id128 {
        if path.is_empty() {
            Id128::derive(EntityKind::PhotoTombstone.tag(), &[hash])
        } else {
            Id128::derive(EntityKind::PhotoTombstone.tag(), &[path, hash])
        }
    }

    /// 记录照片删除墓碑（经操作日志签名并投影），随后由照片同步阻止它从对端复活。
    pub fn tombstone_photo(&mut self, hash: &str) -> Result<(), String> {
        self.tombstone_photo_at("", hash)
    }

    /// 撤销照片删除墓碑（界面重新导入同一张照片时调用）。
    pub fn revive_photo(&mut self, hash: &str) -> Result<(), String> {
        self.revive_photo_at("", hash)
    }

    /// 按相对路径记录照片删除墓碑（path 相对 photos 根目录，统一 `/` 分隔），只删除该路径对应照片。
    pub fn tombstone_photo_at(&mut self, path: &str, hash: &str) -> Result<(), String> {
        let path = Self::normalize_photo_path(path);
        let hash = Self::normalize_photo_hash(hash)?;
        let entity = Self::photo_tombstone_entity(&path, &hash);
        let mut fields = fields_of(&[("hash", hash.as_str()), ("path", path.as_str())]);
        fields.insert("deleted".into(), Value::Bool(true));
        self.write_op_entity(EntityKind::PhotoTombstone, entity, fields)
    }

    /// 按相对路径撤销照片删除墓碑。
    pub fn revive_photo_at(&mut self, path: &str, hash: &str) -> Result<(), String> {
        let path = Self::normalize_photo_path(path);
        let hash = Self::normalize_photo_hash(hash)?;
        let entity = Self::photo_tombstone_entity(&path, &hash);
        let mut fields = fields_of(&[("hash", hash.as_str()), ("path", path.as_str())]);
        fields.insert("deleted".into(), Value::Bool(false));
        self.write_op_entity(EntityKind::PhotoTombstone, entity, fields)
    }

    /// 当前有效的照片删除墓碑哈希（小写十六进制）。
    pub fn photo_tombstones(&self) -> Result<std::collections::BTreeSet<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT hash FROM photo_tombstone ORDER BY hash")
            .map_err(db_err)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(db_err)?;
        let mut out = std::collections::BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 当前有效的照片删除墓碑 `(path, hash)` 集合（旧无路径墓碑的 `path` 为空串）。
    pub fn photo_tombstones_with_path(&self) -> Result<BTreeSet<(String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, hash FROM photo_tombstone ORDER BY path, hash")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(db_err)?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 精确判断某 (path, hash) 墓碑是否存在（path='' 即查全局旧墓碑）：走主键 (hash, path) 索引点查，
    /// 替代上传/撤销路径上「全表拉回所有墓碑再线性查找」的 O(N) 开销。
    pub fn has_photo_tombstone(&self, path: &str, hash: &str) -> Result<bool, String> {
        let path = Self::normalize_photo_path(path);
        let hash = Self::normalize_photo_hash(hash)?;
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(1) FROM photo_tombstone WHERE hash = ?1 AND path = ?2",
            params![hash, path],
            |r| r.get(0),
        ).map_err(db_err)?;
        Ok(n > 0)
    }

    /// 带项目稳定 ID 的手工台账列表。
    pub fn all_manual_ledger_records(&self) -> Result<Vec<ManualLedgerRecord>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, project, building, month, system, desc, found_date, project_id FROM ledger_manual_extra ORDER BY month DESC, building, id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ManualLedgerRecord {
                    entry: ManualLedger {
                        id: row.get(0)?,
                        project: row.get(1)?,
                        building: row.get(2)?,
                        month: row.get(3)?,
                        system: row.get(4)?,
                        desc: row.get(5)?,
                        found_date: row.get(6)?,
                    },
                    project_id: row.get(7)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 回填旧记录的稳定引用 ID（只补空列，重复执行安全）。
    pub fn backfill_identity_refs(
        &mut self,
        inspections: &[(String, String, String)],
        visits: &[(String, String, String)],
        manual: &[(String, String)],
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut changed = 0usize;
        for (id, project_id, building_id) in inspections {
            changed += tx
                .execute(
                    "UPDATE inspection_extra SET
                        project_id = CASE WHEN project_id = '' THEN ?2 ELSE project_id END,
                        building_id = CASE WHEN building_id = '' THEN ?3 ELSE building_id END
                     WHERE id = ?1 AND (project_id = '' OR building_id = '')",
                    params![id, project_id, building_id],
                )
                .map_err(db_err)?;
        }
        for (id, project_id, tenant_id) in visits {
            changed += tx
                .execute(
                    "UPDATE tenant_visit_extra SET
                        project_id = CASE WHEN project_id = '' THEN ?2 ELSE project_id END,
                        tenant_id = CASE WHEN tenant_id = '' THEN ?3 ELSE tenant_id END
                     WHERE id = ?1 AND (project_id = '' OR tenant_id = '')",
                    params![id, project_id, tenant_id],
                )
                .map_err(db_err)?;
        }
        for (id, project_id) in manual {
            changed += tx
                .execute(
                    "UPDATE ledger_manual_extra SET project_id = ?2 WHERE id = ?1 AND project_id = ''",
                    params![id, project_id],
                )
                .map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(changed)
    }

    /// 写入/更新楼栋实体（新增、改名、配置系统、删除），使用稳定 UUID。
    pub fn save_building_entity(
        &mut self,
        id: &str,
        project_id: &str,
        name: &str,
        systems: &[String],
        deleted: bool,
    ) -> Result<(), String> {
        let entity = Id128::from_hex(id).map_err(|_| "楼栋 ID 无效".to_string())?;
        let mut fields = fields_of(&[
            ("id", id),
            ("project_id", project_id),
            ("name", name),
            ("systems", &systems.join("\n")),
        ]);
        fields.insert("deleted".into(), Value::Bool(deleted));
        self.write_op_entity(EntityKind::Building, entity, fields)
    }

    /// 旧签名兼容：按旧规则确定性派生楼栋 UUID。
    pub fn save_building(
        &mut self,
        project_id: &str,
        name: &str,
        systems: &[String],
        deleted: bool,
    ) -> Result<(), String> {
        let canonical_project = canonical_project_ref(project_id);
        let id = Id128::derive("building", &[project_id, name]).to_hex();
        self.save_building_entity(&id, &canonical_project, name, systems, deleted)
    }

    /// 写入/更新承租单位实体（新增、改名、删除），使用稳定 UUID。
    pub fn save_tenant_entity(
        &mut self,
        id: &str,
        project_id: &str,
        name: &str,
        deleted: bool,
    ) -> Result<(), String> {
        let entity = Id128::from_hex(id).map_err(|_| "承租单位 ID 无效".to_string())?;
        let mut fields = fields_of(&[
            ("id", id),
            ("project_id", project_id),
            ("name", name),
        ]);
        fields.insert("deleted".into(), Value::Bool(deleted));
        self.write_op_entity(EntityKind::Tenant, entity, fields)
    }

    /// 旧签名兼容：按旧规则确定性派生承租单位 UUID。
    pub fn save_tenant(
        &mut self,
        project_id: &str,
        name: &str,
        deleted: bool,
    ) -> Result<(), String> {
        let canonical_project = canonical_project_ref(project_id);
        let id = Id128::derive("tenant", &[project_id, name]).to_hex();
        self.save_tenant_entity(&id, &canonical_project, name, deleted)
    }

    /// 词库是否被本机编辑过（含「主动清空」的墓碑行）。
    ///
    /// 用于区分「从没编辑过 → 用导入基线」与「用户清空过 → 就该是空」：
    /// `library_edit` 里某 kind 只要有任何行（正常行或墓碑行 `is_empty = 1`）就算编辑过。
    pub fn library_touched(&self, kind: &str) -> Result<bool, String> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM library_edit WHERE kind = ?1",
                params![kind],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        Ok(n > 0)
    }

    /// 读词库快照：kind = "problem"（短语+建议）或 "note"（备注常用语）。
    pub fn library_get(&self, kind: &str) -> Result<Vec<(String, String)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT phrase, advice FROM library_edit
                 WHERE kind = ?1 AND is_empty = 0 ORDER BY position",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![kind], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 整表替换词库（保留顺序）：调用方负责先算好完整列表。
    pub fn library_replace(&mut self, kind: &str, items: &[(String, String)]) -> Result<(), String> {
        // 整表替换走 Op：词库按 kind 分成一条实体（与旧版一致，全项目共用一份），
        // 字段里带完整有序列表。这样词库会随操作日志同步到已配对设备。
        // 必须显式写 reset="0"：字段级合并会保留旧值，若之前做过「恢复内置」，残留的 reset=1
        // 会让后续正常保存也被当成恢复内置，重启后新词条消失。
        // 词库整表编码进单个 "items" 字段，写入前先估算编码体积：预留其它字段与 Op 头/签名余量
        // （2 KB）后仍超 MAX_OP_RECORD_BYTES 时，提前给出词库专属可读提示。
        let encoded_items = encode_library_items(items);
        if encoded_items.len().saturating_add(2048) > MAX_OP_RECORD_BYTES {
            return Err("词库内容过大，请分批减少词条或缩短建议文字（单条修改上限约 1.8MB）".into());
        }
        let mut fields = fields_of(&[
            ("kind", kind),
            ("items", &encoded_items),
            ("reset", "0"),
        ]);
        // 用户主动清空时写墓碑：投影重建保留一行 `is_empty = 1` 标记「已清空」，
        // 重新加载时才不会又把导入基线塞回来（与「从没编辑过」区分开）。
        fields.insert("deleted".into(), Value::Bool(items.is_empty()));
        self.write_op(EntityKind::Library, kind, fields)
    }

    /// 需要补写 Op 的词库 kind 及其字段；只包含本机确实编辑过的 kind。
    fn library_ops_pending(&self) -> Result<Vec<(String, BTreeMap<String, Value>)>, String> {
        let mut out = Vec::new();
        for kind in ["problem", "note"] {
            if !self.library_touched(kind)? {
                continue;
            }
            let items = self.library_get(kind)?;
            let mut fields = fields_of(&[
                ("kind", kind),
                ("items", &encode_library_items(&items)),
                ("reset", "0"),
            ]);
            fields.insert("deleted".into(), Value::Bool(items.is_empty()));
            out.push((kind.to_string(), fields));
        }
        Ok(out)
    }

    /// 全部楼栋实体（含已删除墓碑），按稳定 UUID 标识。
    pub fn all_building_entities(&self) -> Result<Vec<BuildingEntity>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, project_id, name, systems, deleted FROM building_entity ORDER BY name, id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(BuildingEntity {
                    id: row.get(0)?,
                    project_id: row.get(1)?,
                    name: row.get(2)?,
                    systems: row.get(3)?,
                    deleted: row.get::<_, i64>(4)? != 0,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 全部承租单位实体（含已删除墓碑），按稳定 UUID 标识。
    pub fn all_tenant_entities(&self) -> Result<Vec<TenantEntity>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, project_id, name, deleted FROM tenant_entity ORDER BY name, id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(TenantEntity {
                    id: row.get(0)?,
                    project_id: row.get(1)?,
                    name: row.get(2)?,
                    deleted: row.get::<_, i64>(3)? != 0,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 兼容视图：楼栋实体 → (project_id, name, systems, deleted)。
    pub fn all_building_edits(
        &self,
    ) -> Result<Vec<(String, String, String, bool)>, String> {
        Ok(self
            .all_building_entities()?
            .into_iter()
            .map(|row| (row.project_id, row.name, row.systems, row.deleted))
            .collect())
    }

    /// 兼容视图：承租单位实体 → (project_id, name, deleted)。
    pub fn all_tenant_edits(&self) -> Result<Vec<(String, String, bool)>, String> {
        Ok(self
            .all_tenant_entities()?
            .into_iter()
            .map(|row| (row.project_id, row.name, row.deleted))
            .collect())
    }

    /// 保存项目「忽略名单」（月份 → 忽略的楼栋/承租单位名单）。
    /// 与旧版一致：只影响统计与报告，记录和照片原样保留。
    pub fn save_project_ignored(&mut self, project: &str, ignored: &str) -> Result<(), String> {
        self.save_project_ignored_both(project, ignored, "")
    }

    pub fn save_project_ignored_both(
        &mut self,
        project: &str,
        ignored_buildings: &str,
        ignored_tenants: &str,
    ) -> Result<(), String> {
        let (entity, id, legacy) = project_entity_ref(project);
        let mut fields = fields_of(&[
            ("id", &id),
            ("ignored_months", ignored_buildings),
            ("ignored_tenants", ignored_tenants),
        ]);
        if !legacy.is_empty() {
            fields.insert("project_key".into(), Value::text(&legacy));
        }
        self.write_op_entity(EntityKind::Project, entity, fields)
    }

    /// 保存项目基础信息与人员库。
    pub fn save_project_meta(
        &mut self,
        project_key: &str,
        name: &str,
        maint_unit: &str,
        maint_people: &str,
        tech_lead: &str,
        staff: &str,
    ) -> Result<(), String> {
        let (entity, id, legacy) = project_entity_ref(project_key);
        let mut fields = fields_of(&[
            ("id", &id),
            ("name", name),
            ("maint_unit", maint_unit),
            ("maint_people", maint_people),
            ("tech_lead", tech_lead),
            ("staff", staff),
        ]);
        if !legacy.is_empty() {
            fields.insert("project_key".into(), Value::text(&legacy));
        }
        self.write_op_entity(EntityKind::Project, entity, fields)
    }

    /// 保存承租单位自定义排序（单位 UUID 列表，换行分隔）。
    pub fn save_tenant_order(&mut self, project_key: &str, order: &str) -> Result<(), String> {
        let (entity, id, legacy) = project_entity_ref(project_key);
        let mut fields = fields_of(&[("id", &id), ("tenant_order", order)]);
        if !legacy.is_empty() {
            fields.insert("project_key".into(), Value::text(&legacy));
        }
        self.write_op_entity(EntityKind::Project, entity, fields)
    }

    /// 新建项目（只落 project_entity，显式写入 `deleted = false` 以支持删除后重建）。
    pub fn create_project(
        &mut self,
        project_key: &str,
        name: &str,
        maint_unit: &str,
        maint_people: &str,
        tech_lead: &str,
        staff: &str,
    ) -> Result<(), String> {
        let (entity, id, legacy) = project_entity_ref(project_key);
        let mut fields = fields_of(&[
            ("id", &id),
            ("name", name),
            ("maint_unit", maint_unit),
            ("maint_people", maint_people),
            ("tech_lead", tech_lead),
            ("staff", staff),
        ]);
        if !legacy.is_empty() {
            fields.insert("project_key".into(), Value::text(&legacy));
        }
        fields.insert("deleted".into(), Value::Bool(false));
        self.write_op_entity(EntityKind::Project, entity, fields)
    }

    /// 删除/恢复项目。
    pub fn set_project_deleted(&mut self, project_key: &str, deleted: bool) -> Result<(), String> {
        let (entity, id, legacy) = project_entity_ref(project_key);
        let mut fields = fields_of(&[("id", &id)]);
        if !legacy.is_empty() {
            fields.insert("project_key".into(), Value::text(&legacy));
        }
        fields.insert("deleted".into(), Value::Bool(deleted));
        self.write_op_entity(EntityKind::Project, entity, fields)
    }

    /// 全部项目实体行。
    pub fn all_project_edits(&self) -> Result<Vec<ProjectEditRow>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, legacy_key, name, maint_unit, maint_people, tech_lead, staff, ignored_months, ignored_tenants, deleted, tenant_order FROM project_entity")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(ProjectEditRow {
                    key: row.get(0)?,
                    legacy_key: row.get(1)?,
                    name: row.get(2)?,
                    maint_unit: row.get(3)?,
                    maint_people: row.get(4)?,
                    tech_lead: row.get(5)?,
                    staff: row.get(6)?,
                    ignored_months: row.get(7)?,
                    ignored_tenants: row.get(8)?,
                    deleted: row.get::<_, i64>(9)? != 0,
                    tenant_order: row.get(10)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 恢复内置：删掉本机词库覆盖（含「已清空」墓碑），重新回落到导入基线。
    ///
    /// 语义与「用户把词库删空」不同：恢复内置要重新看到内置词条，
    /// 因此写一条把 items 置空且 deleted = true 的 Op 不够——需要显式清掉本机记录。
    pub fn library_reset(&mut self, kind: &str) -> Result<(), String> {
        let mut fields = fields_of(&[("kind", kind), ("items", ""), ("reset", "1")]);
        fields.insert("deleted".into(), Value::Bool(true));
        self.write_op(EntityKind::Library, kind, fields)
    }

    pub fn add_manual_ledger(&mut self, entry: &ManualLedger) -> Result<(), String> {
        let project_id = canonical_project_ref(&entry.project);
        self.add_manual_ledger_refs(entry, &project_id)
    }

    /// 新增手工台账，记录所属项目的稳定 UUID。
    pub fn add_manual_ledger_refs(
        &mut self,
        entry: &ManualLedger,
        project_id: &str,
    ) -> Result<(), String> {
        let mut fields = fields_of(&[
            ("id", entry.id.as_str()),
            ("project", entry.project.as_str()),
            ("building", entry.building.as_str()),
            ("month", entry.month.as_str()),
            ("system", entry.system.as_str()),
            ("desc", entry.desc.as_str()),
            ("found_date", entry.found_date.as_str()),
            ("project_id", project_id),
        ]);
        fields.insert("deleted".into(), Value::Bool(false));
        self.write_op(EntityKind::LedgerManual, &entry.id, fields)
    }

    /// 新增手工台账并同时写入销号/维修人/备注三字段：全部在同一事务内落库，失败整笔回滚不留半条记录。
    pub fn add_manual_ledger_atomic(
        &mut self,
        entry: &ManualLedger,
        project_id: &str,
        edit: &LedgerEdit,
    ) -> Result<(), String> {
        let Self { conn, signer, clock, device, .. } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut fields = fields_of(&[
            ("id", entry.id.as_str()),
            ("project", entry.project.as_str()),
            ("building", entry.building.as_str()),
            ("month", entry.month.as_str()),
            ("system", entry.system.as_str()),
            ("desc", entry.desc.as_str()),
            ("found_date", entry.found_date.as_str()),
            ("project_id", project_id),
        ]);
        fields.insert("deleted".into(), Value::Bool(false));
        write_op_in_tx(&tx, signer.as_deref(), clock, *device, EntityKind::LedgerManual, &entry.id, fields)?;

        let edit_key = format!("manual:{}", entry.id);
        let efields = fields_of(&[
            ("source_key", edit_key.as_str()),
            ("remark", edit.remark.as_str()),
            ("repairer", edit.repairer.as_str()),
            ("close_date", edit.close_date.as_str()),
        ]);
        write_op_in_tx(&tx, signer.as_deref(), clock, *device, EntityKind::LedgerOverride, &edit_key, efields)?;
        tx.commit().map_err(|e| format!("提交手工台账失败：{}", db_err(e)))?;
        Ok(())
    }

    /// 批量新增手工台账（单事务全量提交或整批回滚）：N 条隐患只提交一次事务、写一次 op_log 批次，
    /// 避免逐条 HTTP + 逐条事务 fsync 导致的秒级录入卡顿。返回实际写入条数。
    pub fn add_manual_ledger_batch_atomic(
        &mut self,
        items: &[(ManualLedger, LedgerEdit)],
        project_id: &str,
    ) -> Result<usize, String> {
        if items.is_empty() {
            return Ok(0);
        }
        let Self { conn, signer, clock, device, .. } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        // 事务内共享同一份链头 heads，每条写完原地推进本机链头，不重复扫描 op_log。
        let mut heads = heads_on(&tx)?;
        for (entry, edit) in items {
            let mut fields = fields_of(&[
                ("id", entry.id.as_str()),
                ("project", entry.project.as_str()),
                ("building", entry.building.as_str()),
                ("month", entry.month.as_str()),
                ("system", entry.system.as_str()),
                ("desc", entry.desc.as_str()),
                ("found_date", entry.found_date.as_str()),
                ("project_id", project_id),
            ]);
            fields.insert("deleted".into(), Value::Bool(false));
            let entity = Id128::derive(EntityKind::LedgerManual.tag(), &[entry.id.as_str()]);
            write_op_in_tx_with_heads(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                now_ms(),
                EntityKind::LedgerManual,
                entity,
                fields,
                Some(&mut heads),
            )?;

            let edit_key = format!("manual:{}", entry.id);
            let efields = fields_of(&[
                ("source_key", edit_key.as_str()),
                ("remark", edit.remark.as_str()),
                ("repairer", edit.repairer.as_str()),
                ("close_date", edit.close_date.as_str()),
            ]);
            write_op_in_tx_with_heads(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                now_ms(),
                EntityKind::LedgerOverride,
                Id128::derive(EntityKind::LedgerOverride.tag(), &[edit_key.as_str()]),
                efields,
                Some(&mut heads),
            )?;
        }
        tx.commit().map_err(|e| format!("批量提交手工台账失败：{}", db_err(e)))?;
        Ok(items.len())
    }

    /// 更新手工台账事实字段与三字段：沿用原 id，全量写入 LedgerManual 字段（保证无签名增量投影
    /// 与签名回放投影两条路径结果一致），并与 LedgerOverride 在同一事务落库，ID 与关联不断。
    pub fn update_manual_ledger_atomic(
        &mut self,
        entry: &ManualLedger,
        project_id: &str,
        edit: &LedgerEdit,
    ) -> Result<(), String> {
        let Self { conn, signer, clock, device, .. } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut fields = fields_of(&[
            ("id", entry.id.as_str()),
            ("project", entry.project.as_str()),
            ("building", entry.building.as_str()),
            ("month", entry.month.as_str()),
            ("system", entry.system.as_str()),
            ("desc", entry.desc.as_str()),
            ("found_date", entry.found_date.as_str()),
            ("project_id", project_id),
        ]);
        fields.insert("deleted".into(), Value::Bool(false));
        write_op_in_tx(&tx, signer.as_deref(), clock, *device, EntityKind::LedgerManual, &entry.id, fields)?;

        let edit_key = format!("manual:{}", entry.id);
        let efields = fields_of(&[
            ("source_key", edit_key.as_str()),
            ("remark", edit.remark.as_str()),
            ("repairer", edit.repairer.as_str()),
            ("close_date", edit.close_date.as_str()),
        ]);
        write_op_in_tx(&tx, signer.as_deref(), clock, *device, EntityKind::LedgerOverride, &edit_key, efields)?;
        tx.commit().map_err(|e| format!("提交手工台账修改失败：{}", db_err(e)))?;
        Ok(())
    }

    /// 批量删除手工台账（单事务原子提交）：要么全部写入删除标记并落库，要么整批回滚 0 写入。
    pub fn delete_manual_ledger_batch_atomic(&mut self, ids: &[String]) -> Result<usize, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let Self { conn, signer, clock, device, .. } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        for id in ids {
            let mut fields = fields_of(&[("id", id.as_str())]);
            fields.insert("deleted".into(), Value::Bool(true));
            write_op_in_tx(&tx, signer.as_deref(), clock, *device, EntityKind::LedgerManual, id.as_str(), fields)?;
        }
        tx.commit().map_err(|e| format!("批量删除手工台账提交失败：{}", db_err(e)))?;
        Ok(ids.len())
    }

    pub fn save_ledger_edit(&mut self, source_key: &str, edit: &LedgerEdit) -> Result<(), String> {
        let fields = fields_of(&[
            ("source_key", source_key),
            ("remark", edit.remark.as_str()),
            ("repairer", edit.repairer.as_str()),
            ("close_date", edit.close_date.as_str()),
        ]);
        self.write_op(EntityKind::LedgerOverride, source_key, fields)
    }

    /// 批量保存台账覆盖：全部写在同一事务里，避免中途失败留下改了一半的销号结果。
    pub fn save_ledger_edits_batch(
        &mut self,
        edits: &[(String, LedgerEdit)],
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let mut heads = heads_on(&tx)?;
        for (source_key, edit) in edits {
            let fields = fields_of(&[
                ("source_key", source_key.as_str()),
                ("remark", edit.remark.as_str()),
                ("repairer", edit.repairer.as_str()),
                ("close_date", edit.close_date.as_str()),
            ]);
            write_op_in_tx_with_heads(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                now_ms(),
                EntityKind::LedgerOverride,
                Id128::derive(EntityKind::LedgerOverride.tag(), &[source_key.as_str()]),
                fields,
                Some(&mut heads),
            )?;
        }
        tx.commit().map_err(|e| format!("提交批量销号失败：{}", db_err(e)))?;
        Ok(())
    }

    /// 缓存的中继设备公钥（含已配对 peer 的公钥），用于验证第三方来源的操作签名。
    pub fn device_keys(&self) -> Result<Vec<([u8; 16], [u8; 32])>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT device_id, ed25519_pub FROM peer
                 UNION
                 SELECT device_id, ed25519_pub FROM device_key",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (hex, pubkey) = row.map_err(db_err)?;
            let Some(device) = DeviceId::from_hex(&hex).ok() else {
                continue;
            };
            let Ok(pubkey): Result<[u8; 32], _> = pubkey.try_into() else {
                continue;
            };
            out.push((*device.as_bytes(), pubkey));
        }
        Ok(out)
    }

    /// 保存经校验（device_id 与公钥哈希一致）的第三方设备公钥。
    pub fn upsert_device_key(&mut self, device: &[u8; 16], pubkey: &[u8; 32]) -> Result<(), String> {
        let id = DeviceId::from_bytes(*device);
        self.conn
            .execute(
                "INSERT INTO device_key(device_id, ed25519_pub, updated_at)
                 VALUES(?1, ?2, ?3)
                 ON CONFLICT(device_id) DO UPDATE SET
                    ed25519_pub = excluded.ed25519_pub,
                    updated_at = excluded.updated_at",
                params![id.to_hex(), &pubkey[..], now_ms() as i64],
            )
            .map_err(|e| format!("保存设备公钥失败：{}", db_err(e)))?;
        Ok(())
    }

    /// 已确认转入台账的隔离行 id。
    pub fn all_quarantine_confirmed(&self) -> Result<std::collections::BTreeSet<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT quarantine_id FROM quarantine_confirm")
            .map_err(|e| format!("读取隔离确认记录失败：{}", db_err(e)))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db_err)?;
        let mut out = std::collections::BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 把一条隔离待确认台账转入手工台账，并在同一事务内写入人工字段与确认记录。
    pub fn confirm_quarantine(
        &mut self,
        quarantine_id: &str,
        entry: &ManualLedger,
        edit: &LedgerEdit,
    ) -> Result<(), String> {
        let project_id = canonical_project_ref(&entry.project);
        self.confirm_quarantine_in_project(quarantine_id, entry, edit, &project_id)
    }

    /// 同 `confirm_quarantine`，但显式写入所属项目的稳定 UUID。
    pub fn confirm_quarantine_in_project(
        &mut self,
        quarantine_id: &str,
        entry: &ManualLedger,
        edit: &LedgerEdit,
        project_id: &str,
    ) -> Result<(), String> {
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("开始事务失败：{}", db_err(e)))?;
        let mut heads = heads_on(&tx)?;
        let mut entry_fields = fields_of(&[
            ("id", entry.id.as_str()),
            ("project", entry.project.as_str()),
            ("building", entry.building.as_str()),
            ("month", entry.month.as_str()),
            ("system", entry.system.as_str()),
            ("desc", entry.desc.as_str()),
            ("found_date", entry.found_date.as_str()),
            ("project_id", project_id),
        ]);
        entry_fields.insert("deleted".into(), Value::Bool(false));
        write_op_in_tx_with_heads(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            now_ms(),
            EntityKind::LedgerManual,
            Id128::derive(EntityKind::LedgerManual.tag(), &[&entry.id]),
            entry_fields,
            Some(&mut heads),
        )?;
        let key = format!("manual:{}", entry.id);
        let edit_fields = fields_of(&[
            ("source_key", key.as_str()),
            ("remark", edit.remark.as_str()),
            ("repairer", edit.repairer.as_str()),
            ("close_date", edit.close_date.as_str()),
        ]);
        write_op_in_tx_with_heads(
            &tx,
            signer.as_deref(),
            clock,
            *device,
            now_ms(),
            EntityKind::LedgerOverride,
            Id128::derive(EntityKind::LedgerOverride.tag(), &[&key]),
            edit_fields,
            Some(&mut heads),
        )?;
        tx.execute(
            "INSERT INTO quarantine_confirm(quarantine_id, ledger_id, created_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(quarantine_id) DO UPDATE SET ledger_id = excluded.ledger_id",
            params![quarantine_id, entry.id, now_ms() as i64],
        )
        .map_err(|e| format!("记录隔离确认失败：{}", db_err(e)))?;
        tx.commit().map_err(|e| format!("提交事务失败：{}", db_err(e)))?;
        Ok(())
    }

    /// 未处理的字段级冲突（并发修改同一字段时落败的值）。
    pub fn conflicts(&self) -> Result<Vec<ConflictRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT c.entity_id, c.entity_key, c.kind, c.field,
                        c.winner_value_tag, c.winner_value, c.winner_device, c.winner_seq, c.winner_ms,
                        c.loser_value_tag, c.loser_value, c.loser_device, c.loser_seq, c.loser_ms
                 FROM conflict c
                 LEFT JOIN conflict_resolution r
                   ON r.entity_id = c.entity_id AND r.field = c.field
                  AND r.loser_device = c.loser_device AND r.loser_seq = c.loser_seq
                 WHERE r.entity_id IS NULL
                 ORDER BY c.entity_id, c.field, c.loser_device, c.loser_seq",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |row| {
                let w_tag: i64 = row.get(4)?;
                let w_text: String = row.get(5)?;
                let l_tag: i64 = row.get(9)?;
                let l_text: String = row.get(10)?;
                Ok(ConflictRow {
                    entity_id: row.get(0)?,
                    entity_key: row.get(1)?,
                    kind: row.get(2)?,
                    field: row.get(3)?,
                    winner_value: display_value(w_tag, &w_text),
                    winner_device: row.get(6)?,
                    winner_seq: row.get::<_, i64>(7)? as u64,
                    winner_ms: row.get::<_, i64>(8)? as u64,
                    loser_value: display_value(l_tag, &l_text),
                    loser_device: row.get(11)?,
                    loser_seq: row.get::<_, i64>(12)? as u64,
                    loser_ms: row.get::<_, i64>(13)? as u64,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db_err)?);
        }
        Ok(out)
    }

    /// 未处理冲突条数。
    pub fn conflict_count(&self) -> Result<usize, String> {
        Ok(self.conflicts()?.len())
    }

    /// 处理一条冲突：`adopt = true` 采用落败值（写一条新的签名 Op，因果上覆盖双方），
    /// `adopt = false` 保留当前胜者（只在本机记下不再提示）。
    /// 整个查重、读冲突、写 Op 与写/清处理标记都在同一个 `BEGIN IMMEDIATE` 事务内完成。
    pub fn resolve_conflict(
        &mut self,
        entity_id: &str,
        field: &str,
        loser_device: &str,
        loser_seq: u64,
        adopt: bool,
    ) -> Result<(), String> {
        if adopt && !self.sync_enabled() {
            return Err("同步尚未启用，无法写入冲突处理结果".to_string());
        }
        let Self {
            conn,
            signer,
            clock,
            device,
            ..
        } = self;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let already_resolved: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM conflict_resolution
                 WHERE entity_id = ?1 AND field = ?2 AND loser_device = ?3 AND loser_seq = ?4",
                params![entity_id, field, loser_device, loser_seq as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if already_resolved.is_some() {
            return Err("冲突记录不存在或已处理".to_string());
        }
        let row = tx
            .query_row(
                "SELECT entity_key, kind, loser_value_tag, loser_value FROM conflict
                 WHERE entity_id = ?1 AND field = ?2 AND loser_device = ?3 AND loser_seq = ?4",
                params![entity_id, field, loser_device, loser_seq as i64],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(db_err)?;
        let Some((entity_key, kind_tag, loser_tag, loser_text)) = row else {
            return Err("冲突记录不存在或已处理".to_string());
        };
        if !adopt {
            tx.execute(
                "INSERT INTO conflict_resolution(entity_id, field, loser_device, loser_seq, choice, resolved_at)
                 VALUES(?1,?2,?3,?4,'keep',?5)
                 ON CONFLICT(entity_id, field, loser_device, loser_seq)
                 DO UPDATE SET choice = excluded.choice, resolved_at = excluded.resolved_at",
                params![entity_id, field, loser_device, loser_seq as i64, now_ms() as i64],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            return Ok(());
        }
        let kind = EntityKind::from_tag(&kind_tag)
            .ok_or_else(|| format!("未知实体类型：{kind_tag}"))?;
        if entity_key.is_empty() {
            return Err("冲突记录缺少实体键，无法采用落败值".to_string());
        }
        let decoded_loser = decode_value(loser_tag, &loser_text);
        let mut fields = BTreeMap::new();
        fields.insert(field.to_string(), decoded_loser.clone());
        // 词库是「整表」语义：items / reset / deleted 必须一起变，不能只采纳其中一个字段。
        // 否则对 deleted 冲突点「采用落败值」会提示成功但投影毫无变化（投影只读 items+reset）。
        if kind == EntityKind::Library {
            // 词库是「整表」语义：items / reset / deleted 必须一起变。
            // 落败方的完整意图只存在那条 Op 里（conflict 表只存单字段值），
            // 所以按 loser_device + loser_seq 把原 Op 取出来整组重放，避免「采纳 deleted 却取不到内容」。
            let loser_op: Option<Op> = tx
                .query_row(
                    "SELECT record FROM op_log WHERE device_id = ?1 AND seq = ?2",
                    params![loser_device, loser_seq as i64],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(db_err)?
                .and_then(|bytes| Op::decode_record(&bytes).ok());
            let adopt_fields = if let Some(op) = loser_op {
                op.fields
            } else {
                // 取不到原 Op 时退回单字段语义（至少不报假成功）。
                let kind_name = entity_key.to_string();
                let items = if field == "items" {
                    decode_library_items(&loser_text)
                } else {
                    let mut stmt = tx
                        .prepare(
                            "SELECT phrase, advice FROM library_edit
                             WHERE kind = ?1 AND is_empty = 0 ORDER BY position",
                        )
                        .map_err(db_err)?;
                    let rows = stmt
                        .query_map(params![kind_name.as_str()], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                        .map_err(db_err)?;
                    let mut cur = Vec::new();
                    for row in rows {
                        cur.push(row.map_err(db_err)?);
                    }
                    cur
                };
                let reset_flag = field == "reset"
                    && (decoded_loser.as_bool() == Some(true) || loser_text == "1");
                let deleted_flag = if field == "deleted" {
                    decoded_loser.as_bool().unwrap_or(items.is_empty())
                } else {
                    items.is_empty()
                };
                let mut f = fields_of(&[
                    ("kind", kind_name.as_str()),
                    ("items", &encode_library_items(&items)),
                    ("reset", if reset_flag { "1" } else { "0" }),
                ]);
                f.insert("deleted".into(), Value::Bool(deleted_flag));
                f
            };
            let kind_name = adopt_fields
                .get("kind")
                .and_then(|v| v.as_text())
                .map(|s| s.to_string())
                .unwrap_or_else(|| entity_key.clone());
            write_op_in_tx(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                EntityKind::Library,
                &kind_name,
                adopt_fields,
            )?;
            tx.execute(
                "INSERT INTO conflict_resolution(entity_id, field, loser_device, loser_seq, choice, resolved_at)
                 VALUES(?1,?2,?3,?4,'adopt',?5)
                 ON CONFLICT(entity_id, field, loser_device, loser_seq)
                 DO UPDATE SET choice = excluded.choice, resolved_at = excluded.resolved_at",
                params![entity_id, field, loser_device, loser_seq as i64, now_ms() as i64],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            return Ok(());
        }
        if matches!(
            kind,
            EntityKind::Project
                | EntityKind::Building
                | EntityKind::Tenant
                | EntityKind::PhotoTombstone
        ) {
            let entity = Id128::from_hex(entity_id)
                .map_err(|_| "冲突实体 ID 无效".to_string())?;
            if kind != EntityKind::PhotoTombstone {
                fields.insert("id".into(), Value::text(entity_id));
            }
            // Building/Tenant 投影要求 name 非空、PhotoTombstone 要求 hash/path 非空，
            // 只写冲突字段会整段 UPDATE 跳过（采纳落败值却毫无变化）。
            // 按 loser_device + loser_seq 取回原 Op 的字段补齐身份信息，
            // 冲突字段本身仍保留上面的落败值（entry 不覆盖）。
            let loser_record: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT record FROM op_log WHERE device_id = ?1 AND seq = ?2",
                    params![loser_device, loser_seq as i64],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()
                .map_err(db_err)?;
            if let Some(bytes) = loser_record {
                if let Ok(op) = Op::decode_record(&bytes) {
                    for (k, v) in op.fields {
                        fields.entry(k).or_insert(v);
                    }
                }
            }
            write_op_in_tx_explicit(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                kind,
                entity,
                fields,
            )?;
        } else {
            write_op_in_tx(
                &tx,
                signer.as_deref(),
                clock,
                *device,
                kind,
                &entity_key,
                fields,
            )?;
        }
        // write_op_in_tx 会触发投影重建、按新 Op 重新写入落败冲突；
        // 这里必须写 'adopt' 决议记录（不能 DELETE resolution），否则冲突会立刻复活。
        tx.execute(
            "INSERT INTO conflict_resolution(entity_id, field, loser_device, loser_seq, choice, resolved_at)
             VALUES(?1,?2,?3,?4,'adopt',?5)
             ON CONFLICT(entity_id, field, loser_device, loser_seq)
             DO UPDATE SET choice = excluded.choice, resolved_at = excluded.resolved_at",
            params![entity_id, field, loser_device, loser_seq as i64, now_ms() as i64],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        Ok(())
    }
}

type BestFields = BTreeMap<String, (Value, (u64, u16, [u8; 16]))>;

fn op_stamp(op: &Op) -> (u64, u16, [u8; 16]) {
    (op.hlc.ms, op.hlc.counter, *op.device.as_bytes())
}

/// 从 op_log 重建某个实体的投影：按内核字段级因果合并（HLC + 依赖向量）。
/// 与到达顺序无关；并发落败值写入本地冲突收件箱，不静默丢弃。
fn rebuild_entity_projection(
    tx: &Transaction<'_>,
    entity: Id128,
    kind: EntityKind,
) -> Result<(), String> {
    // 旧操作实体 ID 通过别名归并到稳定 UUID 实体。
    let target = if matches!(kind, EntityKind::Project | EntityKind::Building | EntityKind::Tenant) {
        tx.query_row(
            "SELECT canonical_id FROM entity_alias WHERE legacy_id = ?1 AND kind = ?2",
            params![entity.to_hex(), kind.tag()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db_err)?
        .and_then(|text| Id128::from_hex(&text).ok())
        .unwrap_or(entity)
    } else {
        entity
    };
    let mut stmt = tx
        .prepare(
            "SELECT record FROM op_log
             WHERE entity_id = ?1
                OR entity_id IN (SELECT legacy_id FROM entity_alias WHERE canonical_id = ?1 AND kind = ?2)",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![target.to_hex(), kind.tag()], |row| row.get::<_, Vec<u8>>(0))
        .map_err(db_err)?;
    let mut ops = Vec::new();
    for row in rows {
        let bytes = row.map_err(db_err)?;
        ops.push(Op::decode_record(&bytes).map_err(|e| e.to_string())?);
    }
    // 固定顺序回放，保证同一批操作在任何机器上得到同样的胜者与冲突集合。
    ops.sort_by_key(|op| (op.hlc.ms, op.hlc.counter, *op.device.as_bytes(), op.seq));

    let mut state = Entity::new(kind, target);
    let mut lost_all = Vec::new();
    for op in &ops {
        if op.kind == kind {
            let mut normalized = op.clone();
            normalized.entity = target;
            lost_all.extend(state.apply(&normalized));
        }
    }
    let best: BestFields = state
        .fields
        .iter()
        .map(|(name, field)| {
            let stamp = op_stamp_from_state(field);
            (name.clone(), (field.value.clone(), stamp))
        })
        .collect();
    write_projection(tx, target, kind, &best)?;

    tx.execute(
        "DELETE FROM conflict WHERE entity_id = ?1",
        params![target.to_hex()],
    )
    .map_err(db_err)?;
    let snapshot = state.snapshot();
    let entity_key = entity_key_from_fields(kind, &|key| {
        snapshot
            .get(key)
            .and_then(|v| v.as_text())
            .unwrap_or("")
            .to_string()
    });
    let now = now_ms() as i64;
    let write_conflict_row = |winner: &FieldState, l_field: &str, l_value: &Value, l_stamp: &Stamp| -> Result<(), String> {
        let (w_tag, w_text) = encode_value(&winner.value);
        let (l_tag, l_text) = encode_value(l_value);
        tx.execute(
            "INSERT OR REPLACE INTO conflict(
                entity_id, entity_key, kind, field,
                winner_value_tag, winner_value, winner_device, winner_seq, winner_ms, winner_counter,
                loser_value_tag, loser_value, loser_device, loser_seq, loser_ms, loser_counter,
                created_at
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                target.to_hex(),
                entity_key,
                kind.tag(),
                l_field,
                w_tag,
                w_text,
                winner.stamp.device.to_hex(),
                winner.stamp.seq as i64,
                winner.stamp.hlc.ms as i64,
                winner.stamp.hlc.counter as i64,
                l_tag,
                l_text,
                l_stamp.device.to_hex(),
                l_stamp.seq as i64,
                l_stamp.hlc.ms as i64,
                l_stamp.hlc.counter as i64,
                now
            ],
        )
        .map_err(db_err)?;
        Ok(())
    };
    let mut written: std::collections::BTreeSet<(String, [u8; 16], u64)> = std::collections::BTreeSet::new();
    for lost in &lost_all {
        let Some(winner) = state.field(&lost.field) else {
            continue;
        };
        // 已被胜者因果覆盖（中间曾短暂落败）的不算冲突；值相同也不算。
        if causally_after(&winner.stamp, &winner.deps, &lost.stamp) {
            continue;
        }
        if winner.stamp.device == lost.stamp.device && winner.stamp.seq == lost.stamp.seq {
            continue;
        }
        if winner.value == lost.value {
            continue;
        }
        write_conflict_row(winner, &lost.field, &lost.value, &lost.stamp)?;
        written.insert((lost.field.clone(), *lost.stamp.device.as_bytes(), lost.stamp.seq));
    }
    // 补充候选：回放过程中被「中间因果链」覆盖而没进 lost_all 的早期写入，可能对「最终胜者」仍是因果并发落败。
    // 典型场景：A 写甲 → B 见过 A 写乙（覆盖甲）→ 离线 C 写丙（更高 HLC，没见过甲/乙）最终胜乙；甲与丙并发落败，不能静默丢。
    // deleted 字段仍完全由上方原分支与 record_delete_vs_business_conflict 处理，此处不扩展。
    for op in &ops {
        for (field, value) in &op.fields {
            if field == "deleted" {
                continue;
            }
            let stamp = Stamp { device: op.device, seq: op.seq, hlc: op.hlc };
            if written.contains(&(field.clone(), *stamp.device.as_bytes(), stamp.seq)) {
                continue;
            }
            let Some(winner) = state.field(field) else {
                continue;
            };
            if causally_after(&winner.stamp, &winner.deps, &stamp) {
                continue;
            }
            if winner.stamp.device == stamp.device && winner.stamp.seq == stamp.seq {
                continue;
            }
            if winner.value == *value {
                continue;
            }
            write_conflict_row(winner, field, value, &stamp)?;
            written.insert((field.clone(), *stamp.device.as_bytes(), stamp.seq));
        }
    }
    record_delete_vs_business_conflict(
        tx,
        &ops,
        &state,
        kind,
        target,
        &entity_key,
        now,
    )?;
    Ok(())
}

/// BUG-038：删除（`deleted=true` 生效）与「不含 deleted 字段的纯业务修改」并发时，
/// 内核按字段各自合并会让业务字段无 lost 可报、修改被压在软删下。
/// 这里额外产出一条标准 `field = "deleted"` 冲突（胜者 Bool(true)，落选 Bool(false)，
/// loser 定位到并发业务修改 Op）：
/// - `resolve_conflict(adopt=true)` 走原有单字段路径写 `deleted=false` 恢复实体，
///   并发业务字段本就在合并态里，恢复后立即生效，且新 Op 因果晚于双方，重放不复活冲突；
/// - `resolve_conflict(adopt=false)` 写 `conflict_resolution` 正常隐藏。
/// 因果顺序明确的「先改后删（删方已看到改）」与「先删后改（改方已看到删）」不算并发，不报。
fn record_delete_vs_business_conflict(
    tx: &Transaction<'_>,
    ops: &[Op],
    state: &Entity,
    kind: EntityKind,
    target: Id128,
    entity_key: &str,
    now: i64,
) -> Result<(), String> {
    if !matches!(
        kind,
        EntityKind::Inspection
            | EntityKind::TenantVisit
            | EntityKind::LedgerManual
            | EntityKind::LedgerOverride
            | EntityKind::Finding
            | EntityKind::TenantIssue
            | EntityKind::Project
            | EntityKind::Building
            | EntityKind::Tenant
    ) {
        return Ok(());
    }
    let Some(del_state) = state.field("deleted") else {
        return Ok(());
    };
    if del_state.value.as_bool() != Some(true) {
        return Ok(());
    }
    let is_business_field = |field: &str| {
        !matches!(
            field,
            "deleted" | "edit" | "overlay" | "id" | "source_key" | "project_key" | "kind" | "reset"
        )
    };
    // 同一实体每个字段的全部写入时间戳/依赖，用于淘汰已被因果后继覆盖的早期修改。
    let mut field_writes: BTreeMap<String, Vec<(itm_core::op::Stamp, Deps)>> = BTreeMap::new();
    for u in ops.iter().filter(|u| u.kind == kind) {
        for field in u.fields.keys() {
            field_writes
                .entry(field.clone())
                .or_default()
                .push((u.stamp(), u.deps.clone()));
        }
    }

    // 候选：(发生实质变化的业务字段名, 该次修改 Op 的时间戳)
    let mut candidates: Vec<(String, itm_core::op::Stamp)> = Vec::new();
    for op in ops.iter().filter(|op| {
        op.kind == kind && !op.fields.contains_key("deleted")
    }) {
        let w_stamp = op.stamp();
        if w_stamp.device == del_state.stamp.device && w_stamp.seq == del_state.stamp.seq {
            continue;
        }
        // 必须与当前生效删除因果并发：既不在删除的 deps 里，也不在修改的 deps 里。
        if causally_after(&w_stamp, &op.deps, &del_state.stamp)
            || causally_after(&del_state.stamp, &del_state.deps, &w_stamp)
        {
            continue;
        }
        for (field, value) in &op.fields {
            if !is_business_field(field) {
                continue;
            }
            // 双方共同已知的最近基线值：修改值等于它说明对方只是原样回传，没有实质改动。
            let mut baseline: Option<&Value> = None;
            for u in ops.iter().filter(|u| u.kind == kind) {
                let u_stamp = u.stamp();
                if (u_stamp.device == w_stamp.device && u_stamp.seq == w_stamp.seq)
                    || (u_stamp.device == del_state.stamp.device && u_stamp.seq == del_state.stamp.seq)
                {
                    continue;
                }
                // 必须同时为删除 Op 与修改 Op 的因果祖先（ops 已按 HLC 排序，后者覆盖前者即最新）。
                if !causally_after(&del_state.stamp, &del_state.deps, &u_stamp)
                    || !causally_after(&w_stamp, &op.deps, &u_stamp)
                {
                    continue;
                }
                if let Some(uv) = u.fields.get(field) {
                    baseline = Some(uv);
                }
            }
            if baseline != Some(value) {
                candidates.push((field.clone(), w_stamp));
            }
        }
    }
    // 同一业务字段若已被更晚的因果后继写入覆盖，则只保留最新那次修改（与到达顺序无关）。
    candidates.retain(|(field, w_stamp)| {
        !field_writes.get(field).is_some_and(|list| {
            list.iter().any(|(u_stamp, u_deps)| {
                !(u_stamp.device == w_stamp.device && u_stamp.seq == w_stamp.seq)
                    && causally_after(u_stamp, u_deps, w_stamp)
            })
        })
    });
    let Some(rep) = candidates
        .iter()
        .max_by_key(|(_, stamp)| (stamp.hlc.ms, stamp.hlc.counter, stamp.device, stamp.seq))
    else {
        return Ok(());
    };
    let (w_tag, w_text) = encode_value(&del_state.value);
    let (l_tag, l_text) = encode_value(&Value::Bool(false));
    let loser = rep.1;
    tx.execute(
        "INSERT OR IGNORE INTO conflict(
            entity_id, entity_key, kind, field,
            winner_value_tag, winner_value, winner_device, winner_seq, winner_ms, winner_counter,
            loser_value_tag, loser_value, loser_device, loser_seq, loser_ms, loser_counter,
            created_at
         ) VALUES(?1,?2,?3,'deleted',?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
        params![
            target.to_hex(),
            entity_key,
            kind.tag(),
            w_tag,
            w_text,
            del_state.stamp.device.to_hex(),
            del_state.stamp.seq as i64,
            del_state.stamp.hlc.ms as i64,
            del_state.stamp.hlc.counter as i64,
            l_tag,
            l_text,
            loser.device.to_hex(),
            loser.seq as i64,
            loser.hlc.ms as i64,
            loser.hlc.counter as i64,
            now
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

fn op_stamp_from_state(field: &FieldState) -> (u64, u16, [u8; 16]) {
    (
        field.stamp.hlc.ms,
        field.stamp.hlc.counter,
        *field.stamp.device.as_bytes(),
    )
}

fn write_projection(
    tx: &Transaction<'_>,
    entity: Id128,
    kind: EntityKind,
    best: &BestFields,
) -> Result<(), String> {
    let get = |key: &str| -> String {
        best.get(key)
            .and_then(|(v, _)| v.as_text())
            .unwrap_or("")
            .to_string()
    };
    let has_deleted = best.contains_key("deleted");
    // deleted 字段独立按自身 LWW 生效：只有显式写入 deleted=false 的恢复/新建操作才取消删除，
    // 避免对已软删除实体的无关字段更新（如项目排序、忽略名单、备注）把回收站里的记录复活。
    let deleted = best
        .get("deleted")
        .and_then(|(v, _)| v.as_bool())
        .unwrap_or(false);
    let edit = best
        .get("edit")
        .and_then(|(v, _)| v.as_bool())
        .unwrap_or(false);
    let overlay = best
        .get("overlay")
        .and_then(|(v, _)| v.as_bool())
        .unwrap_or(false);
    let ts = best.values().map(|(_, s)| s.0 as i64).max().unwrap_or(0);
    match kind {
        EntityKind::LedgerOverride => {
            let key = get("source_key");
            if deleted {
                tx.execute("DELETE FROM ledger_edit WHERE source_key = ?1", params![key])
                    .map_err(|e| format!("删除台账覆盖失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO ledger_edit(source_key, remark, repairer, close_date, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(source_key) DO UPDATE SET
                        remark = excluded.remark, repairer = excluded.repairer,
                        close_date = excluded.close_date, updated_at = excluded.updated_at",
                    params![key, get("remark"), get("repairer"), get("close_date"), ts],
                )
                .map_err(|e| format!("写入台账覆盖失败：{}", db_err(e)))?;
            }
        }
        EntityKind::LedgerManual => {
            let id = get("id");
            if deleted {
                tx.execute("DELETE FROM ledger_manual_extra WHERE id = ?1", params![id])
                    .map_err(|e| format!("删除台账失败：{}", db_err(e)))?;
                // 人工三字段（ledger_edit 的 manual:<id>）保留不删：
                // 并发合并若使 deleted 回到 false，恢复后备注/整改人/销号日期不丢。
                // 导入基线里的手工台账不在 ledger_manual_extra 中，必须留墓碑才能真的删除。
                tx.execute(
                    "INSERT OR IGNORE INTO manual_ledger_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts],
                )
                .map_err(|e| format!("记录台账删除失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO ledger_manual_extra(id, project, building, month, system, desc, found_date, project_id, created_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                     ON CONFLICT(id) DO UPDATE SET
                        project = excluded.project, building = excluded.building,
                        month = excluded.month, system = excluded.system,
                        desc = excluded.desc, found_date = excluded.found_date,
                        project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE ledger_manual_extra.project_id END,
                        created_at = excluded.created_at",
                    params![
                        id,
                        get("project"),
                        get("building"),
                        get("month"),
                        get("system"),
                        get("desc"),
                        get("found_date"),
                        get("project_id"),
                        ts
                    ],
                )
                .map_err(|e| format!("写入台账失败：{}", db_err(e)))?;
                tx.execute("DELETE FROM manual_ledger_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理台账删除墓碑失败：{}", db_err(e)))?;
            }
        }
        EntityKind::Inspection => {
            let id = get("id");
            if deleted {
                // 逻辑删除：父行与子表都保留，只写墓碑，读取层统一过滤。
                // 保留父行是为了让台账能保留被删记录的「源已删除」行（可追溯），
                // 也让并发新增/恢复保持纯 CRDT 收敛（恢复时只需清墓碑）。
                tx.execute(
                    "INSERT OR IGNORE INTO inspection_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts.to_string()],
                )
                .map_err(|e| format!("记录巡检删除墓碑失败：{}", db_err(e)))?;
            } else {
                tx.execute("DELETE FROM inspection_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理巡检删除墓碑失败：{}", db_err(e)))?;
                if best.contains_key("project") {
                    tx.execute(
                        "INSERT INTO inspection_extra(id, project, building, month, date, handling, project_id, building_id, created_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                         ON CONFLICT(id) DO UPDATE SET
                            project = excluded.project, building = excluded.building,
                            month = excluded.month, date = excluded.date,
                            handling = excluded.handling,
                            project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE inspection_extra.project_id END,
                            building_id = CASE WHEN excluded.building_id != '' THEN excluded.building_id ELSE inspection_extra.building_id END,
                            created_at = excluded.created_at",
                        params![
                            id,
                            get("project"),
                            get("building"),
                            get("month"),
                            get("date"),
                            get("handling"),
                            get("project_id"),
                            get("building_id"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("写入巡检失败：{}", db_err(e)))?;
                }
                if edit {
                    tx.execute(
                        "INSERT INTO inspection_edit(inspection_id, date, handling, extra_dates, updated_at)
                         VALUES(?1,?2,?3,?4,?5)
                         ON CONFLICT(inspection_id) DO UPDATE SET
                            date = excluded.date, handling = excluded.handling,
                            extra_dates = excluded.extra_dates,
                            updated_at = excluded.updated_at",
                        params![id, get("date"), get("handling"), get("extra_dates"), ts],
                    )
                    .map_err(|e| format!("保存巡检编辑失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Finding => {
            let id = get("id");
            if overlay {
                tx.execute(
                    "INSERT INTO finding_overlay(id, inspection_id, system, desc, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = excluded.inspection_id,
                        system = CASE WHEN excluded.system = '' THEN finding_overlay.system ELSE excluded.system END,
                        desc = CASE WHEN excluded.desc = '' THEN finding_overlay.desc ELSE excluded.desc END,
                        deleted = excluded.deleted,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        get("inspection_id"),
                        get("system"),
                        get("desc"),
                        if deleted { 1i64 } else { 0i64 },
                        ts
                    ],
                )
                .map_err(|e| format!("写入隐患覆盖失败：{}", db_err(e)))?;
            } else if deleted {
                // 本地软保留删除行供台账追溯（不进入活跃查询）；恢复时同一行清回 deleted=0。
                // 删除 Op 可能把 system/desc 写成空串，保留已有非空文本与原始创建时间。
                tx.execute(
                    "INSERT INTO finding_extra(id, inspection_id, system, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,?5,1)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = CASE WHEN finding_extra.inspection_id != '' THEN finding_extra.inspection_id ELSE excluded.inspection_id END,
                        system = CASE WHEN finding_extra.system != '' THEN finding_extra.system ELSE excluded.system END,
                        desc = CASE WHEN finding_extra.desc != '' THEN finding_extra.desc ELSE excluded.desc END,
                        deleted = 1",
                    params![id, get("inspection_id"), get("system"), get("desc"), ts],
                )
                .map_err(|e| format!("记录隐患删除追溯失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO finding_extra(id, inspection_id, system, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,?5,0)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = excluded.inspection_id,
                        system = excluded.system, desc = excluded.desc, created_at = excluded.created_at,
                        deleted = 0",
                    params![id, get("inspection_id"), get("system"), get("desc"), ts],
                )
                .map_err(|e| format!("写入隐患失败：{}", db_err(e)))?;
            }
        }
        EntityKind::InspectionSystem => {
            if best.contains_key("systems_json") {
                tx.execute(
                    "INSERT INTO inspection_systems_edit(inspection_id, systems_json, updated_at)
                     VALUES(?1,?2,?3)
                     ON CONFLICT(inspection_id) DO UPDATE SET
                        systems_json = excluded.systems_json,
                        updated_at = excluded.updated_at",
                    params![get("inspection_id"), get("systems_json"), ts],
                )
                .map_err(|e| format!("保存系统清单失败：{}", db_err(e)))?;
            }
        }
        EntityKind::TenantVisit => {
            let id = get("id");
            if deleted {
                // 逻辑删除：父行与子表都保留，只写墓碑（同巡检，保留台账可追溯性）。
                tx.execute(
                    "INSERT OR IGNORE INTO tenant_visit_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts.to_string()],
                )
                .map_err(|e| format!("记录走访删除墓碑失败：{}", db_err(e)))?;
            } else {
                tx.execute("DELETE FROM tenant_visit_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理走访删除墓碑失败：{}", db_err(e)))?;
                if best.contains_key("project") {
                    tx.execute(
                        "INSERT INTO tenant_visit_extra(id, project, tenant, month, date, status, advice, project_id, tenant_id, created_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                         ON CONFLICT(id) DO UPDATE SET
                            project = excluded.project, tenant = excluded.tenant,
                            month = excluded.month, date = excluded.date,
                            status = excluded.status, advice = excluded.advice,
                            project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE tenant_visit_extra.project_id END,
                            tenant_id = CASE WHEN excluded.tenant_id != '' THEN excluded.tenant_id ELSE tenant_visit_extra.tenant_id END,
                            created_at = excluded.created_at",
                        params![
                            id,
                            get("project"),
                            get("tenant"),
                            get("month"),
                            get("date"),
                            get("status"),
                            get("advice"),
                            get("project_id"),
                            get("tenant_id"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("写入走访失败：{}", db_err(e)))?;
                }
                if edit {
                    tx.execute(
                        "INSERT INTO tenant_visit_edit(visit_id, date, status, advice, advice_src, updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(visit_id) DO UPDATE SET
                            date = excluded.date, status = excluded.status,
                            advice = excluded.advice, advice_src = excluded.advice_src,
                            updated_at = excluded.updated_at",
                        params![id, get("date"), get("status"), get("advice"), get("advice_src"), ts],
                    )
                    .map_err(|e| format!("保存走访编辑失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Project => {
            let id = entity.to_hex();
            let legacy_key = get("project_key");
            tx.execute(
                "INSERT INTO project_entity(id, legacy_key, name, maint_unit, maint_people, tech_lead, staff, ignored_months, ignored_tenants, deleted, updated_at, tenant_order)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?13)
                 ON CONFLICT(id) DO UPDATE SET
                    legacy_key = CASE WHEN excluded.legacy_key != '' THEN excluded.legacy_key ELSE project_entity.legacy_key END,
                    name = CASE WHEN excluded.name != '' THEN excluded.name ELSE project_entity.name END,
                    maint_unit = CASE WHEN ?14 != 0 THEN excluded.maint_unit ELSE project_entity.maint_unit END,
                    maint_people = CASE WHEN ?15 != 0 THEN excluded.maint_people ELSE project_entity.maint_people END,
                    tech_lead = CASE WHEN ?16 != 0 THEN excluded.tech_lead ELSE project_entity.tech_lead END,
                    staff = CASE WHEN ?17 != 0 THEN excluded.staff ELSE project_entity.staff END,
                    ignored_months = CASE WHEN ?19 != 0 THEN excluded.ignored_months ELSE project_entity.ignored_months END,
                    ignored_tenants = CASE WHEN ?20 != 0 THEN excluded.ignored_tenants ELSE project_entity.ignored_tenants END,
                    deleted = CASE WHEN ?12 != 0 THEN excluded.deleted ELSE project_entity.deleted END,
                    tenant_order = CASE WHEN ?18 != 0 THEN excluded.tenant_order ELSE project_entity.tenant_order END,
                    updated_at = excluded.updated_at",
                params![
                    id,
                    legacy_key,
                    get("name"),
                    get("maint_unit"),
                    get("maint_people"),
                    get("tech_lead"),
                    get("staff"),
                    get("ignored_months"),
                    get("ignored_tenants"),
                    if deleted { 1i64 } else { 0i64 },
                    ts,
                    if has_deleted { 1i64 } else { 0i64 },
                    get("tenant_order"),
                    if best.contains_key("maint_unit") { 1i64 } else { 0i64 },
                    if best.contains_key("maint_people") { 1i64 } else { 0i64 },
                    if best.contains_key("tech_lead") { 1i64 } else { 0i64 },
                    if best.contains_key("staff") { 1i64 } else { 0i64 },
                    if best.contains_key("tenant_order") { 1i64 } else { 0i64 },
                    if best.contains_key("ignored_months") { 1i64 } else { 0i64 },
                    if best.contains_key("ignored_tenants") { 1i64 } else { 0i64 }
                ],
            )
            .map_err(|e| format!("保存项目信息失败：{}", db_err(e)))?;
        }
        EntityKind::Building => {
            let name = get("name");
            if !name.is_empty() {
                let id = entity.to_hex();
                let project_id = resolve_project_ref(tx, &get("project_id"));
                tx.execute(
                    "INSERT INTO building_entity(id, project_id, name, systems, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET
                        project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE building_entity.project_id END,
                        name = CASE WHEN excluded.name != '' THEN excluded.name ELSE building_entity.name END,
                        systems = CASE WHEN ?8 != 0 THEN excluded.systems ELSE building_entity.systems END,
                        deleted = CASE WHEN ?7 != 0 THEN excluded.deleted ELSE building_entity.deleted END,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        project_id,
                        name,
                        get("systems"),
                        if deleted { 1i64 } else { 0i64 },
                        ts,
                        if has_deleted { 1i64 } else { 0i64 },
                        if best.contains_key("systems") { 1i64 } else { 0i64 }
                    ],
                )
                .map_err(|e| format!("保存楼栋失败：{}", db_err(e)))?;
            }
        }
        EntityKind::Tenant => {
            let name = get("name");
            if !name.is_empty() {
                let id = entity.to_hex();
                let project_id = resolve_project_ref(tx, &get("project_id"));
                tx.execute(
                    "INSERT INTO tenant_entity(id, project_id, name, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(id) DO UPDATE SET
                        project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE tenant_entity.project_id END,
                        name = CASE WHEN excluded.name != '' THEN excluded.name ELSE tenant_entity.name END,
                        deleted = CASE WHEN ?6 != 0 THEN excluded.deleted ELSE tenant_entity.deleted END,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        project_id,
                        name,
                        if deleted { 1i64 } else { 0i64 },
                        ts,
                        if has_deleted { 1i64 } else { 0i64 }
                    ],
                )
                .map_err(|e| format!("保存承租单位失败：{}", db_err(e)))?;
            }
        }
        EntityKind::TenantIssue => {
            let id = get("id");
            if overlay {
                tx.execute(
                    "INSERT INTO tenant_issue_overlay(id, visit_id, desc, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = excluded.visit_id,
                        desc = CASE WHEN excluded.desc = '' THEN tenant_issue_overlay.desc ELSE excluded.desc END,
                        deleted = excluded.deleted,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        get("visit_id"),
                        get("desc"),
                        if deleted { 1i64 } else { 0i64 },
                        ts
                    ],
                )
                .map_err(|e| format!("写入走访问题覆盖失败：{}", db_err(e)))?;
            } else if deleted {
                tx.execute(
                    "INSERT INTO tenant_issue_extra(id, visit_id, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,1)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = CASE WHEN tenant_issue_extra.visit_id != '' THEN tenant_issue_extra.visit_id ELSE excluded.visit_id END,
                        desc = CASE WHEN tenant_issue_extra.desc != '' THEN tenant_issue_extra.desc ELSE excluded.desc END,
                        deleted = 1",
                    params![id, get("visit_id"), get("desc"), ts],
                )
                .map_err(|e| format!("记录走访问题删除追溯失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO tenant_issue_extra(id, visit_id, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,0)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = excluded.visit_id, desc = excluded.desc, created_at = excluded.created_at,
                        deleted = 0",
                    params![id, get("visit_id"), get("desc"), ts],
                )
                .map_err(|e| format!("写入走访问题失败：{}", db_err(e)))?;
            }
        }
        EntityKind::PhotoTombstone => {
            let hash = get("hash").to_ascii_lowercase();
            let path = get("path");
            if !hash.is_empty() {
                if deleted {
                    tx.execute(
                        "INSERT INTO photo_tombstone(hash, path, deleted_at) VALUES(?1, ?2, ?3)
                         ON CONFLICT(hash, path) DO UPDATE SET deleted_at = excluded.deleted_at",
                        params![hash, path, ts],
                    )
                    .map_err(|e| format!("记录照片删除失败：{}", db_err(e)))?;
                } else {
                    tx.execute(
                        "DELETE FROM photo_tombstone WHERE hash = ?1 AND path = ?2",
                        params![hash, path],
                    )
                    .map_err(|e| format!("撤销照片删除失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Library => {
            let kind = get("kind");
            if !kind.is_empty() {
                tx.execute("DELETE FROM library_edit WHERE kind = ?1", params![kind])
                    .map_err(|e| format!("清空词库失败：{}", db_err(e)))?;
                // `reset` 只在它不早于 `items` 时才算数：冲突收件箱「采用落败值」按单个字段写回，
                // 若只采纳了 items 而 reset 仍是旧值（reset=1），不能把刚落败采用的非空词库又清空。
                let reset_applies = get("reset") == "1"
                    && match (best.get("reset"), best.get("items")) {
                        // 同一条 Op 写入时时间戳相同，也要算数（>=）。
                        (Some((_, r_stamp)), Some((_, i_stamp))) => r_stamp >= i_stamp,
                        (Some(_), None) => true,
                        _ => false,
                    };
                let items = decode_library_items(&get("items"));
                if reset_applies {
                    // 恢复内置：不留任何本机记录，加载时回落导入基线。
                } else if items.is_empty() {
                    // 主动清空：留一行墓碑，重新加载时不会把导入基线塞回来。
                    tx.execute(
                        "INSERT INTO library_edit(kind, position, phrase, advice, updated_at, is_empty)
                         VALUES(?1, -1, '', '', ?2, 1)",
                        params![kind, ts],
                    )
                    .map_err(|e| format!("记录词库清空失败：{}", db_err(e)))?;
                } else {
                    for (index, (phrase, advice)) in items.iter().enumerate() {
                        tx.execute(
                            "INSERT INTO library_edit(kind, position, phrase, advice, updated_at)
                             VALUES(?1,?2,?3,?4,?5)",
                            params![kind, index as i64, phrase, advice, ts],
                        )
                        .map_err(|e| format!("写入词库失败：{}", db_err(e)))?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_inspection_with_refs_in_tx(
    tx: &Transaction<'_>,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    entry: &InspectionEntry,
    project_id: &str,
    building_id: &str,
    new_building: Option<(&str, &str)>,
    heads: &mut Vec<LogHead>,
) -> Result<(), String> {
    let mut fields = fields_of(&[
        ("id", entry.id.as_str()),
        ("project", entry.project.as_str()),
        ("building", entry.building.as_str()),
        ("month", entry.month.as_str()),
        ("date", entry.date.as_str()),
        ("handling", entry.handling.as_str()),
        ("project_id", project_id),
        ("building_id", building_id),
    ]);
    fields.insert("deleted".into(), Value::Bool(false));
    write_op_in_tx_with_heads(
        tx,
        signer,
        clock,
        device,
        now_ms(),
        EntityKind::Inspection,
        Id128::derive(EntityKind::Inspection.tag(), &[&entry.id]),
        fields,
        Some(heads),
    )?;
    if let Some((id, name)) = new_building {
        let entity = Id128::from_hex(id).map_err(|_| "楼栋 ID 无效".to_string())?;
        let mut building_fields = fields_of(&[
            ("id", id),
            ("project_id", project_id),
            ("name", name),
            ("systems", ""),
        ]);
        building_fields.insert("deleted".into(), Value::Bool(false));
        write_op_in_tx_with_heads(
            tx,
            signer,
            clock,
            device,
            now_ms(),
            EntityKind::Building,
            entity,
            building_fields,
            Some(heads),
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn save_inspection_full_in_tx(
    tx: &Transaction<'_>,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    inspection_id: &str,
    date: &str,
    handling: &str,
    extra_dates: &str,
    systems_json: Option<&str>,
    findings: &[FindingSave],
    heads: &mut Vec<LogHead>,
) -> Result<(), String> {
    let mut fields = fields_of(&[
        ("id", inspection_id),
        ("date", date),
        ("handling", handling),
        ("extra_dates", extra_dates),
    ]);
    fields.insert("edit".into(), Value::Bool(true));
    write_op_in_tx_with_heads(
        tx,
        signer,
        clock,
        device,
        now_ms(),
        EntityKind::Inspection,
        Id128::derive(EntityKind::Inspection.tag(), &[inspection_id]),
        fields,
        Some(heads),
    )?;
    if let Some(json) = systems_json {
        let sys_fields = fields_of(&[("inspection_id", inspection_id), ("systems_json", json)]);
        write_op_in_tx_with_heads(
            tx,
            signer,
            clock,
            device,
            now_ms(),
            EntityKind::InspectionSystem,
            Id128::derive(EntityKind::InspectionSystem.tag(), &[inspection_id]),
            sys_fields,
            Some(heads),
        )?;
    }
    for f in findings {
        let mut ff = fields_of(&[
            ("id", f.id.as_str()),
            ("inspection_id", inspection_id),
            ("system", f.system.as_str()),
            ("desc", f.desc.as_str()),
        ]);
        if f.overlay {
            ff.insert("overlay".into(), Value::Bool(true));
        }
        ff.insert("deleted".into(), Value::Bool(f.deleted));
        write_op_in_tx_with_heads(
            tx,
            signer,
            clock,
            device,
            now_ms(),
            EntityKind::Finding,
            Id128::derive(EntityKind::Finding.tag(), &[&f.id]),
            ff,
            Some(heads),
        )?;
    }
    Ok(())
}

fn add_tenant_visit_refs_in_tx(
    tx: &Transaction<'_>,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    entry: &TenantVisitEntry,
    project_id: &str,
    tenant_id: &str,
    heads: &mut Vec<LogHead>,
) -> Result<(), String> {
    let mut fields = fields_of(&[
        ("id", entry.id.as_str()),
        ("project", entry.project.as_str()),
        ("tenant", entry.tenant.as_str()),
        ("month", entry.month.as_str()),
        ("date", entry.date.as_str()),
        ("status", entry.status.as_str()),
        ("advice", entry.advice.as_str()),
        ("project_id", project_id),
        ("tenant_id", tenant_id),
    ]);
    fields.insert("deleted".into(), Value::Bool(false));
    write_op_in_tx_with_heads(
        tx,
        signer,
        clock,
        device,
        now_ms(),
        EntityKind::TenantVisit,
        Id128::derive(EntityKind::TenantVisit.tag(), &[&entry.id]),
        fields,
        Some(heads),
    )
}

#[allow(clippy::too_many_arguments)]
fn save_tenant_visit_full_in_tx(
    tx: &Transaction<'_>,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    visit_id: &str,
    date: &str,
    status: &str,
    advice: &str,
    advice_src: &str,
    issues: &[IssueSave],
    heads: &mut Vec<LogHead>,
) -> Result<(), String> {
    let mut fields = fields_of(&[
        ("id", visit_id),
        ("date", date),
        ("status", status),
        ("advice", advice),
        ("advice_src", advice_src),
    ]);
    fields.insert("edit".into(), Value::Bool(true));
    write_op_in_tx_with_heads(
        tx,
        signer,
        clock,
        device,
        now_ms(),
        EntityKind::TenantVisit,
        Id128::derive(EntityKind::TenantVisit.tag(), &[visit_id]),
        fields,
        Some(heads),
    )?;
    for issue in issues {
        let mut ff = fields_of(&[
            ("id", issue.id.as_str()),
            ("visit_id", visit_id),
            ("desc", issue.desc.as_str()),
        ]);
        if issue.overlay {
            ff.insert("overlay".into(), Value::Bool(true));
        }
        ff.insert("deleted".into(), Value::Bool(issue.deleted));
        write_op_in_tx_with_heads(
            tx,
            signer,
            clock,
            device,
            now_ms(),
            EntityKind::TenantIssue,
            Id128::derive(EntityKind::TenantIssue.tag(), &[&issue.id]),
            ff,
            Some(heads),
        )?;
    }
    Ok(())
}

fn write_op_in_tx_explicit(
    tx: &Transaction,
    signer: Option<&dyn OpSigner>,
    clock: &mut Clock,
    device: DeviceId,
    kind: EntityKind,
    entity: Id128,
    fields: BTreeMap<String, Value>,
) -> Result<(), String> {
    write_op_in_tx_entity(tx, signer, clock, device, kind, entity, fields)
}

fn text_field(op: &Op, name: &str) -> String {
    op.fields
        .get(name)
        .and_then(|v| v.as_text())
        .unwrap_or("")
        .to_string()
}

fn bool_field(op: &Op, name: &str) -> bool {
    op.fields.get(name).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn fields_of(pairs: &[(&str, &str)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), Value::text(*v)))
        .collect()
}

/// 词库整表编码：每条一行「短语\t建议」，行内制表符替换为空格；备注常用语只有短语。
/// 用文本而不是 JSON，是为了让 Op 规范编码不引入额外序列化依赖，读起来也方便排障。
fn encode_library_items(items: &[(String, String)]) -> String {
    let mut out = String::new();
    for (phrase, advice) in items {
        // 用转义保存原文，保证多行整改建议与制表符原样往返（不能压成空格，否则保存即失真）。
        out.push_str(&escape_library_field(phrase));
        out.push('\t');
        out.push_str(&escape_library_field(advice));
        out.push('\n');
    }
    out
}

/// 词库字段转义：`\` → `\\`、换行 → `\n`、制表符 → `\t`、回车 → `\r`。
fn escape_library_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_library_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                // 未知转义按原文保留，避免吃掉用户内容。
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// 解码 `encode_library_items` 的文本；空行忽略。
fn decode_library_items(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (phrase, advice) = line.split_once('\t').unwrap_or((line, ""));
            (
                unescape_library_field(phrase),
                unescape_library_field(advice),
            )
        })
        .collect()
}

/// 把一条 Op 应用到本地投影表。
/// 本地写与远端应用共用这一份逻辑，保证同一个操作在任何机器上得到同一个投影。
fn apply_op_projection(tx: &Transaction<'_>, op: &Op) -> Result<(), String> {
    let deleted = bool_field(op, "deleted");
    let edit = bool_field(op, "edit");
    let ts = op.hlc.ms as i64;
    match op.kind {
        EntityKind::LedgerOverride => {
            let key = text_field(op, "source_key");
            if deleted {
                tx.execute("DELETE FROM ledger_edit WHERE source_key = ?1", params![key])
                    .map_err(|e| format!("删除台账覆盖失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO ledger_edit(source_key, remark, repairer, close_date, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(source_key) DO UPDATE SET
                        remark = excluded.remark,
                        repairer = excluded.repairer,
                        close_date = excluded.close_date,
                        updated_at = excluded.updated_at",
                    params![
                        key,
                        text_field(op, "remark"),
                        text_field(op, "repairer"),
                        text_field(op, "close_date"),
                        ts
                    ],
                )
                .map_err(|e| format!("写入台账覆盖失败：{}", db_err(e)))?;
            }
        }
        EntityKind::LedgerManual => {
            let id = text_field(op, "id");
            if deleted {
                tx.execute("DELETE FROM ledger_manual_extra WHERE id = ?1", params![id])
                    .map_err(|e| format!("删除台账失败：{}", db_err(e)))?;
                // 人工三字段（ledger_edit 的 manual:<id>）保留不删：
                // 并发合并若使 deleted 回到 false，恢复后备注/整改人/销号日期不丢。
                // 导入基线里的手工台账不在 ledger_manual_extra 中，必须留墓碑才能真的删除。
                tx.execute(
                    "INSERT OR IGNORE INTO manual_ledger_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts],
                )
                .map_err(|e| format!("记录台账删除失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO ledger_manual_extra(id, project, building, month, system, desc, found_date, project_id, created_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                     ON CONFLICT(id) DO UPDATE SET
                        project = excluded.project, building = excluded.building,
                        month = excluded.month, system = excluded.system,
                        desc = excluded.desc, found_date = excluded.found_date,
                        project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE ledger_manual_extra.project_id END,
                        created_at = excluded.created_at",
                    params![
                        id,
                        text_field(op, "project"),
                        text_field(op, "building"),
                        text_field(op, "month"),
                        text_field(op, "system"),
                        text_field(op, "desc"),
                        text_field(op, "found_date"),
                        text_field(op, "project_id"),
                        ts
                    ],
                )
                .map_err(|e| format!("写入台账失败：{}", db_err(e)))?;
                tx.execute("DELETE FROM manual_ledger_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理台账删除墓碑失败：{}", db_err(e)))?;
            }
        }
        EntityKind::Inspection => {
            let id = text_field(op, "id");
            if deleted {
                // 逻辑删除：保留父行与子表，只写墓碑（同本机写路径）。
                tx.execute(
                    "INSERT OR IGNORE INTO inspection_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts.to_string()],
                )
                .map_err(|e| format!("记录巡检删除墓碑失败：{}", db_err(e)))?;
            } else {
                tx.execute("DELETE FROM inspection_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理巡检删除墓碑失败：{}", db_err(e)))?;
                if edit {
                    tx.execute(
                        "INSERT INTO inspection_edit(inspection_id, date, handling, extra_dates, updated_at)
                         VALUES(?1,?2,?3,?4,?5)
                         ON CONFLICT(inspection_id) DO UPDATE SET
                            date = excluded.date, handling = excluded.handling,
                            extra_dates = excluded.extra_dates,
                            updated_at = excluded.updated_at",
                        params![
                            id,
                            text_field(op, "date"),
                            text_field(op, "handling"),
                            text_field(op, "extra_dates"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("保存巡检编辑失败：{}", db_err(e)))?;
                } else {
                    tx.execute(
                        "INSERT INTO inspection_extra(id, project, building, month, date, handling, project_id, building_id, created_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                         ON CONFLICT(id) DO UPDATE SET
                            project = excluded.project, building = excluded.building,
                            month = excluded.month, date = excluded.date,
                            handling = excluded.handling,
                            project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE inspection_extra.project_id END,
                            building_id = CASE WHEN excluded.building_id != '' THEN excluded.building_id ELSE inspection_extra.building_id END",
                        params![
                            id,
                            text_field(op, "project"),
                            text_field(op, "building"),
                            text_field(op, "month"),
                            text_field(op, "date"),
                            text_field(op, "handling"),
                            text_field(op, "project_id"),
                            text_field(op, "building_id"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("写入巡检失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Finding => {
            let id = text_field(op, "id");
            if bool_field(op, "overlay") {
                tx.execute(
                    "INSERT INTO finding_overlay(id, inspection_id, system, desc, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = excluded.inspection_id,
                        system = CASE WHEN excluded.system = '' THEN finding_overlay.system ELSE excluded.system END,
                        desc = CASE WHEN excluded.desc = '' THEN finding_overlay.desc ELSE excluded.desc END,
                        deleted = excluded.deleted,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        text_field(op, "inspection_id"),
                        text_field(op, "system"),
                        text_field(op, "desc"),
                        if deleted { 1i64 } else { 0i64 },
                        ts
                    ],
                )
                .map_err(|e| format!("写入隐患覆盖失败：{}", db_err(e)))?;
            } else if deleted {
                tx.execute(
                    "INSERT INTO finding_extra(id, inspection_id, system, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,?5,1)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = CASE WHEN finding_extra.inspection_id != '' THEN finding_extra.inspection_id ELSE excluded.inspection_id END,
                        system = CASE WHEN finding_extra.system != '' THEN finding_extra.system ELSE excluded.system END,
                        desc = CASE WHEN finding_extra.desc != '' THEN finding_extra.desc ELSE excluded.desc END,
                        deleted = 1",
                    params![
                        id,
                        text_field(op, "inspection_id"),
                        text_field(op, "system"),
                        text_field(op, "desc"),
                        ts
                    ],
                )
                .map_err(|e| format!("记录隐患删除追溯失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO finding_extra(id, inspection_id, system, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,?5,0)
                     ON CONFLICT(id) DO UPDATE SET
                        inspection_id = excluded.inspection_id,
                        system = excluded.system, desc = excluded.desc, created_at = excluded.created_at,
                        deleted = 0",
                    params![
                        id,
                        text_field(op, "inspection_id"),
                        text_field(op, "system"),
                        text_field(op, "desc"),
                        ts
                    ],
                )
                .map_err(|e| format!("写入隐患失败：{}", db_err(e)))?;
            }
        }
        EntityKind::InspectionSystem => {
            let systems_json = text_field(op, "systems_json");
            if !systems_json.is_empty() {
                tx.execute(
                    "INSERT INTO inspection_systems_edit(inspection_id, systems_json, updated_at)
                     VALUES(?1,?2,?3)
                     ON CONFLICT(inspection_id) DO UPDATE SET
                        systems_json = excluded.systems_json,
                        updated_at = excluded.updated_at",
                    params![text_field(op, "inspection_id"), systems_json, ts],
                )
                .map_err(|e| format!("保存系统清单失败：{}", db_err(e)))?;
            }
        }
        EntityKind::TenantVisit => {
            let id = text_field(op, "id");
            if deleted {
                // 逻辑删除：保留父行与子表，只写墓碑（同本机写路径）。
                tx.execute(
                    "INSERT OR IGNORE INTO tenant_visit_tombstone(id, created_at) VALUES(?1, ?2)",
                    params![id, ts.to_string()],
                )
                .map_err(|e| format!("记录走访删除墓碑失败：{}", db_err(e)))?;
            } else {
                tx.execute("DELETE FROM tenant_visit_tombstone WHERE id = ?1", params![id])
                    .map_err(|e| format!("清理走访删除墓碑失败：{}", db_err(e)))?;
                if edit {
                    tx.execute(
                        "INSERT INTO tenant_visit_edit(visit_id, date, status, advice, advice_src, updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(visit_id) DO UPDATE SET
                            date = excluded.date, status = excluded.status,
                            advice = excluded.advice, advice_src = excluded.advice_src,
                            updated_at = excluded.updated_at",
                        params![
                            id,
                            text_field(op, "date"),
                            text_field(op, "status"),
                            text_field(op, "advice"),
                            text_field(op, "advice_src"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("保存走访编辑失败：{}", db_err(e)))?;
                } else {
                    tx.execute(
                        "INSERT INTO tenant_visit_extra(id, project, tenant, month, date, status, advice, project_id, tenant_id, created_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                         ON CONFLICT(id) DO UPDATE SET
                            project = excluded.project, tenant = excluded.tenant,
                            month = excluded.month, date = excluded.date,
                            status = excluded.status, advice = excluded.advice,
                            project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE tenant_visit_extra.project_id END,
                            tenant_id = CASE WHEN excluded.tenant_id != '' THEN excluded.tenant_id ELSE tenant_visit_extra.tenant_id END,
                            created_at = excluded.created_at",
                        params![
                            id,
                            text_field(op, "project"),
                            text_field(op, "tenant"),
                            text_field(op, "month"),
                            text_field(op, "date"),
                            text_field(op, "status"),
                            text_field(op, "advice"),
                            text_field(op, "project_id"),
                            text_field(op, "tenant_id"),
                            ts
                        ],
                    )
                    .map_err(|e| format!("写入走访失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Project | EntityKind::Building | EntityKind::Tenant => {
            let stamp = op_stamp(op);
            let best: BestFields = op
                .fields
                .iter()
                .map(|(key, value)| (key.clone(), (value.clone(), stamp)))
                .collect();
            let target = resolve_entity_target(tx, op.entity, op.kind, &op.fields)?;
            write_projection(tx, target, op.kind, &best)?;
        }
        EntityKind::TenantIssue => {
            let id = text_field(op, "id");
            if bool_field(op, "overlay") {
                tx.execute(
                    "INSERT INTO tenant_issue_overlay(id, visit_id, desc, deleted, updated_at)
                     VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = excluded.visit_id,
                        desc = CASE WHEN excluded.desc = '' THEN tenant_issue_overlay.desc ELSE excluded.desc END,
                        deleted = excluded.deleted,
                        updated_at = excluded.updated_at",
                    params![
                        id,
                        text_field(op, "visit_id"),
                        text_field(op, "desc"),
                        if deleted { 1i64 } else { 0i64 },
                        ts
                    ],
                )
                .map_err(|e| format!("写入走访问题覆盖失败：{}", db_err(e)))?;
            } else if deleted {
                tx.execute(
                    "INSERT INTO tenant_issue_extra(id, visit_id, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,1)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = CASE WHEN tenant_issue_extra.visit_id != '' THEN tenant_issue_extra.visit_id ELSE excluded.visit_id END,
                        desc = CASE WHEN tenant_issue_extra.desc != '' THEN tenant_issue_extra.desc ELSE excluded.desc END,
                        deleted = 1",
                    params![id, text_field(op, "visit_id"), text_field(op, "desc"), ts],
                )
                .map_err(|e| format!("记录走访问题删除追溯失败：{}", db_err(e)))?;
            } else {
                tx.execute(
                    "INSERT INTO tenant_issue_extra(id, visit_id, desc, created_at, deleted)
                     VALUES(?1,?2,?3,?4,0)
                     ON CONFLICT(id) DO UPDATE SET
                        visit_id = excluded.visit_id, desc = excluded.desc, created_at = excluded.created_at,
                        deleted = 0",
                    params![id, text_field(op, "visit_id"), text_field(op, "desc"), ts],
                )
                .map_err(|e| format!("写入走访问题失败：{}", db_err(e)))?;
            }
        }
        EntityKind::PhotoTombstone => {
            let hash = text_field(op, "hash").to_ascii_lowercase();
            let path = text_field(op, "path");
            if !hash.is_empty() {
                if deleted {
                    tx.execute(
                        "INSERT INTO photo_tombstone(hash, path, deleted_at) VALUES(?1, ?2, ?3)
                         ON CONFLICT(hash, path) DO UPDATE SET deleted_at = excluded.deleted_at",
                        params![hash, path, ts],
                    )
                    .map_err(|e| format!("记录照片删除失败：{}", db_err(e)))?;
                } else {
                    tx.execute(
                        "DELETE FROM photo_tombstone WHERE hash = ?1 AND path = ?2",
                        params![hash, path],
                    )
                    .map_err(|e| format!("撤销照片删除失败：{}", db_err(e)))?;
                }
            }
        }
        EntityKind::Library => {
            let kind = text_field(op, "kind");
            if !kind.is_empty() {
                tx.execute("DELETE FROM library_edit WHERE kind = ?1", params![kind])
                    .map_err(|e| format!("清空词库失败：{}", db_err(e)))?;
                let is_reset = text_field(op, "reset") == "1";
                let items = decode_library_items(&text_field(op, "items"));
                if is_reset {
                    // 恢复内置：本机不留覆盖，加载时回落导入基线。
                } else if items.is_empty() {
                    tx.execute(
                        "INSERT INTO library_edit(kind, position, phrase, advice, updated_at, is_empty)
                         VALUES(?1, -1, '', '', ?2, 1)",
                        params![kind, ts],
                    )
                    .map_err(|e| format!("记录词库清空失败：{}", db_err(e)))?;
                } else {
                    for (index, (phrase, advice)) in items.iter().enumerate() {
                        tx.execute(
                            "INSERT INTO library_edit(kind, position, phrase, advice, updated_at)
                             VALUES(?1,?2,?3,?4,?5)",
                            params![kind, index as i64, phrase, advice, ts],
                        )
                        .map_err(|e| format!("写入词库失败：{}", db_err(e)))?;
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// 恢复备份时的安全解压上限：覆盖单机数年业务量与 624 MB 级数据，同时防 zip bomb 撑爆磁盘。
const MAX_RESTORE_FILES: usize = 50_000;
const MAX_RESTORE_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_RESTORE_TOTAL_BYTES: u64 = 10 * 1024 * 1024 * 1024;

fn is_hidden_name(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn collect_files_recursive(
    dir: &Path,
    base: &Path,
    out: &mut Vec<(std::path::PathBuf, String)>,
) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|e| format!("读取目录失败 {}: {e}", dir.display()))?;
    let mut items: Vec<_> = entries.flatten().collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        // 跳过隐藏目录与缓存（例如 photos/.thumbs 缩略图缓存属于派生数据，不进备份）。
        if is_hidden_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("读取文件信息失败 {}: {e}", path.display()))?;
        // 不跟随符号链接或目录联接，避免循环递归或将备份目录外的文件打包进去。
        if is_symlink_or_reparse(&meta) {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        let ft = meta.file_type();
        if ft.is_dir() {
            collect_files_recursive(&path, base, out)?;
        } else if ft.is_file() {
            out.push((path, rel));
        }
    }
    Ok(())
}

/// 备份打包进度回调：(阶段说明, 已完成条目数, 总条目数)。总数为 0 表示尚不可估算。
pub type BackupProgress<'a> = &'a mut dyn FnMut(&str, usize, usize);

/// 把数据库快照、导入数据（import/*）与照片（photos/*）打成 zip，先写 .tmp 落盘再改名；失败自动清理 .tmp。
pub fn write_backup_zip(
    zip_path: &Path,
    snapshot: &Path,
    import_dir: &Path,
) -> Result<usize, String> {
    write_backup_zip_with_progress(zip_path, snapshot, import_dir, &mut |_, _, _| {})
}

/// 与 `write_backup_zip` 相同，但每处理一批文件就回报进度（照片动辄几百 MB，需要进度）。
pub fn write_backup_zip_with_progress(
    zip_path: &Path,
    snapshot: &Path,
    import_dir: &Path,
    progress: BackupProgress<'_>,
) -> Result<usize, String> {
    if let Some(dir) = zip_path.parent() {
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(dir);
        }
    }
    let tmp = zip_path.with_extension("zip.tmp");
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    let write_res = (|| -> Result<usize, String> {
        let mut entries = 0usize;
        progress("正在写入数据库快照", 0, 0);
        let file = std::fs::File::create(&tmp).map_err(|e| format!("创建备份失败：{e}"))?;
        let mut zip = ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file("itm.db", options)
            .map_err(|e| format!("写入数据库失败：{e}"))?;
        let mut db = std::fs::File::open(snapshot).map_err(|e| format!("读取快照失败：{e}"))?;
        std::io::copy(&mut db, &mut zip).map_err(|e| format!("写入数据库失败：{e}"))?;
        entries += 1;
        // 先数清总共要打包多少个文件，进度才有真实分母。
        let mut import_files: Vec<(std::path::PathBuf, std::ffi::OsString)> = Vec::new();
        if import_dir.is_dir() {
            for entry in std::fs::read_dir(import_dir)
                .map_err(|e| format!("读取导入目录失败：{e}"))?
                .filter_map(Result::ok)
            {
                if is_hidden_name(&entry.file_name()) {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if is_symlink_or_reparse(&meta) || !meta.file_type().is_file() {
                    continue;
                }
                import_files.push((path, entry.file_name()));
            }
            import_files.sort_by_key(|(_, name)| name.clone());
        }
        let mut photo_files: Vec<(std::path::PathBuf, String)> = Vec::new();
        let mut photos_root: Option<std::path::PathBuf> = None;
        if let Some(root) = import_dir.parent() {
            // 设备身份（sync/identity.bin）属于本机密钥，不进备份：
            // 备份复制到另一台机器恢复时不应克隆设备身份，换机后重新配对即可。
            let photos_dir = root.join("photos");
            if let Ok(meta) = std::fs::symlink_metadata(&photos_dir) {
                if !is_symlink_or_reparse(&meta) && meta.file_type().is_dir() {
                    collect_files_recursive(&photos_dir, &photos_dir, &mut photo_files)?;
                    photos_root = Some(photos_dir);
                }
            }
        }
        let total = 1 + import_files.len() + photo_files.len();
        let mut done = 1usize;
        progress("正在打包导入数据", done, total);
        for (path, file_name) in import_files {
            let name = file_name.to_string_lossy().replace('\\', "/");
            zip.start_file(format!("import/{name}"), options)
                .map_err(|e| format!("写入导入文件失败：{e}"))?;
            let mut f = std::fs::File::open(&path)
                .map_err(|e| format!("读取导入文件失败：{e}"))?;
            std::io::copy(&mut f, &mut zip)
                .map_err(|e| format!("写入导入文件失败：{e}"))?;
            entries += 1;
            done += 1;
            progress("正在打包导入数据", done, total);
        }
        if let Some(_root) = photos_root {
            let photo_options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored);
            for (path, rel) in photo_files {
                // 照片是体积大头：每张都回报一次，界面能一张一张往前走。
                progress(&format!("正在打包照片（{done} / {total}）"), done, total);
                zip.start_file(format!("photos/{rel}"), photo_options)
                    .map_err(|e| format!("写入照片失败：{e}"))?;
                let mut f = std::fs::File::open(&path)
                    .map_err(|e| format!("读取照片失败：{e}"))?;
                std::io::copy(&mut f, &mut zip)
                    .map_err(|e| format!("写入照片失败：{e}"))?;
                entries += 1;
                done += 1;
            }
        }
        // 同步配置（开关/手动地址/自动发现）：小文件，随备份走，换机恢复后同步设置不丢。
        // 设备身份 identity.bin 刻意不打包（换机应重新配对）。
        progress("正在写入同步配置", total, total);
        if let Some(root) = import_dir.parent() {
            let cfg = root.join("sync").join("config.json");
            if let Ok(bytes) = std::fs::read(&cfg) {
                zip.start_file("sync/config.json", options)
                    .map_err(|e| format!("写入同步配置失败：{e}"))?;
                use std::io::Write;
                zip.write_all(&bytes).map_err(|e| format!("写入同步配置失败：{e}"))?;
                entries += 1;
            }
        }
        progress("正在收尾写入磁盘", total, total);
        let _file = zip.finish().map_err(|e| format!("完成备份失败：{e}"))?;
        // 先落盘再改名：断电时最多留下 .zip.tmp，不会留下半个正式备份。
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("保存备份失败：{e}"))?;
        file.sync_all().map_err(|e| format!("保存备份失败：{e}"))?;
        drop(file);
        Ok(entries)
    })();
    let entries = match write_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&tmp, zip_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("保存备份失败：{e}"));
    }
    Ok(entries)
}

fn rollback_restore(
    moved_old: &[(std::path::PathBuf, std::path::PathBuf)],
    placed_new: &[std::path::PathBuf],
) -> Result<(), String> {
    for path in placed_new.iter().rev() {
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
    let mut errors: Vec<String> = Vec::new();
    for (original, backup) in moved_old.iter().rev() {
        if backup.exists() {
            if let Err(e) = std::fs::rename(backup, original) {
                errors.push(format!("{} → {}：{e}", backup.display(), original.display()));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

/// 从备份 zip 恢复：先解到 tmp 校验，再整体替换 `itm.db` / `import/` / `photos/`。
/// 任一步骤失败都会把当前数据原样放回；设备身份不随备份覆盖。
pub fn restore_backup_zip(zip_path: &Path, data_dir: &Path) -> Result<usize, String> {
    restore_backup_zip_with_limits(
        zip_path,
        data_dir,
        MAX_RESTORE_FILES,
        MAX_RESTORE_FILE_BYTES,
        MAX_RESTORE_TOTAL_BYTES,
    )
}

/// 与 `restore_backup_zip` 相同，但回报恢复进度（解包 + 校验 + 替换三段）。
pub fn restore_backup_zip_with_progress(
    zip_path: &Path,
    data_dir: &Path,
    progress: BackupProgress<'_>,
) -> Result<usize, String> {
    restore_backup_zip_inner(
        zip_path,
        data_dir,
        MAX_RESTORE_FILES,
        MAX_RESTORE_FILE_BYTES,
        MAX_RESTORE_TOTAL_BYTES,
        progress,
    )
}

fn restore_backup_zip_with_limits(
    zip_path: &Path,
    data_dir: &Path,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Result<usize, String> {
    restore_backup_zip_inner(
        zip_path,
        data_dir,
        max_files,
        max_file_bytes,
        max_total_bytes,
        &mut |_, _, _| {},
    )
}

fn restore_backup_zip_inner(
    zip_path: &Path,
    data_dir: &Path,
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
    progress: BackupProgress<'_>,
) -> Result<usize, String> {
    use std::path::PathBuf;
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打开备份失败：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("备份包损坏：{e}"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = data_dir
        .join("tmp")
        .join(format!("restore-{}-{nonce}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| format!("创建恢复临时目录失败：{e}"))?;

    let mut count = 0usize;
    let mut total_extracted = 0u64;
    let mut has_photos = false;
    let mut has_import = false;
    let archive_len = archive.len();
    progress("正在解包备份文件", 0, archive_len);
    let extracted = (|| -> Result<(), String> {
        use std::io::Read;
        for i in 0..archive.len() {
            let entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            // 每解一个条目就推进度：照片多时这一步占大多数时间。
            progress(&format!("正在解包备份文件（{} / {archive_len}）", i + 1), i + 1, archive_len);
            // 标准压缩工具重打包备份常含纯目录条目：合法前缀内的目录条目直接跳过。
            if entry.is_dir() || name.ends_with('/') {
                if name == "import/" || name == "sync/" {
                    continue;
                }
                if name == "photos/" {
                    continue;
                }
                if let Some(rest) = name.strip_prefix("photos/") {
                    let trimmed = rest.trim_end_matches('/');
                    if trimmed.is_empty() || rest.contains('\\') {
                        return Err(format!("备份包含非法路径：{name}"));
                    }
                    for comp in trimmed.split('/') {
                        if comp.is_empty() || comp == "." || comp == ".." || comp.contains(':') {
                            return Err(format!("备份包含非法路径：{name}"));
                        }
                    }
                    continue;
                }
                return Err(format!("备份包含未知条目：{name}"));
            }
            // 旧备份可能带 sync/identity.bin：忽略它，绝不覆盖本机设备身份。
            if name == "sync/identity.bin" {
                continue;
            }
            let out = if name == "itm.db" {
                staging.join("itm.db")
            } else if let Some(rest) = name.strip_prefix("import/") {
                if rest.is_empty()
                    || rest.contains('/')
                    || rest.contains('\\')
                    || rest.contains(':')
                    || rest == "."
                    || rest == ".."
                {
                    return Err(format!("备份包含非法路径：{name}"));
                }
                has_import = true;
                staging.join("import").join(rest)
            } else if let Some(rest) = name.strip_prefix("photos/") {
                if rest.is_empty() || rest.contains('\\') {
                    return Err(format!("备份包含非法路径：{name}"));
                }
                let mut rel = PathBuf::new();
                for comp in rest.split('/') {
                    if comp.is_empty() || comp == "." || comp == ".." || comp.contains(':') {
                        return Err(format!("备份包含非法路径：{name}"));
                    }
                    rel.push(comp);
                }
                has_photos = true;
                staging.join("photos").join(rel)
            } else if name == "sync/config.json" {
                staging.join("sync").join("config.json")
            } else {
                return Err(format!("备份包含未知条目：{name}"));
            };
            if count >= max_files {
                return Err(format!("备份文件数量超过上限（{max_files} 个）"));
            }
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("解包失败：{e}"))?;
            }
            let mut f = std::fs::File::create(&out).map_err(|e| format!("解包失败：{e}"))?;
            let remaining = max_total_bytes.saturating_sub(total_extracted);
            let file_budget = max_file_bytes.min(remaining);
            let mut limited = entry.take(file_budget.saturating_add(1));
            let written = std::io::copy(&mut limited, &mut f)
                .map_err(|e| format!("解包失败：{e}"))?;
            if written > max_file_bytes {
                return Err(format!(
                    "备份单个文件超过大小限制（{} 字节）：{name}",
                    max_file_bytes
                ));
            }
            if total_extracted.saturating_add(written) > max_total_bytes {
                return Err(format!(
                    "备份解压总大小超过限制（{} 字节）",
                    max_total_bytes
                ));
            }
            total_extracted += written;
            count += 1;
        }
        Ok(())
    })();
    if let Err(e) = extracted {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    if !staging.join("itm.db").is_file() {
        let _ = std::fs::remove_dir_all(&staging);
        return Err("备份缺少 itm.db".to_string());
    }
    // 坏快照、高版本库、空库或缺少核心表必须在替换前拦下；任一校验失败统一清理 staging。
    progress("正在校验备份数据库", archive_len, archive_len);
    let validate = (|| -> Result<(), String> {
        let candidate = staging.join("itm.db");
        let conn = rusqlite::Connection::open(&candidate)
            .map_err(|e| format!("备份数据库无法打开：{}", db_err(e)))?;
        let result: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|e| format!("备份数据库校验失败：{}", db_err(e)))?;
        if result != "ok" {
            return Err(format!("备份数据库已损坏：{result}"));
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|e| format!("读取备份数据库版本失败：{}", db_err(e)))?;
        if !(1..=SCHEMA_VERSION).contains(&version) {
            if version > SCHEMA_VERSION {
                return Err(format!(
                    "备份数据库版本（v{version}）高于当前程序支持的版本（v{SCHEMA_VERSION}），请升级程序后再恢复"
                ));
            }
            return Err("备份数据库不是有效的联齐消防工作台数据库（版本号为 0）".to_string());
        }
        let mut existing_tables = BTreeSet::new();
        {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                .map_err(|e| format!("读取备份数据库结构失败：{}", db_err(e)))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| format!("读取备份数据库结构失败：{}", db_err(e)))?;
            for row in rows {
                existing_tables.insert(
                    row.map_err(|e| format!("读取备份数据库结构失败：{}", db_err(e)))?,
                );
            }
        }
        let mut required: Vec<&str> = vec!["ledger_edit"];
        if version >= 2 {
            required.push("ledger_manual_extra");
        }
        if version >= 3 {
            required.push("inspection_extra");
        }
        if version >= 4 {
            required.push("inspection_edit");
        }
        if version >= 5 {
            required.push("finding_extra");
        }
        if version >= 6 {
            required.push("tenant_visit_extra");
        }
        if version >= 9 {
            required.push("op_log");
            required.push("sync_meta");
        }
        let missing: Vec<&str> = required
            .into_iter()
            .filter(|t| !existing_tables.contains(*t))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "备份数据库缺少核心数据表（{}），已取消恢复以保护当前数据",
                missing.join("、")
            ));
        }
        Ok(())
    })();
    if let Err(e) = validate {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    let old_dir = data_dir
        .join("tmp")
        .join(format!("restore-old-{}-{nonce}", std::process::id()));
    let _ = std::fs::remove_dir_all(&old_dir);
    std::fs::create_dir_all(&old_dir).map_err(|e| format!("创建恢复回滚目录失败：{e}"))?;

    let db = data_dir.join("itm.db");
    let import_dir = data_dir.join("import");
    let photos_dir = data_dir.join("photos");
    let mut moved_old: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut placed_new: Vec<PathBuf> = Vec::new();

    let swap = (|| -> Result<(), String> {
        progress("正在替换为本机数据（旧数据先留底）", archive_len, archive_len);
        // 1. 把所有将被替换的当前数据挪到回滚目录（同盘 rename，瞬间完成）。
        let move_old = |original: PathBuf, backup: PathBuf, moved: &mut Vec<(PathBuf, PathBuf)>| -> Result<(), String> {
            if original.exists() {
                // R_CFG：old_dir/sync 等子目录尚不存在时，rename 会因父目录缺失失败；与 place 一样先建父目录。
                if let Some(parent) = backup.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("创建恢复留底目录失败：{e}"))?;
                }
                std::fs::rename(&original, &backup).map_err(|e| {
                    format!("备份当前数据失败（{}）：{e}", original.display())
                })?;
                moved.push((original, backup));
            }
            Ok(())
        };
        move_old(db.clone(), old_dir.join("itm.db"), &mut moved_old)?;
        for suffix in ["-wal", "-shm"] {
            let orig = data_dir.join(format!("itm.db{suffix}"));
            let backup = old_dir.join(format!("itm.db{suffix}"));
            move_old(orig, backup, &mut moved_old)?;
        }
        // 总是替换导入数据与照片目录：备份里没有的目录恢复后应为空，不能残留旧文件。
        move_old(import_dir.clone(), old_dir.join("import"), &mut moved_old)?;
        move_old(photos_dir.clone(), old_dir.join("photos"), &mut moved_old)?;
        // 2. 把校验过的新数据整体放到位；任何一步失败由外层统一回滚。
        let place = |from: PathBuf, to: PathBuf, placed: &mut Vec<PathBuf>| -> Result<(), String> {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            std::fs::rename(&from, &to).map_err(|e| {
                format!("替换{}失败：{e}", to.display())
            })?;
            placed.push(to);
            Ok(())
        };
        place(staging.join("itm.db"), db.clone(), &mut placed_new)?;
        if has_import {
            place(staging.join("import"), import_dir.clone(), &mut placed_new)?;
        } else {
            std::fs::create_dir_all(&import_dir).map_err(|e| format!("创建导入目录失败：{e}"))?;
        }
        if has_photos {
            place(staging.join("photos"), photos_dir.clone(), &mut placed_new)?;
        } else {
            std::fs::create_dir_all(&photos_dir).map_err(|e| format!("创建照片目录失败：{e}"))?;
        }
        // 同步配置随备份恢复（设备身份 identity.bin 不受影响，绝不覆盖）。
        let cfg_from = staging.join("sync").join("config.json");
        if cfg_from.is_file() {
            let cfg_to = data_dir.join("sync").join("config.json");
            move_old(cfg_to.clone(), old_dir.join("sync").join("config.json"), &mut moved_old)?;
            place(cfg_from, cfg_to, &mut placed_new)?;
        }
        Ok(())
    })();
    if let Err(e) = swap {
        match rollback_restore(&moved_old, &placed_new) {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(&staging);
                let _ = std::fs::remove_dir_all(&old_dir);
                return Err(e);
            }
            Err(rb) => {
                // 回滚没做完时绝不能删 old_dir——那可能是旧数据的唯一副本。
                let _ = std::fs::remove_dir_all(&staging);
                return Err(format!(
                    "{e}；回滚未完成：{rb}。旧数据仍保留在 {}",
                    old_dir.display()
                ));
            }
        }
    }
    progress("正在清理临时文件", archive_len, archive_len);
    let _ = std::fs::remove_dir_all(&old_dir);
    let _ = std::fs::remove_dir_all(&staging);
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("store-{tag}-{}.db", std::process::id()))
    }

    #[test]
    fn save_read_and_reopen() {
        let path = temp_db("ledger");
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).unwrap();
            let edit = LedgerEdit {
                remark: "已现场复核".into(),
                repairer: "张帅旗".into(),
                close_date: "2026-12-15".into(),
            };
            store.save_ledger_edit("anomaly:x", &edit).unwrap();
            assert_eq!(store.ledger_edit("anomaly:x").unwrap(), Some(edit));
        }
        let store = Store::open(&path).unwrap();
        let edit = store.ledger_edit("anomaly:x").unwrap().unwrap();
        assert_eq!(edit.remark, "已现场复核");
        assert_eq!(store.all_ledger_edits().unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn restore_backup_zip_roundtrip() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("..").join("target").join("test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join(format!("restore-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(data.join("import")).unwrap();
        std::fs::write(data.join("import").join("report.json"), "{\"v\":1}").unwrap();
        let db = data.join("itm.db");
        let snap = dir.join(format!("restore-snap-{}.db", std::process::id()));
        let zip_path = dir.join(format!("restore-{}.zip", std::process::id()));
        {
            let mut store = Store::open(&db).unwrap();
            store.save_ledger_edit("anomaly:r", &LedgerEdit { remark: "原始".into(), ..Default::default() }).unwrap();
            store.backup_snapshot(&snap).unwrap();
            write_backup_zip(&zip_path, &snap, &data.join("import")).unwrap();
            store.save_ledger_edit("anomaly:r", &LedgerEdit { remark: "改过".into(), ..Default::default() }).unwrap();
        }
        std::fs::write(data.join("import").join("report.json"), "{\"v\":2}").unwrap();
        restore_backup_zip(&zip_path, &data).unwrap();
        let store = Store::open(&db).unwrap();
        assert_eq!(store.ledger_edit("anomaly:r").unwrap().unwrap().remark, "原始");
        assert!(std::fs::read_to_string(data.join("import").join("report.json")).unwrap().contains("1"));
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn restore_fails_cleanly_when_db_open() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("..").join("target").join("test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let data = dir.join(format!("restore-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(data.join("import")).unwrap();
        std::fs::write(data.join("import").join("report.json"), "{\"v\":1}").unwrap();
        let db = data.join("itm.db");
        let snap = dir.join(format!("restore-open-snap-{}.db", std::process::id()));
        let zip_path = dir.join(format!("restore-open-{}.zip", std::process::id()));
        {
            let mut store = Store::open(&db).unwrap();
            store.save_ledger_edit("anomaly:o", &LedgerEdit { remark: "备份内容".into(), ..Default::default() }).unwrap();
            store.backup_snapshot(&snap).unwrap();
            write_backup_zip(&zip_path, &snap, &data.join("import")).unwrap();
        }
        let mut store = Store::open(&db).unwrap();
        store.save_ledger_edit("anomaly:o", &LedgerEdit { remark: "当前内容".into(), ..Default::default() }).unwrap();
        // 库还开着时恢复必须报错，且当前数据保持原样（备份中没有任何文件被换入）。
        let err = restore_backup_zip(&zip_path, &data).expect_err("数据库占用时恢复应失败");
        assert!(err.contains("备份当前数据失败"), "{err}");
        assert!(db.is_file());
        assert!(!data.join("tmp").join("itm.db").exists());
        let current = store.ledger_edit("anomaly:o").unwrap().unwrap();
        assert_eq!(current.remark, "当前内容");
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.ledger_edit("anomaly:o").unwrap().unwrap().remark, "当前内容");
        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_file(&zip_path);
    }

    #[test]
    fn backup_snapshot_and_zip() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..").join("..").join("target").join("test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join(format!("bk-{}.db", std::process::id()));
        let snap = dir.join(format!("bk-snap-{}.db", std::process::id()));
        let zip_path = dir.join(format!("bk-{}.zip", std::process::id()));
        let import = dir.join(format!("bk-import-{}", std::process::id()));
        std::fs::create_dir_all(&import).unwrap();
        std::fs::write(import.join("report.json"), "{}").unwrap();
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_file(&zip_path);
        let mut store = Store::open(&db).unwrap();
        store.save_ledger_edit("anomaly:z", &LedgerEdit { remark: "备份".into(), ..Default::default() }).unwrap();
        store.backup_snapshot(&snap).unwrap();
        assert!(snap.is_file());
        let entries = write_backup_zip(&zip_path, &snap, &import).unwrap();
        assert_eq!(entries, 2, "itm.db + import/report.json");
        let f = std::fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        assert!(z.by_name("itm.db").is_ok());
        assert!(z.by_name("import/report.json").is_ok());
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&snap);
        let _ = std::fs::remove_file(&zip_path);
        let _ = std::fs::remove_dir_all(&import);
    }

    #[test]
    fn tenant_visit_crud() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("visit-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        store
            .add_tenant_visit(&TenantVisitEntry {
                id: "v1".into(),
                project: "项目".into(),
                tenant: "图书馆".into(),
                month: "2026-12".into(),
                date: "2026-12-15".into(),
                status: "异常".into(),
                advice: "整改".into(),
            })
            .unwrap();
        store
            .save_tenant_visit_edit("v1", "2026-12-16", "正常", "已复查")
            .unwrap();
        store.add_tenant_issue("q1", "v1", "灭火器过期").unwrap();
        assert_eq!(store.all_tenant_visits_extra().unwrap().len(), 1);
        assert_eq!(
            store.all_tenant_visit_edits().unwrap().get("v1").unwrap().2,
            "已复查"
        );
        assert_eq!(store.all_tenant_issues_extra().unwrap().len(), 1);
        store.delete_tenant_visit("v1").unwrap();
        assert!(store.all_tenant_visits_extra().unwrap().is_empty());
        assert!(store.all_tenant_issues_extra().unwrap().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn inspection_insert_and_read() {
        let path = temp_db("inspection");
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        store
            .add_inspection(&InspectionEntry {
                id: "i1".into(),
                project: "项目".into(),
                building: "图书馆".into(),
                month: "2026-12".into(),
                date: "2026-12-15".into(),
                handling: "已复查".into(),
            })
            .unwrap();
        let rows = store.all_inspections_extra().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].handling, "已复查");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn manual_ledger_insert_and_read() {
        let path = temp_db("manual");
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        store
            .add_manual_ledger(&ManualLedger {
                id: "m1".into(),
                project: "项目".into(),
                building: "图书馆".into(),
                month: "2026-12".into(),
                system: "应急照明".into(),
                desc: "应急灯不亮".into(),
                found_date: "2026-12-15".into(),
            })
            .unwrap();
        let rows = store.all_manual_ledger().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].desc, "应急灯不亮");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn upsert_updates_existing_row() {
        let path = temp_db("upsert");
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        store
            .save_ledger_edit("anomaly:y", &LedgerEdit { remark: "a".into(), ..Default::default() })
            .unwrap();
        store
            .save_ledger_edit("anomaly:y", &LedgerEdit { remark: "b".into(), ..Default::default() })
            .unwrap();
        assert_eq!(store.ledger_edit("anomaly:y").unwrap().unwrap().remark, "b");
        let _ = std::fs::remove_file(&path);
    }

    fn temp_dir(tag: &str) -> tempfile::TempDir {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix(&format!("recovery-{tag}-"))
            .tempdir_in(base)
            .unwrap()
    }

    fn put_edit(store: &mut Store, key: &str, remark: &str) {
        store
            .save_ledger_edit(
                key,
                &LedgerEdit {
                    remark: remark.into(),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn peer_public_keys_are_pinned() {
        let dir = temp_dir("peer");
        let mut store = Store::open(&dir.path().join("itm.db")).unwrap();
        let device = [7u8; 16];
        let ed = [1u8; 32];
        let x = [2u8; 32];
        assert!(store.peer_by_id(&device).unwrap().is_none());
        store.save_peer(&device, &ed, &x, "192.168.1.20:7837").unwrap();
        let row = store.peer_by_id(&device).unwrap().unwrap();
        assert_eq!(row.ed25519_pub, ed);
        assert_eq!(row.x25519_pub, x);
        assert_eq!(row.name, "192.168.1.20:7837");
        assert_eq!(store.peers().unwrap().len(), 1);
        // 重复保存只刷新时间，不覆盖公钥
        store.save_peer(&device, &[9u8; 32], &x, "再连一次").unwrap();
        let row = store.peer_by_id(&device).unwrap().unwrap();
        assert_eq!(row.ed25519_pub, ed);
        store.remove_peer(&device).unwrap();
        assert!(store.peer_by_id(&device).unwrap().is_none());
    }

    #[test]
    fn snapshot_is_a_point_in_time_copy() {
        let dir = temp_dir("snapshot");
        let data = dir.path().join("data");
        let mut store = Store::open(&data.join("itm.db")).unwrap();
        put_edit(&mut store, "a", "第一版");
        let snapshot = dir.path().join("snap.db");
        store.backup_snapshot(&snapshot).unwrap();
        put_edit(&mut store, "a", "第二版");
        drop(store);

        let snap = Store::open(&snapshot).unwrap();
        assert_eq!(
            snap.all_ledger_edits().unwrap().get("a").unwrap().remark,
            "第一版"
        );
    }

    #[test]
    fn backup_and_restore_include_photos_but_never_identity() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("photos-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let import = base.join("import");
        let owner = base.join("photos").join("proj").join("2026-10").join("1#");
        let sync_dir = base.join("sync");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(&owner).unwrap();
        std::fs::create_dir_all(&sync_dir).unwrap();
        std::fs::write(import.join("entities.ndjson"), b"one").unwrap();
        std::fs::write(owner.join("a.jpg"), [1u8, 2, 3, 4]).unwrap();
        std::fs::write(sync_dir.join("identity.bin"), b"ITMID1fake").unwrap();
        let db_path = base.join("itm.db");
        let store = Store::open(&db_path).unwrap();
        let snap = base.join("snap.db");
        store.backup_snapshot(&snap).unwrap();
        let zip_path = base.join("backup.zip");
        let entries = write_backup_zip(&zip_path, &snap, &import).unwrap();
        assert_eq!(entries, 3, "itm.db + import + photo；设备身份不进备份");
        {
            let f = std::fs::File::open(&zip_path).unwrap();
            let mut z = zip::ZipArchive::new(f).unwrap();
            assert!(z.by_name("sync/identity.bin").is_err());
        }
        std::fs::write(import.join("entities.ndjson"), b"changed").unwrap();
        std::fs::write(import.join("extra.ndjson"), b"extra").unwrap();
        std::fs::write(owner.parent().unwrap().join("extra.jpg"), [9u8]).unwrap();
        std::fs::write(sync_dir.join("identity.bin"), b"changed").unwrap();
        drop(store);
        restore_backup_zip(&zip_path, &base).unwrap();
        assert_eq!(std::fs::read(import.join("entities.ndjson")).unwrap(), b"one");
        assert!(!import.join("extra.ndjson").exists(), "整个 import 目录按备份替换");
        assert_eq!(std::fs::read(owner.join("a.jpg")).unwrap(), vec![1u8, 2, 3, 4]);
        assert!(!owner.parent().unwrap().join("extra.jpg").exists());
        assert_eq!(
            std::fs::read(sync_dir.join("identity.bin")).unwrap(),
            b"changed",
            "恢复不能覆盖本机设备身份"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_backup_with_identity_entry_is_ignored_on_restore() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("test-tmp")
            .join(format!("legacy-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sync")).unwrap();
        std::fs::write(base.join("sync/identity.bin"), b"local-identity").unwrap();
        let db_path = base.join("itm.db");
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .save_ledger_edit("a", &LedgerEdit { remark: "备份".into(), ..Default::default() })
                .unwrap();
        }
        let snap = base.join("snap.db");
        let store = Store::open(&db_path).unwrap();
        store.backup_snapshot(&snap).unwrap();
        drop(store);
        let zip_path = base.join("legacy.zip");
        {
            use std::io::Write;
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            let options = SimpleFileOptions::default();
            for (name, bytes) in [
                ("itm.db", std::fs::read(&snap).unwrap()),
                ("sync/identity.bin", b"from-backup".to_vec()),
            ] {
                zip.start_file(name, options).unwrap();
                zip.write_all(&bytes).unwrap();
            }
            zip.finish().unwrap();
        }
        restore_backup_zip(&zip_path, &base).unwrap();
        assert_eq!(
            std::fs::read(base.join("sync/identity.bin")).unwrap(),
            b"local-identity",
            "旧备份里的身份条目必须被忽略"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn combined_edit_saves_parent_and_child_atomically() {
        let path = temp_db("combined");
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).unwrap();
        store.add_inspection(&InspectionEntry {
            id: "ins-combo".into(),
            project: "P".into(),
            building: "B".into(),
            month: "2026-12".into(),
            date: "2026-12-20".into(),
            handling: "旧".into(),
        }).unwrap();
        store
            .save_inspection_edit_with_finding(
                "ins-combo",
                "2026-12-21",
                "已处理",
                Some(("find-combo", "喷淋系统", "压力不足")),
            )
            .unwrap();
        let edits = store.all_inspection_edits().unwrap();
        assert_eq!(
            edits.get("ins-combo"),
            Some(&("2026-12-21".to_string(), "已处理".to_string()))
        );
        let findings = store.all_findings_extra().unwrap();
        assert_eq!(findings, vec![("ins-combo".into(), "喷淋系统".into(), "压力不足".into())]);

        store.add_tenant_visit(&TenantVisitEntry {
            id: "visit-combo".into(),
            project: "P".into(),
            tenant: "食堂".into(),
            month: "2026-12".into(),
            date: "2026-12-20".into(),
            status: "旧".into(),
            advice: "旧".into(),
        }).unwrap();
        store
            .save_tenant_visit_edit_with_issue(
                "visit-combo",
                "2026-12-22",
                "异常",
                "整改",
                Some(("issue-combo", "灭火器过期")),
            )
            .unwrap();
        let vedits = store.all_tenant_visit_edits().unwrap();
        assert_eq!(
            vedits.get("visit-combo"),
            Some(&("2026-12-22".to_string(), "异常".to_string(), "整改".to_string()))
        );
        let issues = store.all_tenant_issues_extra().unwrap();
        assert_eq!(issues, vec![("visit-combo".into(), "灭火器过期".into())]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn open_rejects_corrupt_database() {
        let path = temp_db("corrupt-open");
        std::fs::write(&path, vec![0xAAu8; 8192]).unwrap();
        assert!(Store::open(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn restore_overwrites_changes_atomically() {
        let dir = temp_dir("restore");
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("import")).unwrap();
        std::fs::write(data.join("import/x.ndjson"), b"one").unwrap();
        let mut store = Store::open(&data.join("itm.db")).unwrap();
        put_edit(&mut store, "a", "备份前");
        let snapshot = dir.path().join("snap.db");
        store.backup_snapshot(&snapshot).unwrap();
        let zip_path = dir.path().join("backup.zip");
        write_backup_zip(&zip_path, &snapshot, &data.join("import")).unwrap();

        put_edit(&mut store, "a", "备份后");
        std::fs::write(data.join("import/x.ndjson"), b"two").unwrap();
        drop(store);

        restore_backup_zip(&zip_path, &data).unwrap();
        let mut restored = Store::open(&data.join("itm.db")).unwrap();
        assert_eq!(
            restored.all_ledger_edits().unwrap().get("a").unwrap().remark,
            "备份前"
        );
        assert_eq!(std::fs::read(data.join("import/x.ndjson")).unwrap(), b"one");
        put_edit(&mut restored, "b", "恢复后新增");
        assert_eq!(restored.all_ledger_edits().unwrap().len(), 2);
    }

    #[test]
    fn corrupt_zip_keeps_current_database() {
        let dir = temp_dir("badzip");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut store = Store::open(&data.join("itm.db")).unwrap();
        put_edit(&mut store, "a", "仍然在");
        drop(store);

        let bad = dir.path().join("bad.zip");
        std::fs::write(&bad, b"not a zip at all").unwrap();
        assert!(restore_backup_zip(&bad, &data).is_err());

        let store = Store::open(&data.join("itm.db")).unwrap();
        assert_eq!(
            store.all_ledger_edits().unwrap().get("a").unwrap().remark,
            "仍然在"
        );
    }

    #[test]
    fn corrupt_snapshot_keeps_current_database() {
        let dir = temp_dir("badsnap");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut store = Store::open(&data.join("itm.db")).unwrap();
        put_edit(&mut store, "a", "仍然在");
        drop(store);

        let zip_path = dir.path().join("bad-snapshot.zip");
        {
            use std::io::Write;
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            zip.start_file("itm.db", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"SQLite format 3\0 but truncated").unwrap();
            zip.finish().unwrap();
        }
        assert!(restore_backup_zip(&zip_path, &data).is_err());

        let store = Store::open(&data.join("itm.db")).unwrap();
        assert_eq!(
            store.all_ledger_edits().unwrap().get("a").unwrap().remark,
            "仍然在"
        );
    }

    #[test]
    fn quarantine_confirmation_is_atomic_and_persistent() {
        let dir = temp_dir("quarantine");
        let db = dir.path().join("itm.db");
        let mut store = Store::open(&db).unwrap();
        let entry = ManualLedger {
            id: "m-quarantine-1".into(),
            project: "项目".into(),
            building: "3#公寓".into(),
            month: "2026-10".into(),
            system: "防烟排烟系统".into(),
            desc: "风机未动作".into(),
            found_date: "2026-10-23".into(),
        };
        let edit = LedgerEdit {
            remark: "已修复".into(),
            repairer: "张三".into(),
            close_date: "2026-11-01".into(),
        };
        store.confirm_quarantine("lg_abc", &entry, &edit).unwrap();
        assert!(store.all_quarantine_confirmed().unwrap().contains("lg_abc"));
        let manual = store.all_manual_ledger().unwrap();
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0].desc, "风机未动作");
        let edits = store.all_ledger_edits().unwrap();
        assert_eq!(edits.get("manual:m-quarantine-1").unwrap().remark, "已修复");
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert!(reopened.all_quarantine_confirmed().unwrap().contains("lg_abc"));
        assert_eq!(reopened.all_manual_ledger().unwrap().len(), 1);
    }

    #[test]
    fn sqlite_errors_are_chinese() {
        let locked = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5), // SQLITE_BUSY
            Some("database is locked".into()),
        );
        let msg = db_err(locked);
        assert!(msg.contains("占用"), "{msg}");
        let corrupt = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(11), // SQLITE_CORRUPT
            None,
        );
        assert!(db_err(corrupt).contains("损坏"));
        let full = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(13), // SQLITE_FULL
            None,
        );
        assert!(db_err(full).contains("磁盘空间不足"));
        assert!(!db_err(rusqlite::Error::QueryReturnedNoRows).contains("Query"));
    }

    #[test]
    fn device_keys_are_cached_and_reloaded() {
        let dir = temp_dir("device-keys");
        let db = dir.path().join("itm.db");
        let mut store = Store::open(&db).unwrap();
        let dev = [7u8; 16];
        let pubkey = [9u8; 32];
        store.upsert_device_key(&dev, &pubkey).unwrap();
        let keys = store.device_keys().unwrap();
        assert!(keys.iter().any(|(d, p)| *d == dev && *p == pubkey));
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert!(reopened.device_keys().unwrap().iter().any(|(d, p)| *d == dev && *p == pubkey));
    }

    #[test]
    fn backup_path_traversal_is_rejected() {
        let dir = temp_dir("traversal");
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let zip_path = dir.path().join("evil.zip");
        {
            use std::io::Write;
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = ZipWriter::new(file);
            zip.start_file("import/../../evil.txt", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"evil").unwrap();
            zip.finish().unwrap();
        }
        assert!(restore_backup_zip(&zip_path, &data).is_err());
        assert!(!dir.path().join("evil.txt").exists());
    }
    #[test]
    fn v14_database_migrates_to_stable_uuid_entities_idempotently() {
        let dir = temp_dir("v14-mig");
        let db = dir.path().join("itm.db");
        drop(Store::open(&db).unwrap());
        let legacy_project = "甲项目";
        let legacy_building_key = format!("{legacy_project}|1号楼");
        let legacy_building = Id128::derive("building", &[&legacy_building_key]);
        let mut fields = BTreeMap::new();
        fields.insert("project_id".into(), Value::text(legacy_project));
        fields.insert("name".into(), Value::text("1号楼"));
        fields.insert("systems".into(), Value::text("消火栓系统"));
        fields.insert("deleted".into(), Value::Bool(false));
        let old_op = Op::new(
            DeviceId::from_bytes([6; 16]),
            1,
            Hlc::new(1000, 0),
            Deps::new(),
            EntityKind::Building,
            legacy_building,
            fields,
            ZERO_HASH,
        );
        let old_hash = old_op.hash();
        let old_record = old_op.encode_record();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "DELETE FROM project_entity;
                 DELETE FROM building_entity;
                 DELETE FROM tenant_entity;
                 DELETE FROM entity_alias;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_edit(project_key,name,maint_unit,maint_people,tech_lead,staff,ignored_months,ignored_tenants,deleted,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,11)",
                params![
                    legacy_project,
                    "甲项目显示名",
                    "联齐",
                    "张三",
                    "李四",
                    "张三、李四",
                    r#"{"2026-12":["1号楼"]}"#,
                    "{}"
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO building_edit(project_id,name,systems,deleted,updated_at) VALUES(?1,?2,?3,0,12)",
                params![legacy_project, "1号楼", "消火栓系统"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenant_edit(project_id,name,deleted,updated_at) VALUES(?1,?2,0,13)",
                params![legacy_project, "某超市"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO op_log(device_id,seq,op_hash,entity_id,kind,record,received_at)
                 VALUES(?1,1,?2,?3,'building',?4,1)",
                params![
                    DeviceId::from_bytes([6; 16]).to_hex(),
                    &old_hash[..],
                    legacy_building.to_hex(),
                    old_record
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO inspection_extra(id,project,building,month,date,handling,created_at)
                 VALUES('old-i','甲项目显示名','1号楼','2026-12','2026-12-01','',1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tenant_visit_extra(id,project,tenant,month,date,status,advice,created_at)
                 VALUES('old-v','甲项目显示名','某超市','2026-12','2026-12-02','正常','',1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO ledger_manual_extra(id,project,building,month,system,desc,found_date,created_at)
                 VALUES('old-m','甲项目显示名','1号楼','2026-12','','问题','2026-12-01',1)",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA user_version = 14;").unwrap();
        }
        let canonical_project = Id128::derive("project", &[legacy_project]).to_hex();
        let canonical_building = legacy_building_id(legacy_project, "1号楼");
        let canonical_tenant = legacy_tenant_id(legacy_project, "某超市");
        let mut store = Store::open(&db).unwrap();
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let projects = store.all_project_edits().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].key, canonical_project);
        assert_eq!(projects[0].legacy_key, legacy_project);
        assert_eq!(projects[0].name, "甲项目显示名");
        assert_eq!(projects[0].ignored_months, r#"{"2026-12":["1号楼"]}"#);
        let buildings = store.all_building_entities().unwrap();
        assert_eq!(buildings.len(), 1);
        assert_eq!(buildings[0].id, canonical_building);
        assert_eq!(buildings[0].project_id, canonical_project);
        assert_eq!(buildings[0].name, "1号楼");
        let tenants = store.all_tenant_entities().unwrap();
        assert_eq!(tenants.len(), 1);
        assert_eq!(tenants[0].id, canonical_tenant);
        assert_eq!(tenants[0].project_id, canonical_project);
        let alias: String = store
            .conn
            .query_row(
                "SELECT canonical_id FROM entity_alias WHERE legacy_id=?1 AND kind='building'",
                params![legacy_building.to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alias, canonical_building);
        let inspections = [(
            "old-i".to_string(),
            canonical_project.clone(),
            canonical_building.clone(),
        )];
        let visits = [(
            "old-v".to_string(),
            canonical_project.clone(),
            canonical_tenant.clone(),
        )];
        let manual = [("old-m".to_string(), canonical_project.clone())];
        assert_eq!(
            store.backfill_identity_refs(&inspections, &visits, &manual).unwrap(),
            3
        );
        assert_eq!(
            store.backfill_identity_refs(&inspections, &visits, &manual).unwrap(),
            0,
            "回填必须只补空列，重复执行安全"
        );
        let insp = store.all_inspections_extra_refs().unwrap();
        assert_eq!(insp.len(), 1);
        assert_eq!(insp[0].project_id, canonical_project);
        assert_eq!(insp[0].building_id, canonical_building);
        let saved_visits = store.all_tenant_visits_extra_refs().unwrap();
        assert_eq!(saved_visits[0].project_id, canonical_project);
        assert_eq!(saved_visits[0].tenant_id, canonical_tenant);
        let saved_manual = store.all_manual_ledger_records().unwrap();
        assert_eq!(saved_manual[0].project_id, canonical_project);
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.all_project_edits().unwrap().len(), 1);
        assert_eq!(reopened.all_building_entities().unwrap().len(), 1);
        assert_eq!(reopened.all_tenant_entities().unwrap().len(), 1);
        assert_eq!(
            reopened.all_building_entities().unwrap()[0].id,
            canonical_building
        );
    }

    #[test]
    fn tenant_order_persists_and_survives_meta_edits() {
        let dir = temp_dir("tenant-order");
        let db = dir.path().join("itm.db");
        let project = Id128::derive("project", &["排序项目"]).to_hex();
        let a = Id128::derive("tenant", &["排序项目", "A单位"]).to_hex();
        let b = Id128::derive("tenant", &["排序项目", "B单位"]).to_hex();
        {
            let store = Store::open(&db).unwrap();
            assert_eq!(store.all_project_edits().unwrap(), Vec::new());
        }
        let mut store = Store::open(&db).unwrap();
        store
            .save_project_meta(&project, "排序项目", "联齐", "张三", "", "")
            .unwrap();
        store.save_tenant(&project, "A单位", false).unwrap();
        store.save_tenant(&project, "B单位", false).unwrap();
        store
            .save_tenant_order(&project, &format!("{b}\n{a}"))
            .unwrap();
        let row = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == project)
            .unwrap();
        assert_eq!(row.tenant_order, format!("{b}\n{a}"));

        // 改项目信息不能把排序冲掉（空值不覆盖）。
        store
            .save_project_meta(&project, "排序项目改名", "联齐", "张三", "", "")
            .unwrap();
        let row = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == project)
            .unwrap();
        assert_eq!(row.name, "排序项目改名");
        assert_eq!(row.tenant_order, format!("{b}\n{a}"));

        // 改名承租单位也不该丢排序（排序存的是 ID）。
        store
            .save_tenant_entity(&b, &project, "B单位新名", false)
            .unwrap();
        let row = store
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == project)
            .unwrap();
        assert_eq!(row.tenant_order, format!("{b}\n{a}"));
    }

    #[test]
    fn empty_project_fields_and_building_systems_can_be_cleared() {
        let dir = temp_dir("clear-fields");
        let db = dir.path().join("itm.db");
        let project = Id128::derive("project", &["清空项目"]).to_hex();
        let b = Id128::derive("building", &["清空项目", "1号楼"]).to_hex();
        {
            let mut store = Store::open(&db).unwrap();
            store
                .save_project_meta(&project, "清空项目", "联齐", "张三", "李四", "王五")
                .unwrap();
            store
                .save_building_entity(
                    &b,
                    &project,
                    "1号楼",
                    &["消火栓系统".into(), "应急照明".into()],
                    false,
                )
                .unwrap();
            store
                .save_project_meta(&project, "清空项目", "", "", "", "")
                .unwrap();
            store
                .save_building_entity(&b, &project, "1号楼", &[], false)
                .unwrap();
            let row = store
                .all_project_edits()
                .unwrap()
                .into_iter()
                .find(|r| r.key == project)
                .unwrap();
            assert_eq!(row.maint_unit, "");
            assert_eq!(row.maint_people, "");
            assert_eq!(row.tech_lead, "");
            assert_eq!(row.staff, "");
            let buildings = store.all_building_entities().unwrap();
            assert_eq!(buildings.len(), 1);
            assert_eq!(buildings[0].systems, "");
        }
        let reopened = Store::open(&db).unwrap();
        let row = reopened
            .all_project_edits()
            .unwrap()
            .into_iter()
            .find(|r| r.key == project)
            .unwrap();
        assert_eq!(row.maint_unit, "");
        assert_eq!(row.staff, "");
        assert_eq!(reopened.all_building_entities().unwrap()[0].systems, "");
        // 只改排序的局部 Op 不能把其它字段冲成空。
        // （由 save_tenant_order 只携带 id/tenant_order 验证）
    }

    struct DummySigner([u8; 16], [u8; 32]);
    impl OpSigner for DummySigner {
        fn device(&self) -> DeviceId {
            DeviceId::from_bytes(self.0)
        }
        fn sign(&self, _bytes: &[u8]) -> [u8; 64] {
            [0u8; 64]
        }
        fn ed25519_public(&self) -> [u8; 32] {
            self.1
        }
    }

    #[test]
    fn photo_tombstone_records_revives_and_propagates() {
        let dir = temp_dir("photo-tomb");
        let hash = "ab".repeat(32);
        let mut a = Store::open(&dir.path().join("a.db")).unwrap();
        let mut b = Store::open(&dir.path().join("b.db")).unwrap();
        a.enable_sync(Box::new(DummySigner([1; 16], [11; 32]))).unwrap();
        b.enable_sync(Box::new(DummySigner([2; 16], [12; 32]))).unwrap();

        a.tombstone_photo(&hash).unwrap();
        assert!(a.photo_tombstones().unwrap().contains(&hash));
        assert!(a.tombstone_photo("not-a-hash").is_err());
        a.revive_photo(&hash).unwrap();
        assert!(!a.photo_tombstones().unwrap().contains(&hash));
        a.tombstone_photo(&hash).unwrap();
        assert!(a.photo_tombstones().unwrap().contains(&hash));

        let ops = a.ops_after(DeviceId::from_bytes([1; 16]), 0, 10).unwrap();
        assert_eq!(ops.len(), 3);
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert!(b.photo_tombstones().unwrap().contains(&hash), "墓碑应随操作日志同步到对端");
        drop(a);
        let reopened = Store::open(&dir.path().join("a.db")).unwrap();
        assert!(reopened.photo_tombstones().unwrap().contains(&hash), "重开库后墓碑仍在");
    }

    #[test]
    fn photo_tombstone_conflict_resolves_by_hlc() {
        let dir = temp_dir("photo-tomb-conflict");
        let mut c = Store::open(&dir.path().join("c.db")).unwrap();
        c.enable_sync(Box::new(DummySigner([3; 16], [13; 32]))).unwrap();
        let mk = |hash: &str, device: [u8; 16], ms: u64, deleted: bool| {
            let mut fields = BTreeMap::new();
            fields.insert("hash".to_string(), Value::text(hash));
            fields.insert("deleted".to_string(), Value::Bool(deleted));
            Op::new(
                DeviceId::from_bytes(device),
                1,
                Hlc::new(ms, 0),
                Deps::new(),
                EntityKind::PhotoTombstone,
                Id128::derive(EntityKind::PhotoTombstone.tag(), &[hash]),
                fields,
                ZERO_HASH,
            )
        };
        let delete_newer = "11".repeat(32);
        c.apply_remote_op(&mk(&delete_newer, [1; 16], 5000, true)).unwrap();
        c.apply_remote_op(&mk(&delete_newer, [2; 16], 4000, false)).unwrap();
        assert!(c.photo_tombstones().unwrap().contains(&delete_newer), "并发时 HLC 较新的删除胜出");
        assert!(!c.conflicts().unwrap().is_empty(), "落败的并发复活必须进冲突收件箱");

        let revive_newer = "22".repeat(32);
        c.apply_remote_op(&mk(&revive_newer, [4; 16], 4000, true)).unwrap();
        c.apply_remote_op(&mk(&revive_newer, [5; 16], 5000, false)).unwrap();
        assert!(!c.photo_tombstones().unwrap().contains(&revive_newer), "并发时 HLC 较新的复活胜出");
    }

    #[test]
    fn library_edits_persist_and_sync_to_peer() {
        let dir = temp_dir("library-sync");
        let mut a = Store::open(&dir.path().join("a.db")).unwrap();
        let mut b = Store::open(&dir.path().join("b.db")).unwrap();
        a.enable_sync(Box::new(DummySigner([1; 16], [11; 32]))).unwrap();
        b.enable_sync(Box::new(DummySigner([2; 16], [12; 32]))).unwrap();

        let problems = vec![
            ("灭火器过期".to_string(), "更换灭火器".to_string()),
            ("疏散通道堵塞".to_string(), "立即清理通道".to_string()),
        ];
        a.library_replace("problem", &problems).unwrap();
        let notes = vec![("已联系负责人".to_string(), String::new())];
        a.library_replace("note", &notes).unwrap();
        assert_eq!(a.library_get("problem").unwrap(), problems);
        assert_eq!(a.library_get("note").unwrap(), notes);

        // 词库必须产生可同步的 Op，而不是只写本地表。
        let ops = a.ops_after(DeviceId::from_bytes([1; 16]), 0, 10).unwrap();
        assert!(!ops.is_empty(), "保存词库必须写入操作日志");
        assert!(ops.iter().any(|op| op.kind == EntityKind::Library));
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert_eq!(b.library_get("problem").unwrap(), problems, "词库应同步到对端");
        assert_eq!(b.library_get("note").unwrap(), notes);

        // 整表替换语义：再存一次只剩一条，对端也必须跟着只剩一条。
        let smaller = vec![("灭火器过期".to_string(), "补配灭火器".to_string())];
        a.library_replace("problem", &smaller).unwrap();
        let ops = a.ops_after(DeviceId::from_bytes([1; 16]), ops.last().unwrap().seq, 10).unwrap();
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert_eq!(b.library_get("problem").unwrap(), smaller);

        // 恢复内置：本地清空，对端同步后也清空。
        a.library_reset("note").unwrap();
        assert!(a.library_get("note").unwrap().is_empty());
        let ops = a.ops_after(DeviceId::from_bytes([1; 16]), 0, 20).unwrap();
        for op in &ops {
            let _ = b.apply_remote_op(op);
        }
        assert!(b.library_get("note").unwrap().is_empty(), "恢复内置后对端词库也应清空");
    }

    #[test]
    fn library_is_included_in_initial_ops() {
        let dir = temp_dir("library-initial-ops");
        let db = dir.path().join("a.db");
        let mut store = Store::open(&db).unwrap();
        // 未启用同步前先本地写一份词库（直接落表，模拟旧版本/导入数据）。
        store
            .conn
            .execute(
                "INSERT INTO library_edit(kind, position, phrase, advice, updated_at)
                 VALUES('problem', 0, '灭火器过期', '更换灭火器', 1)",
                [],
            )
            .unwrap();
        store.enable_sync(Box::new(DummySigner([3; 16], [13; 32]))).unwrap();
        let n = store.ensure_initial_ops().unwrap();
        assert!(n > 0, "首次启用同步应把已有词库转成 Op");
        let ops = store.ops_after(DeviceId::from_bytes([3; 16]), 0, 50).unwrap();
        assert!(
            ops.iter().any(|op| op.kind == EntityKind::Library),
            "ensure_initial_ops 必须覆盖词库"
        );
    }

    #[test]
    fn library_empty_clears_and_stays_cleared_after_reset_then_save() {
        let dir = temp_dir("library-empty-semantics");
        let db = dir.path().join("a.db");
        let mut store = Store::open(&db).unwrap();
        store.enable_sync(Box::new(DummySigner([7; 16], [17; 32]))).unwrap();

        // 默认没编辑过：不应算 touched（调用方才会回落到导入基线）。
        assert!(!store.library_touched("problem").unwrap());

        // 用户主动清空：写墓碑，touched 为真、读出为空。
        store.library_replace("problem", &[]).unwrap();
        assert!(store.library_touched("problem").unwrap(), "主动清空必须留下墓碑");
        assert!(store.library_get("problem").unwrap().is_empty());

        // 恢复内置：清掉本机记录，touched 回到 false（加载时回落导入基线）。
        store.library_reset("problem").unwrap();
        assert!(!store.library_touched("problem").unwrap(), "恢复内置必须清掉墓碑");

        // 关键回归：reset 之后再正常保存，不能被残留的 reset=1 当成「恢复内置」而丢词条。
        let items = vec![("灭火器过期".to_string(), "更换灭火器".to_string())];
        store.library_replace("problem", &items).unwrap();
        assert_eq!(store.library_get("problem").unwrap(), items);
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(
            reopened.library_get("problem").unwrap(),
            items,
            "reset 后保存的词条重启必须还在"
        );
        assert!(reopened.library_touched("problem").unwrap());
    }

    #[test]
    fn library_cleared_state_survives_reload_and_syncs() {
        let dir = temp_dir("library-cleared-sync");
        let mut a = Store::open(&dir.path().join("a.db")).unwrap();
        let mut b = Store::open(&dir.path().join("b.db")).unwrap();
        a.enable_sync(Box::new(DummySigner([8; 16], [18; 32]))).unwrap();
        b.enable_sync(Box::new(DummySigner([9; 16], [19; 32]))).unwrap();
        a.library_replace("note", &[("已联系".to_string(), String::new())]).unwrap();
        let ops = a.ops_after(DeviceId::from_bytes([8; 16]), 0, 10).unwrap();
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert_eq!(b.library_get("note").unwrap().len(), 1);

        // A 清空后同步：B 也必须变成「已清空」，且重启后仍为空。
        a.library_replace("note", &[]).unwrap();
        let ops = a
            .ops_after(DeviceId::from_bytes([8; 16]), ops.last().unwrap().seq, 10)
            .unwrap();
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert!(b.library_get("note").unwrap().is_empty(), "清空应同步到对端");
        assert!(b.library_touched("note").unwrap(), "对端也应认为已编辑（清空）");
        drop(b);
        let reopened = Store::open(&dir.path().join("b.db")).unwrap();
        assert!(reopened.library_get("note").unwrap().is_empty(), "对端重启后仍是清空状态");
    }

    #[test]
    fn library_ops_backfill_when_op_log_is_not_empty() {
        let dir = temp_dir("library-backfill");
        let db = dir.path().join("a.db");
        let mut store = Store::open(&db).unwrap();
        // 模拟升级前已有词库但还没有 Library Op：直接写表，并先产生一条非词库 Op。
        store
            .conn
            .execute(
                "INSERT INTO library_edit(kind, position, phrase, advice, updated_at)
                 VALUES('problem', 0, '压力不足', '检修管网', 1)",
                [],
            )
            .unwrap();
        store.enable_sync(Box::new(DummySigner([10; 16], [20; 32]))).unwrap();
        store.add_manual_ledger(&ManualLedger {
            id: "m1".into(),
            project: "P".into(),
            building: "B".into(),
            month: "2026-12".into(),
            system: "S".into(),
            desc: "d".into(),
            found_date: "2026-12-01".into(),
        })
        .unwrap();
        assert!(store.op_count().unwrap() > 0, "此时 op_log 非空");
        let n = store.ensure_initial_ops().unwrap();
        assert!(n > 0, "op_log 非空时也应补写缺失的词库 Op");
        let ops = store.ops_after(DeviceId::from_bytes([10; 16]), 0, 50).unwrap();
        assert!(
            ops.iter().any(|op| op.kind == EntityKind::Library),
            "升级后本地已有词库必须补成 Library Op"
        );
        // 已经补过就不该重复补。
        assert_eq!(store.ensure_initial_ops().unwrap(), 0);
    }

    #[test]
    fn library_concurrent_reset_and_save_adopts_loser_without_stale_reset() {
        let dir = temp_dir("library-conflict-reset");
        let mut c = Store::open(&dir.path().join("c.db")).unwrap();
        c.enable_sync(Box::new(DummySigner([11; 16], [21; 32]))).unwrap();
        let kind = "problem";
        let entity = Id128::derive(EntityKind::Library.tag(), &[kind]);
        let mk = |device: [u8; 16], seq: u64, ms: u64, items: &str, reset: &str, deleted: bool| {
            let mut fields = BTreeMap::new();
            fields.insert("kind".to_string(), Value::text(kind));
            fields.insert("items".to_string(), Value::text(items));
            fields.insert("reset".to_string(), Value::text(reset));
            fields.insert("deleted".to_string(), Value::Bool(deleted));
            Op::new(
                DeviceId::from_bytes(device),
                seq,
                Hlc::new(ms, 0),
                Deps::new(),
                EntityKind::Library,
                entity,
                fields,
                ZERO_HASH,
            )
        };
        // 并发：A 恢复内置（reset=1、空、deleted），B 正常保存（reset=0、非空）。
        let a = mk([1; 16], 1, 9000, "", "1", true);
        let b = mk([2; 16], 1, 8000, "灭火器过期\t更换灭火器", "0", false);
        c.apply_remote_op(&a).unwrap();
        c.apply_remote_op(&b).unwrap();
        // A 时间更晚获胜：此时应为「恢复内置」= 本机无覆盖。
        assert!(!c.library_touched(kind).unwrap(), "恢复内置不应留下本机记录");
        // 冲突收件箱里应有落败的 items；采纳落败值后必须真的显示 B 的词库，
        // 不能被遗留的 reset=1 又清空（正是这条防止的回归）。
        let conflicts = c.conflicts().unwrap();
        let items_conflict = conflicts
            .iter()
            .find(|x| x.kind == "library" && x.field == "items")
            .expect("并发整表保存的 items 应进冲突收件箱")
            .clone();
        c.resolve_conflict(
            &items_conflict.entity_id,
            "items",
            &items_conflict.loser_device,
            items_conflict.loser_seq,
            true,
        )
        .unwrap();
        assert_eq!(
            c.library_get(kind).unwrap(),
            vec![("灭火器过期".to_string(), "更换灭火器".to_string())],
            "采纳落败词库后必须真正生效，不能被旧 reset=1 清空"
        );
    }

    #[test]
    fn library_multiline_advice_roundtrips_exactly() {
        let dir = temp_dir("library-multiline");
        let db = dir.path().join("a.db");
        let mut store = Store::open(&db).unwrap();
        store.enable_sync(Box::new(DummySigner([12; 16], [22; 32]))).unwrap();
        let items = vec![
            (
                "灭火器过期".to_string(),
                "1. 立即更换灭火器\n2. 建立月度检查记录".to_string(),
            ),
            (
                "反斜杠与制表符".to_string(),
                "路径 C:\\temp\\x\t第二列".to_string(),
            ),
        ];
        store.library_replace("problem", &items).unwrap();
        assert_eq!(
            store.library_get("problem").unwrap(),
            items,
            "多行建议与反斜杠/制表符必须原样往返，不能被压成空格"
        );
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.library_get("problem").unwrap(), items, "重开库后仍原样");
    }

    #[test]
    fn library_deleted_conflict_adopt_actually_changes_state() {
        let dir = temp_dir("library-conflict-deleted");
        let mut c = Store::open(&dir.path().join("c.db")).unwrap();
        c.enable_sync(Box::new(DummySigner([13; 16], [23; 32]))).unwrap();
        let kind = "note";
        let entity = Id128::derive(EntityKind::Library.tag(), &[kind]);
        let mk = |device: [u8; 16], seq: u64, ms: u64, items: &str, deleted: bool| {
            let mut fields = BTreeMap::new();
            fields.insert("kind".to_string(), Value::text(kind));
            fields.insert("items".to_string(), Value::text(items));
            fields.insert("reset".to_string(), Value::text("0"));
            fields.insert("deleted".to_string(), Value::Bool(deleted));
            Op::new(
                DeviceId::from_bytes(device),
                seq,
                Hlc::new(ms, 0),
                Deps::new(),
                EntityKind::Library,
                entity,
                fields,
                ZERO_HASH,
            )
        };
        // A（更晚）把词库置空，B（更早）有一条常用语；deleted 字段冲突。
        c.apply_remote_op(&mk([1; 16], 1, 9000, "", true)).unwrap();
        c.apply_remote_op(&mk([2; 16], 1, 8000, "已联系负责人", false))
            .unwrap();
        assert!(c.library_get(kind).unwrap().is_empty());
        let conflict = c
            .conflicts()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == "library" && x.field == "deleted")
            .expect("deleted 并发应进冲突收件箱");
        c.resolve_conflict(
            &conflict.entity_id,
            "deleted",
            &conflict.loser_device,
            conflict.loser_seq,
            true,
        )
        .unwrap();
        // 采用落败的 deleted 后必须真的把词库还回来（不能提示成功却毫无变化）。
        assert_eq!(
            c.library_get(kind).unwrap(),
            vec![("已联系负责人".to_string(), String::new())],
            "采纳落败的 deleted 必须整组生效"
        );
    }

    #[test]
    fn v17_database_migrates_photo_tombstone_table() {
        let dir = temp_dir("v17-mig");
        let db = dir.path().join("itm.db");
        {
            let store = Store::open(&db).unwrap();
            drop(store);
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("DROP TABLE photo_tombstone; PRAGMA user_version = 17;").unwrap();
        }
        let store = Store::open(&db).unwrap();
        let hash = "cd".repeat(32);
        let mut store = store;
        store.tombstone_photo(&hash).unwrap();
        assert!(store.photo_tombstones().unwrap().contains(&hash));
        assert_eq!(
            store.conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn restore_rejects_wrong_version_empty_or_missing_tables_and_cleans_staging() {
        let dir = temp_dir("restore-validate-schema");
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("import")).unwrap();
        std::fs::create_dir_all(data.join("photos")).unwrap();
        std::fs::write(data.join("import").join("keep.ndjson"), b"keep-import").unwrap();
        std::fs::write(data.join("photos").join("keep.jpg"), b"keep-photo").unwrap();
        let db = data.join("itm.db");
        {
            let mut store = Store::open(&db).unwrap();
            put_edit(&mut store, "k1", "现存数据");
        }

        let pack_single = |tag: &str, bytes: &[u8]| -> std::path::PathBuf {
            use std::io::Write;
            let zip_path = dir.path().join(format!("{tag}.zip"));
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("itm.db", SimpleFileOptions::default()).unwrap();
            z.write_all(bytes).unwrap();
            z.finish().unwrap();
            zip_path
        };

        // 1. 空 SQLite 库（user_version = 0）
        let empty_db = dir.path().join("empty.db");
        {
            let conn = Connection::open(&empty_db).unwrap();
            conn.execute_batch("CREATE TABLE other(x INT); PRAGMA user_version = 0;").unwrap();
        }
        let empty_zip = pack_single("empty", &std::fs::read(&empty_db).unwrap());
        let err = restore_backup_zip(&empty_zip, &data).unwrap_err();
        assert!(err.contains("版本号为 0"), "应拒绝空库：{err}");

        // 2. 高版本库（user_version = SCHEMA_VERSION + 1）
        let future_db = dir.path().join("future.db");
        {
            let conn = Connection::open(&future_db).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE ledger_edit(source_key TEXT PRIMARY KEY); PRAGMA user_version = {};",
                SCHEMA_VERSION + 1
            ))
            .unwrap();
        }
        let future_zip = pack_single("future", &std::fs::read(&future_db).unwrap());
        let err = restore_backup_zip(&future_zip, &data).unwrap_err();
        assert!(err.contains("高于当前程序"), "应拒绝高版本库：{err}");

        // 3. 缺少核心表（user_version = 19 但只有无关表）
        let missing_db = dir.path().join("missing.db");
        {
            let conn = Connection::open(&missing_db).unwrap();
            conn.execute_batch("CREATE TABLE unrelated(x INT); PRAGMA user_version = 19;").unwrap();
        }
        let missing_zip = pack_single("missing", &std::fs::read(&missing_db).unwrap());
        let err = restore_backup_zip(&missing_zip, &data).unwrap_err();
        assert!(err.contains("缺少核心数据表"), "应拒绝缺核心表：{err}");

        // 校验失败必须清理所有 staging 临时目录且不动现存数据
        let tmp_dir = data.join("tmp");
        if tmp_dir.exists() {
            let leftover: Vec<_> = std::fs::read_dir(&tmp_dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("restore-"))
                .collect();
            assert!(leftover.is_empty(), "校验失败不应残留 staging 目录：{leftover:?}");
        }
        let store = Store::open(&db).unwrap();
        assert_eq!(store.ledger_edit("k1").unwrap().unwrap().remark, "现存数据");
        assert_eq!(std::fs::read(data.join("import").join("keep.ndjson")).unwrap(), b"keep-import");
        assert_eq!(std::fs::read(data.join("photos").join("keep.jpg")).unwrap(), b"keep-photo");
    }

    #[test]
    fn write_projection_routes_finding_and_issue_by_overlay_bool_value() {
        let dir = temp_dir("overlay-bool");
        let db = dir.path().join("itm.db");
        let mut store = Store::open(&db).unwrap();
        store.enable_sync(Box::new(DummySigner([31; 16], [41; 32]))).unwrap();

        // 构造远端 Op：显式携带 overlay = false 的新增异常与新增走访问题（触发 write_projection）。
        let f_entity = Id128::derive(EntityKind::Finding.tag(), &["f-extra-1"]);
        let mut f_fields = BTreeMap::new();
        f_fields.insert("id".into(), Value::text("f-extra-1"));
        f_fields.insert("inspection_id".into(), Value::text("ins-1"));
        f_fields.insert("system".into(), Value::text("消火栓"));
        f_fields.insert("desc".into(), Value::text("水压偏低"));
        f_fields.insert("overlay".into(), Value::Bool(false));
        f_fields.insert("deleted".into(), Value::Bool(false));
        let f_op = Op::new(
            DeviceId::from_bytes([32; 16]),
            1,
            Hlc::new(1000, 0),
            Deps::new(),
            EntityKind::Finding,
            f_entity,
            f_fields,
            ZERO_HASH,
        );
        store.apply_remote_op(&f_op).unwrap();

        let q_entity = Id128::derive(EntityKind::TenantIssue.tag(), &["q-extra-1"]);
        let mut q_fields = BTreeMap::new();
        q_fields.insert("id".into(), Value::text("q-extra-1"));
        q_fields.insert("visit_id".into(), Value::text("vis-1"));
        q_fields.insert("desc".into(), Value::text("通道堆放杂物"));
        q_fields.insert("overlay".into(), Value::Bool(false));
        q_fields.insert("deleted".into(), Value::Bool(false));
        let q_op = Op::new(
            DeviceId::from_bytes([32; 16]),
            2,
            Hlc::new(1001, 0),
            Deps::new(),
            EntityKind::TenantIssue,
            q_entity,
            q_fields,
            f_op.hash(),
        );
        store.apply_remote_op(&q_op).unwrap();

        assert_eq!(store.all_findings_extra_full().unwrap().len(), 1, "overlay=false 必须落入 finding_extra");
        assert!(store.all_finding_overlays().unwrap().is_empty(), "overlay=false 不应落入 finding_overlay");
        assert_eq!(store.all_tenant_issues_extra_full().unwrap().len(), 1, "overlay=false 必须落入 tenant_issue_extra");
        assert!(store.all_tenant_issue_overlays().unwrap().is_empty(), "overlay=false 不应落入 tenant_issue_overlay");

        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.all_findings_extra_full().unwrap().len(), 1);
        assert_eq!(reopened.all_tenant_issues_extra_full().unwrap().len(), 1);
    }

    #[test]
    fn resolve_conflict_library_fallback_bool_and_idempotent() {
        let dir = temp_dir("resolve-fallback");
        let mut c = Store::open(&dir.path().join("c.db")).unwrap();
        c.enable_sync(Box::new(DummySigner([33; 16], [43; 32]))).unwrap();
        let kind = "note";
        let entity = Id128::derive(EntityKind::Library.tag(), &[kind]);
        let mk = |device: [u8; 16], seq: u64, ms: u64, items: &str, deleted: bool| {
            let mut fields = BTreeMap::new();
            fields.insert("kind".to_string(), Value::text(kind));
            fields.insert("items".to_string(), Value::text(items));
            fields.insert("reset".to_string(), Value::text("0"));
            fields.insert("deleted".to_string(), Value::Bool(deleted));
            Op::new(
                DeviceId::from_bytes(device),
                seq,
                Hlc::new(ms, 0),
                Deps::new(),
                EntityKind::Library,
                entity,
                fields,
                ZERO_HASH,
            )
        };
        // A（更晚）deleted=true，B（更早）deleted=false；产生 deleted 字段冲突，落败值为 Bool(false) -> "0"。
        c.apply_remote_op(&mk([1; 16], 1, 9000, "词条A", true)).unwrap();
        c.apply_remote_op(&mk([2; 16], 1, 8000, "词条B", false)).unwrap();
        // 删掉落败方的 op_log 记录以强制命中兜底分支。
        c.conn
            .execute(
                "DELETE FROM op_log WHERE device_id = ?1 AND seq = 1",
                params![DeviceId::from_bytes([2; 16]).to_hex()],
            )
            .unwrap();
        let conflict = c
            .conflicts()
            .unwrap()
            .into_iter()
            .find(|x| x.kind == "library" && x.field == "deleted")
            .expect("应产生 deleted 冲突");
        let before_ops = c.op_count().unwrap();
        c.resolve_conflict(
            &conflict.entity_id,
            "deleted",
            &conflict.loser_device,
            conflict.loser_seq,
            true,
        )
        .unwrap();
        // 兜底分支写出的 Op 中，deleted 必须被正确解析为 false（而非 `loser_text != "true"` 误判成 true）。
        let local_ops = c.ops_after(DeviceId::from_bytes([33; 16]), 0, 10).unwrap();
        assert_eq!(local_ops.len(), 1);
        assert_eq!(
            local_ops[0].fields.get("deleted"),
            Some(&Value::Bool(false)),
            "兜底分支必须用 decode_value 正确解析布尔值 false"
        );
        let after_ops = c.op_count().unwrap();
        assert_eq!(after_ops, before_ops + 1);

        // 重复调用必须被拒绝，且不得重复写入 Op。
        let dup = c.resolve_conflict(
            &conflict.entity_id,
            "deleted",
            &conflict.loser_device,
            conflict.loser_seq,
            true,
        );
        assert!(dup.is_err(), "已处理的冲突不得重复写入 Op");
        assert_eq!(c.op_count().unwrap(), after_ops);
    }

    #[test]
    fn manual_ledger_revive_clears_tombstone_on_both_sync_and_nosync() {
        let dir = temp_dir("manual-revive-tomb");
        // 1. 未开同步（走 apply_op_projection）：删后再增必须清除墓碑。
        let db_nosync = dir.path().join("nosync.db");
        {
            let mut s = Store::open(&db_nosync).unwrap();
            let entry = ManualLedger {
                id: "m-nosync".into(),
                project: "P".into(),
                building: "1#".into(),
                month: "2026-12".into(),
                system: "水".into(),
                desc: "渗漏".into(),
                found_date: "2026-12-20".into(),
            };
            s.add_manual_ledger(&entry).unwrap();
            s.delete_manual_ledger("m-nosync").unwrap();
            assert!(s.all_manual_ledger_tombstones().unwrap().contains(&"m-nosync".to_string()));
            s.add_manual_ledger(&entry).unwrap();
            assert!(
                !s.all_manual_ledger_tombstones().unwrap().contains(&"m-nosync".to_string()),
                "未开同步复活手工台账必须清除墓碑"
            );
            assert_eq!(s.all_manual_ledger().unwrap().len(), 1);
        }

        // 2. 开启同步（走 write_projection）：删除墓碑被新 Op 复活后必须清除墓碑。
        let db_sync = dir.path().join("sync.db");
        let mut a = Store::open(&db_sync).unwrap();
        a.enable_sync(Box::new(DummySigner([34; 16], [44; 32]))).unwrap();
        let entry = ManualLedger {
            id: "m-sync".into(),
            project: "P".into(),
            building: "2#".into(),
            month: "2026-12".into(),
            system: "电".into(),
            desc: "故障".into(),
            found_date: "2026-12-20".into(),
        };
        a.add_manual_ledger(&entry).unwrap();
        a.delete_manual_ledger("m-sync").unwrap();
        assert!(a.all_manual_ledger_tombstones().unwrap().contains(&"m-sync".to_string()));
        a.add_manual_ledger(&entry).unwrap();
        assert!(
            !a.all_manual_ledger_tombstones().unwrap().contains(&"m-sync".to_string()),
            "开启同步复活手工台账必须清除墓碑"
        );
        assert_eq!(a.all_manual_ledger().unwrap().len(), 1);
    }

    #[test]
    fn backup_snapshot_is_atomic_and_write_backup_zip_cleans_tmp_on_failure() {
        let dir = temp_dir("atomic-backup");
        let db = dir.path().join("itm.db");
        let mut store = Store::open(&db).unwrap();
        put_edit(&mut store, "k", "第一版");
        let snap = dir.path().join("snap.db");
        store.backup_snapshot(&snap).unwrap();
        assert!(snap.is_file());
        assert!(!dir.path().join("snap.db.tmp").exists(), "快照成功后不应残留 .tmp");

        put_edit(&mut store, "k", "第二版");
        store.backup_snapshot(&snap).unwrap();
        let snap_store = Store::open(&snap).unwrap();
        assert_eq!(snap_store.ledger_edit("k").unwrap().unwrap().remark, "第二版");
        assert!(!dir.path().join("snap.db.tmp").exists());

        // write_backup_zip 失败（快照路径不存在）时必须清理 .zip.tmp
        let missing_snap = dir.path().join("no-such-snap.db");
        let zip_path = dir.path().join("out.zip");
        assert!(write_backup_zip(&zip_path, &missing_snap, &dir.path().join("import")).is_err());
        assert!(!dir.path().join("out.zip.tmp").exists(), "打包失败不应残留 .zip.tmp");
    }

    #[test]
    fn backup_zip_skips_hidden_files_thumbs_and_symlinks() {
        let dir = temp_dir("skip-thumbs");
        let data = dir.path().join("data");
        let import = data.join("import");
        let photos = data.join("photos");
        let thumbs = photos.join(".thumbs");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(&thumbs).unwrap();
        std::fs::write(import.join("ok.ndjson"), b"ok").unwrap();
        std::fs::write(import.join(".hidden"), b"no").unwrap();
        std::fs::write(photos.join("real.jpg"), b"real").unwrap();
        std::fs::write(photos.join(".dotfile.jpg"), b"dot").unwrap();
        std::fs::write(thumbs.join("real.jpg"), b"thumb").unwrap();

        let db = data.join("itm.db");
        let store = Store::open(&db).unwrap();
        let snap = dir.path().join("snap.db");
        store.backup_snapshot(&snap).unwrap();
        let zip_path = dir.path().join("backup.zip");
        let count = write_backup_zip(&zip_path, &snap, &import).unwrap();
        assert_eq!(count, 3, "仅应包含 itm.db + import/ok.ndjson + photos/real.jpg");

        let f = std::fs::File::open(&zip_path).unwrap();
        let mut z = zip::ZipArchive::new(f).unwrap();
        let mut names = Vec::new();
        for i in 0..z.len() {
            names.push(z.by_index(i).unwrap().name().to_string());
        }
        names.sort();
        assert_eq!(names, vec!["import/ok.ndjson", "itm.db", "photos/real.jpg"]);
    }

    #[test]
    fn restore_allows_directory_entries_and_rejects_bad_or_excessive_entries() {
        use std::io::Write;
        let dir = temp_dir("restore-dirs-limits");
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("import")).unwrap();
        let db = data.join("itm.db");
        let snap = dir.path().join("snap.db");
        {
            let mut store = Store::open(&db).unwrap();
            put_edit(&mut store, "k", "原始");
            store.backup_snapshot(&snap).unwrap();
        }
        let snap_bytes = std::fs::read(&snap).unwrap();

        // 1. 含合法纯目录条目的 zip 必须正常恢复
        let good_zip = dir.path().join("with-dirs.zip");
        {
            let f = std::fs::File::create(&good_zip).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            z.add_directory("import/", opts).unwrap();
            z.add_directory("photos/", opts).unwrap();
            z.add_directory("photos/2026-12/", opts).unwrap();
            z.start_file("itm.db", opts).unwrap();
            z.write_all(&snap_bytes).unwrap();
            z.start_file("import/a.ndjson", opts).unwrap();
            z.write_all(b"ok").unwrap();
            z.start_file("photos/2026-12/1.jpg", opts).unwrap();
            z.write_all(b"jpg").unwrap();
            z.finish().unwrap();
        }
        let restored = restore_backup_zip(&good_zip, &data).unwrap();
        assert_eq!(restored, 3, "纯目录条目应跳过且不计入文件数");
        assert_eq!(std::fs::read(data.join("photos").join("2026-12").join("1.jpg")).unwrap(), b"jpg");

        // 2. 非法目录条目必须拒绝
        let bad_dir_zip = dir.path().join("bad-dir.zip");
        {
            let f = std::fs::File::create(&bad_dir_zip).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            z.add_directory("photos/../escape/", opts).unwrap();
            z.start_file("itm.db", opts).unwrap();
            z.write_all(&snap_bytes).unwrap();
            z.finish().unwrap();
        }
        assert!(restore_backup_zip(&bad_dir_zip, &data).is_err());

        // 3. 文件数超限、单文件超限与总解压大小超限必须拒绝且清理 staging
        let too_many_zip = dir.path().join("too-many.zip");
        {
            let f = std::fs::File::create(&too_many_zip).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            z.start_file("itm.db", opts).unwrap();
            z.write_all(&snap_bytes).unwrap();
            for i in 0..4 {
                z.start_file(format!("photos/f{i}.jpg"), opts).unwrap();
                z.write_all(b"x").unwrap();
            }
            z.finish().unwrap();
        }
        let err = restore_backup_zip_with_limits(&too_many_zip, &data, 3, 1024 * 1024, 2 * 1024 * 1024)
            .unwrap_err();
        assert!(err.contains("文件数量超过上限"), "应拦截超限文件数：{err}");

        let big_file_zip = dir.path().join("big-file.zip");
        {
            let f = std::fs::File::create(&big_file_zip).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            z.start_file("photos/zero.bin", opts).unwrap();
            z.write_all(&vec![0u8; 4096]).unwrap();
            z.start_file("itm.db", opts).unwrap();
            z.write_all(&snap_bytes).unwrap();
            z.finish().unwrap();
        }
        let err_file = restore_backup_zip_with_limits(&big_file_zip, &data, 10, 1024, 4096)
            .unwrap_err();
        assert!(err_file.contains("单个文件超过大小限制"), "应拦截单文件超限：{err_file}");

        let big_total_zip = dir.path().join("big-total.zip");
        {
            let f = std::fs::File::create(&big_total_zip).unwrap();
            let mut z = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for i in 0..4 {
                z.start_file(format!("photos/z{i}.bin"), opts).unwrap();
                z.write_all(&vec![0u8; 512]).unwrap();
            }
            z.start_file("itm.db", opts).unwrap();
            z.write_all(&snap_bytes).unwrap();
            z.finish().unwrap();
        }
        let err_total = restore_backup_zip_with_limits(&big_total_zip, &data, 10, 2048, 1536)
            .unwrap_err();
        assert!(err_total.contains("解压总大小超过限制"), "应拦截总解压大小超限：{err_total}");

        let tmp_dir = data.join("tmp");
        if tmp_dir.exists() {
            let leftover: Vec<_> = std::fs::read_dir(&tmp_dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("restore-"))
                .collect();
            assert!(leftover.is_empty(), "解压超限失败后不应残留 staging");
        }
    }

    #[test]
    fn v15_migration_keeps_existing_uuid_project_key() {
        let dir = temp_dir("v15-uuid-key");
        let db = dir.path().join("itm.db");
        let existing_uuid = new_entity_id();
        {
            let _store = Store::open(&db).unwrap();
            drop(_store);
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "DELETE FROM project_entity;
                 DELETE FROM building_entity;
                 DELETE FROM tenant_entity;
                 DELETE FROM entity_alias;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_edit(project_key,name,maint_unit,maint_people,tech_lead,staff,ignored_months,ignored_tenants,deleted,updated_at)
                 VALUES(?1,'已是UUID项目','联齐','张三','李四','张三','','',0,100)",
                params![existing_uuid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_edit(project_key,name,maint_unit,maint_people,tech_lead,staff,ignored_months,ignored_tenants,deleted,updated_at)
                 VALUES('旧项目键','旧项目','联齐','张三','李四','张三','','',0,101)",
                [],
            )
            .unwrap();
            conn.execute_batch("PRAGMA user_version = 14;").unwrap();
        }
        let store = Store::open(&db).unwrap();
        let rows = store.all_project_edits().unwrap();
        let uuid_row = rows.iter().find(|r| r.name == "已是UUID项目").unwrap();
        assert_eq!(uuid_row.key, existing_uuid, "已是 UUID 的 project_key 迁移后必须保持原值");
        assert_eq!(uuid_row.legacy_key, "");
        let legacy_row = rows.iter().find(|r| r.name == "旧项目").unwrap();
        assert_eq!(legacy_row.key, canonical_project_id("旧项目键"));
        assert_eq!(legacy_row.legacy_key, "旧项目键");
    }

    #[test]
    fn photo_tombstone_at_path_isolates_duplicates_revives_syncs_and_migrates_v19() {
        let dir = temp_dir("photo-tombstone-path");
        let db_a = dir.path().join("a.db");
        let db_b = dir.path().join("b.db");
        let hash = "ab".repeat(32);
        let old_hash = "ef".repeat(32);

        // 1. 先验证 v19 旧库（单列主键 photo_tombstone）迁移到 v20 保留旧行。
        {
            let _s = Store::open(&db_a).unwrap();
            drop(_s);
            let conn = Connection::open(&db_a).unwrap();
            conn.execute_batch(&format!(
                "DROP TABLE photo_tombstone;
                 CREATE TABLE photo_tombstone(
                     hash TEXT PRIMARY KEY,
                     deleted_at INTEGER NOT NULL
                 );
                 INSERT INTO photo_tombstone(hash, deleted_at) VALUES('{old_hash}', 12345);
                 PRAGMA user_version = 19;"
            ))
            .unwrap();
        }
        let mut a = Store::open(&db_a).unwrap();
        assert_eq!(
            a.conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
        assert!(a.photo_tombstones().unwrap().contains(&old_hash), "v19 旧无路径墓碑迁移后必须保留");
        assert!(
            a.photo_tombstones_with_path().unwrap().contains(&(String::new(), old_hash.clone())),
            "旧无路径墓碑在带路径集合中 path 应为空串"
        );
        a.enable_sync(Box::new(DummySigner([35; 16], [45; 32]))).unwrap();

        // 2. 同一哈希在两个不同路径 a/x.jpg 和 b/y.jpg，只删除 a/x.jpg，不能波及 b/y.jpg。
        a.tombstone_photo_at("a/x.jpg", &hash).unwrap();
        let set_a = a.photo_tombstones_with_path().unwrap();
        assert!(set_a.contains(&("a/x.jpg".to_string(), hash.clone())));
        assert!(!set_a.contains(&("b/y.jpg".to_string(), hash.clone())));
        assert!(a.photo_tombstones().unwrap().contains(&hash));

        // 3. ensure_initial_ops 补写旧无路径墓碑，再经操作日志同步到另一端 B，结果完全一致。
        assert_eq!(a.ensure_initial_ops().unwrap(), 1, "旧无路径墓碑应按 path='' 补成 Op");
        let mut b = Store::open(&db_b).unwrap();
        b.enable_sync(Box::new(DummySigner([36; 16], [46; 32]))).unwrap();
        let ops = a.ops_after(a.device_id(), 0, 50).unwrap();
        for op in &ops {
            b.apply_remote_op(op).unwrap();
        }
        assert_eq!(b.photo_tombstones_with_path().unwrap(), set_a);
        assert!(!b.photo_tombstones_with_path().unwrap().contains(&("b/y.jpg".to_string(), hash.clone())));

        // 4. revive_photo_at 撤销指定路径墓碑，并同步到 B。
        a.revive_photo_at("a/x.jpg", &hash).unwrap();
        assert!(!a.photo_tombstones_with_path().unwrap().contains(&("a/x.jpg".to_string(), hash.clone())));
        let ops2 = a.ops_after(a.device_id(), ops.last().unwrap().seq, 50).unwrap();
        for op in &ops2 {
            b.apply_remote_op(op).unwrap();
        }
        assert_eq!(b.photo_tombstones_with_path().unwrap(), a.photo_tombstones_with_path().unwrap());

        // 5. 旧无路径接口 tombstone_photo / revive_photo 仍按 path="" 正常工作。
        a.tombstone_photo(&hash).unwrap();
        assert!(a.photo_tombstones_with_path().unwrap().contains(&(String::new(), hash.clone())));
        a.revive_photo(&hash).unwrap();
        assert!(!a.photo_tombstones_with_path().unwrap().contains(&(String::new(), hash.clone())));
    }

    #[test]
    fn nosync_delete_and_restore_inspection_and_visit_filters_children() {
        let dir = temp_dir("nosync-parent-tomb");
        let db = dir.path().join("itm.db");
        {
            let mut s = Store::open(&db).unwrap();
            // 未启用同步（单机模式）
            s.add_inspection(&InspectionEntry {
                id: "i-solo".into(),
                project: "P".into(),
                building: "1#".into(),
                month: "2026-12".into(),
                date: "2026-12-20".into(),
                handling: "正常".into(),
            })
            .unwrap();
            s.add_finding("f-new", "i-solo", "消火栓", "水压不足").unwrap();
            s.save_inspection_full(
                "i-solo",
                "2026-12-20",
                "正常",
                "",
                Some(r#"["消火栓","喷淋"]"#),
                &[FindingSave {
                    id: "f-ov".into(),
                    system: "喷淋".into(),
                    desc: "已整改".into(),
                    deleted: true,
                    overlay: true,
                }],
            )
            .unwrap();
            s.add_tenant_visit(&TenantVisitEntry {
                id: "v-solo".into(),
                project: "P".into(),
                tenant: "一食堂".into(),
                month: "2026-12".into(),
                date: "2026-12-21".into(),
                status: "正常".into(),
                advice: "保持".into(),
            })
            .unwrap();
            s.add_tenant_issue("q-new", "v-solo", "通道堆放杂物").unwrap();
            s.save_tenant_visit_full(
                "v-solo",
                "2026-12-21",
                "正常",
                "保持",
                "",
                &[IssueSave {
                    id: "q-ov".into(),
                    desc: "已整改".into(),
                    deleted: true,
                    overlay: true,
                }],
            )
            .unwrap();

            // 删除前子项全部可见
            assert_eq!(s.all_findings_extra().unwrap().len(), 1);
            assert_eq!(s.all_findings_extra_full().unwrap().len(), 1);
            assert_eq!(s.all_finding_overlays().unwrap().len(), 1);
            assert_eq!(s.all_inspection_systems_edits().unwrap().len(), 1);
            assert_eq!(s.all_tenant_issues_extra().unwrap().len(), 1);
            assert_eq!(s.all_tenant_issues_extra_full().unwrap().len(), 1);
            assert_eq!(s.all_tenant_issue_overlays().unwrap().len(), 1);

            // 删除父巡检与父走访后：子表物理行保留，但所有读接口均不可见
            s.delete_inspection("i-solo").unwrap();
            s.delete_tenant_visit("v-solo").unwrap();
            assert!(s.all_inspections_extra().unwrap().is_empty());
            assert!(s.all_tenant_visits_extra().unwrap().is_empty());
            assert!(s.all_findings_extra().unwrap().is_empty());
            assert!(s.all_findings_extra_full().unwrap().is_empty());
            assert!(s.all_finding_overlays().unwrap().is_empty());
            assert!(s.all_inspection_systems_edits().unwrap().is_empty());
            assert!(s.all_tenant_issues_extra().unwrap().is_empty());
            assert!(s.all_tenant_issues_extra_full().unwrap().is_empty());
            assert!(s.all_tenant_issue_overlays().unwrap().is_empty());
            assert_eq!(s.all_inspection_tombstones().unwrap(), vec!["i-solo".to_string()]);
            assert_eq!(s.all_tenant_visit_tombstones().unwrap(), vec!["v-solo".to_string()]);
        }

        // 重开库依然不可见；恢复后父记录与全部原异常/覆盖/系统清单/问题重新可见
        let mut s = Store::open(&db).unwrap();
        assert!(s.all_findings_extra_full().unwrap().is_empty());
        assert!(s.all_tenant_issues_extra_full().unwrap().is_empty());

        s.add_inspection(&InspectionEntry {
            id: "i-solo".into(),
            project: "P".into(),
            building: "1#".into(),
            month: "2026-12".into(),
            date: "2026-12-20".into(),
            handling: "正常".into(),
        })
        .unwrap();
        s.add_tenant_visit(&TenantVisitEntry {
            id: "v-solo".into(),
            project: "P".into(),
            tenant: "一食堂".into(),
            month: "2026-12".into(),
            date: "2026-12-21".into(),
            status: "正常".into(),
            advice: "保持".into(),
        })
        .unwrap();
        assert!(s.all_inspection_tombstones().unwrap().is_empty());
        assert!(s.all_tenant_visit_tombstones().unwrap().is_empty());
        assert_eq!(s.all_findings_extra().unwrap().len(), 1);
        assert_eq!(s.all_findings_extra_full().unwrap().len(), 1);
        assert_eq!(s.all_finding_overlays().unwrap().len(), 1);
        assert_eq!(s.all_inspection_systems_edits().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issues_extra().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issues_extra_full().unwrap().len(), 1);
        assert_eq!(s.all_tenant_issue_overlays().unwrap().len(), 1);
    }

    #[test]
    fn ensure_initial_ops_skips_children_of_tombstoned_parents() {
        let dir = temp_dir("init-skip-tomb-children");
        let db = dir.path().join("itm.db");
        {
            let mut s = Store::open(&db).unwrap();
            // 已删除巡检与走访（连同其全部子项）
            s.add_inspection(&InspectionEntry {
                id: "i-del".into(),
                project: "P".into(),
                building: "1#".into(),
                month: "2026-12".into(),
                date: "2026-12-20".into(),
                handling: "正常".into(),
            })
            .unwrap();
            s.add_finding("f-del", "i-del", "水", "漏水").unwrap();
            s.save_inspection_full(
                "i-del",
                "2026-12-20",
                "正常",
                "",
                Some(r#"["水"]"#),
                &[FindingSave {
                    id: "f-ov-del".into(),
                    system: "电".into(),
                    desc: "改".into(),
                    deleted: false,
                    overlay: true,
                }],
            )
            .unwrap();
            s.add_tenant_visit(&TenantVisitEntry {
                id: "v-del".into(),
                project: "P".into(),
                tenant: "一食堂".into(),
                month: "2026-12".into(),
                date: "2026-12-21".into(),
                status: "正常".into(),
                advice: "保持".into(),
            })
            .unwrap();
            s.add_tenant_issue("q-del", "v-del", "灭火器过期").unwrap();
            s.save_tenant_visit_full(
                "v-del",
                "2026-12-21",
                "正常",
                "保持",
                "",
                &[IssueSave {
                    id: "q-ov-del".into(),
                    desc: "改".into(),
                    deleted: false,
                    overlay: true,
                }],
            )
            .unwrap();
            s.delete_inspection("i-del").unwrap();
            s.delete_tenant_visit("v-del").unwrap();

            // 另建一条存活的巡检与走访及子项作为对照
            s.add_inspection(&InspectionEntry {
                id: "i-live".into(),
                project: "P".into(),
                building: "2#".into(),
                month: "2026-12".into(),
                date: "2026-12-20".into(),
                handling: "正常".into(),
            })
            .unwrap();
            s.add_finding("f-live", "i-live", "喷淋", "正常异常").unwrap();
            s.add_tenant_visit(&TenantVisitEntry {
                id: "v-live".into(),
                project: "P".into(),
                tenant: "二食堂".into(),
                month: "2026-12".into(),
                date: "2026-12-21".into(),
                status: "正常".into(),
                advice: "保持".into(),
            })
            .unwrap();
            s.add_tenant_issue("q-live", "v-live", "正常问题").unwrap();

            // 模拟老库首次启用同步：清空 op_log，保留投影表与墓碑表
            s.conn.execute("DELETE FROM op_log", []).unwrap();
        }

        // 开启同步后执行 ensure_initial_ops：只应补写存活父实体 i-live/v-live 及其子项（共 4 条），
        // 绝不能把已删除父实体 i-del/v-del 下的 5 条子项补进 op_log
        let mut s = Store::open(&db).unwrap();
        s.enable_sync(Box::new(DummySigner([37; 16], [47; 32]))).unwrap();
        let count = s.ensure_initial_ops().unwrap();
        assert_eq!(count, 4, "只应补写存活父实体及子项，已删父实体的子项必须全部跳过");
        let ops = s.ops_after(s.device_id(), 0, 50).unwrap();
        assert!(
            ops.iter().all(|op| {
                let iid = op.fields.get("inspection_id").and_then(|v| v.as_text());
                let vid = op.fields.get("visit_id").and_then(|v| v.as_text());
                iid != Some("i-del") && vid != Some("v-del")
            }),
            "已删除父实体的任何子项都不得被补进 op_log"
        );
    }

    #[test]
    fn v20_database_migrates_to_v21_parent_tombstones() {
        let dir = temp_dir("v20-to-v21");
        let db = dir.path().join("itm.db");
        {
            let mut s = Store::open(&db).unwrap();
            s.add_inspection(&InspectionEntry {
                id: "i-v20".into(),
                project: "P".into(),
                building: "1#".into(),
                month: "2026-12".into(),
                date: "2026-12-20".into(),
                handling: "正常".into(),
            })
            .unwrap();
            s.add_finding("f-v20", "i-v20", "消火栓", "正常测试").unwrap();
            drop(s);
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "DROP TABLE inspection_tombstone;
                 DROP TABLE tenant_visit_tombstone;
                 PRAGMA user_version = 20;",
            )
            .unwrap();
        }
        let mut s = Store::open(&db).unwrap();
        assert_eq!(
            s.conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(s.all_inspections_extra().unwrap().len(), 1, "迁移不能影响既有巡检数据");
        assert_eq!(s.all_findings_extra().unwrap().len(), 1, "迁移不能影响既有异常数据");
        s.delete_inspection("i-v20").unwrap();
        assert!(s.all_findings_extra().unwrap().is_empty(), "迁移后删除父巡检应按墓碑过滤子项");
        s.add_inspection(&InspectionEntry {
            id: "i-v20".into(),
            project: "P".into(),
            building: "1#".into(),
            month: "2026-12".into(),
            date: "2026-12-20".into(),
            handling: "正常".into(),
        })
        .unwrap();
        assert_eq!(s.all_findings_extra().unwrap().len(), 1, "迁移后恢复父巡检子项应重新可见");
    }

    #[test]
    fn wf3_restore_with_sync_config_and_atomic_batch_delete() {
        // ---- #01 R_CFG：备份含 sync/config.json，恢复时 move_old 到 old_dir/sync/config.json 不再因父目录缺失失败 ----
        let td = temp_dir("wf3-rcfg");
        let data = td.path().join("data");
        std::fs::create_dir_all(data.join("import")).unwrap();
        std::fs::create_dir_all(data.join("sync")).unwrap();
        std::fs::write(data.join("sync").join("config.json"), br#"{"enabled":true,"auto_discover":false}"#).unwrap();
        let db = data.join("itm.db");
        {
            let mut st = Store::open(&db).unwrap();
            st.save_ledger_edit("anomaly:rcfg", &LedgerEdit { remark: "备份时内容".into(), ..Default::default() }).unwrap();
            let snap = td.path().join("snap.db");
            st.backup_snapshot(&snap).unwrap();
            write_backup_zip(&td.path().join("bak.zip"), &snap, &data.join("import")).unwrap();
        }
        // 本地随后改过同步配置（data/sync/config.json 存在）→ 恢复时必然触发 move_old(cfg_to, old_dir/sync/config.json)
        std::fs::write(data.join("sync").join("config.json"), br#"{"enabled":false}"#).unwrap();
        let restored = restore_backup_zip(&td.path().join("bak.zip"), &data);
        assert!(restored.is_ok(), "含 sync/config.json 的备份恢复必须成功: {restored:?}");
        let cfg_after = std::fs::read_to_string(data.join("sync").join("config.json")).unwrap();
        assert!(cfg_after.contains("auto_discover"), "应恢复为备份里的同步配置: {cfg_after}");

        // ---- #08 C11：单事务批量删除，第 2 条 op_log 写入触发器 ABORT 时整批回滚 0 写入 ----
        let mut st2 = Store::open(&db).unwrap();
        for key in ["manual-batch-a", "manual-batch-b"] {
            let mut fields = fields_of(&[("id", key), ("project", "P"), ("building", "B"), ("month", "2026-12"), ("desc", "测试"), ("found_date", "2026-12-26")]);
            fields.insert("deleted".into(), Value::Bool(false));
            st2.write_op(EntityKind::LedgerManual, key, fields).unwrap();
        }
        let cnt_tombs = |st: &Store| -> i64 { st.conn.query_row("SELECT COUNT(*) FROM manual_ledger_tombstone", [], |r| r.get(0)).unwrap() };
        let cnt_rows = |st: &Store| -> i64 { st.conn.query_row("SELECT COUNT(*) FROM ledger_manual_extra", [], |r| r.get(0)).unwrap() };
        let before_tombs = cnt_tombs(&st2);
        let before_rows = cnt_rows(&st2);
        assert_eq!(before_rows, 2, "刚插入的 2 条手工台账应在投影表中");
        // 删除投影写 manual_ledger_tombstone 墓碑：在墓碑表 AFTER INSERT 触发器内计数到第 2 条即 RAISE(ABORT)
        st2.conn.execute_batch(
            "CREATE TABLE tmp_fail_cnt(n INTEGER); INSERT INTO tmp_fail_cnt VALUES(0);              CREATE TRIGGER wf3_fail_second AFTER INSERT ON manual_ledger_tombstone BEGIN              UPDATE tmp_fail_cnt SET n = n + 1;              SELECT RAISE(ABORT, 'injected mid batch') WHERE (SELECT n FROM tmp_fail_cnt) >= 2;              END;"
        ).unwrap();
        let ids = vec!["manual-batch-a".to_string(), "manual-batch-b".to_string()];
        let r1 = st2.delete_manual_ledger_batch_atomic(&ids);
        assert!(r1.is_err(), "第 2 条注入失败时整批必须返回 Err: {r1:?}");
        assert_eq!(cnt_tombs(&st2), before_tombs, "单事务回滚后墓碑表一行都不能多（0 部分写入）");
        assert_eq!(cnt_rows(&st2), before_rows, "单事务回滚后已删的第 1 条也必须还在投影表");
        st2.conn.execute_batch("DROP TRIGGER wf3_fail_second; DROP TABLE tmp_fail_cnt;").unwrap();
        let r2 = st2.delete_manual_ledger_batch_atomic(&ids).unwrap();
        assert_eq!(r2, 2);
        assert_eq!(cnt_tombs(&st2), before_tombs + 2);
        assert_eq!(cnt_rows(&st2), before_rows - 2);
    }
}
