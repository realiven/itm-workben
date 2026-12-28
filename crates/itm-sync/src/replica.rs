//! 复制引擎：交换 Heads → 拉取缺失 Op → 推送本地新 Op。
//!
//! 一次会话由客户端驱动；服务端只需 `serve_once` 响应。双向同步时两端各发起一次
//! （或任一端先推后拉），最终收敛。直连场景要求 Op 的设备归属就是握手对端，
//! 不做第三方中继（M3 范围）。

use crate::noise::{PeerAuth, StaticIdentity, device_id_from_public};
use crate::protocol::{
    HeadEntry, MAX_BATCH_BYTES, MAX_BATCH_OPS, PROTOCOL_VERSION, SNAPSHOT_CHUNK_SIZE, Message,
    SnapshotFile,
};
use crate::transport::{Connection, check_version};
use itm_core::{DeviceId, Op};
use itm_store::{OpSigner, Store};
use ring::signature::{Ed25519KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

impl OpSigner for StaticIdentity {
    fn device(&self) -> DeviceId {
        DeviceId::from_bytes(self.device_id())
    }

    fn sign(&self, bytes: &[u8]) -> [u8; 64] {
        let keys =
            Ed25519KeyPair::from_seed_unchecked(&self.ed25519_seed).expect("身份种子始终有效");
        keys.sign(bytes)
            .as_ref()
            .try_into()
            .expect("Ed25519 签名固定 64 字节")
    }

    fn ed25519_public(&self) -> [u8; 32] {
        self.ed25519_public
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub pulled: usize,
    pub pushed: usize,
    /// 本次新落盘的照片数量（从对端拉取或按清单补齐）。
    pub photos_pulled: usize,
    /// 本次经网络发给对方完整照片的数量（对端从本机拉走的量）。
    pub photos_sent: usize,
    /// 本次经网络接收照片对象的字节数与发送照片对象的字节数。
    pub bytes_received: u64,
    pub bytes_sent: u64,
    /// 单张读不了/写不进照片目录而跳过的张数（提示「N 张未能同步」）。
    pub photos_skipped: usize,
    /// 单张照片失败的示例原因，供界面汇总提示。
    pub photos_notice: Option<String>,
    /// 握手 HelloInfo 拿到的对端监听端口（服务端据此记录可回连地址）。
    pub peer_listen_port: Option<u16>,
    /// 握手 HelloInfo 拿到的对端电脑名。
    pub peer_name: String,
    /// 空库新设备从对端快照合并进来的操作条数（计入 pulled）。
    pub snapshot_merged: usize,
}

/// 同步进度快照：分阶段给界面用，能真实推进（不是按时间估算）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncProgress {
    /// 当前阶段（"拉取操作" / "推送操作" / "同步照片"）。
    pub phase: &'static str,
    /// 子阶段提示（仅进程内 UI 使用，不跨网络）："" 普通、"passive-send" 被动向对方发送、"active-pull" 主动拉取。
    pub stage_hint: &'static str,
    /// 当前阶段总工作量（操作条数或照片张数；未知时为 0）。
    pub total: u64,
    /// 当前阶段已完成量。
    pub done: u64,
    /// 照片阶段字节总量（其他阶段为 0）。
    pub bytes_total: u64,
    /// 照片阶段已完成字节。
    pub bytes_done: u64,
}

/// 进度回调：每完成一小批调用一次。
pub type ProgressCallback<'a> = &'a mut dyn FnMut(&SyncProgress);

/// 对端身份守卫：在交换任何业务数据（快照/Heads/Op/照片）之前调用。
/// 参数 1：对端自报电脑名（可能为空串）；参数 2：Noise 握手已验证的对端 Ed25519 公钥字节。
/// 返回 Err 会立即中止会话并尽量通知对端。
pub type PeerIdentityGuard<'a> = dyn Fn(&str, &[u8; 32]) -> Result<(), String> + 'a;

impl SyncStats {
    fn add_photos(&mut self, result: crate::photosync::PhotoSyncResult) {
        self.photos_pulled += result.pulled;
        self.photos_sent += result.sent_count as usize;
        self.bytes_received += result.net_pulled_bytes;
        self.bytes_sent += result.sent_bytes;
        self.photos_skipped += result.skipped;
        if self.photos_notice.is_none() {
            self.photos_notice = skipped_notice(result.skipped, result.first_error.as_deref());
        }
    }
}

fn skipped_notice(skipped: usize, first_error: Option<&str>) -> Option<String> {
    if skipped == 0 {
        return None;
    }
    Some(match first_error {
        Some(e) => format!("{skipped} 张照片未能同步（例如：{e}）"),
        None => format!("{skipped} 张照片未能同步"),
    })
}

/// 校验远端 Op 的设备归属与 Ed25519 签名。
pub fn verify_op(op: &Op, peer: &PeerAuth) -> Result<(), String> {
    if op.device.as_bytes() != &peer.device_id {
        return Err(format!(
            "操作归属不符：操作来自 {}，连接对端是 {}",
            op.device.short(),
            crate::transport::hex16(&peer.device_id)
        ));
    }
    let sig = op.sig.ok_or("操作未签名")?;
    UnparsedPublicKey::new(&ED25519, &peer.ed25519_public)
        .verify(&op.signing_bytes(), &sig)
        .map_err(|_| "操作签名无效".to_string())
}

/// 校验转发操作：本设备操作按对端公钥验证，第三方操作按已声明并缓存且与
/// `device_id = SHA-256(公钥)[..16]` 自洽的公钥验证。
pub fn verify_relayed_op(
    op: &Op,
    peer: &PeerAuth,
    known: &BTreeMap<[u8; 16], [u8; 32]>,
) -> Result<(), String> {
    if op.device.as_bytes() == &peer.device_id {
        return verify_op(op, peer);
    }
    let Some(pubkey) = known.get(op.device.as_bytes()).copied() else {
        return Err(format!(
            "操作来自未知名设备 {}，缺少公钥无法验证（拒绝中继未知来源）",
            op.device.short()
        ));
    };
    if device_id_from_public(&pubkey) != *op.device.as_bytes() {
        return Err("转发操作的设备公钥与设备 ID 不一致".to_string());
    }
    let sig = op.sig.ok_or("操作未签名")?;
    UnparsedPublicKey::new(&ED25519, &pubkey)
        .verify(&op.signing_bytes(), &sig)
        .map_err(|_| "转发操作签名无效".to_string())
}

fn local_device_keys(
    store: &Store,
    peer: &PeerAuth,
) -> Result<Vec<([u8; 16], [u8; 32])>, String> {
    let mut keys = store.device_keys()?;
    if let Some(local) = store.local_device_key() {
        if !keys.iter().any(|(d, _)| *d == local.0) {
            keys.push(local);
        }
    }
    if !keys.iter().any(|(d, _)| *d == peer.device_id) {
        keys.push((peer.device_id, peer.ed25519_public));
    }
    Ok(keys)
}

fn merge_device_keys(
    store: &mut Store,
    peer: &PeerAuth,
    remote: Vec<([u8; 16], [u8; 32])>,
) -> Result<BTreeMap<[u8; 16], [u8; 32]>, String> {
    let mut known: BTreeMap<[u8; 16], [u8; 32]> = store.device_keys()?.into_iter().collect();
    known.insert(peer.device_id, peer.ed25519_public);
    if let Some(local) = store.local_device_key() {
        known.insert(local.0, local.1);
    }
    for (device, pubkey) in remote {
        if device_id_from_public(&pubkey) != device {
            return Err(format!(
                "对端提供的设备公钥与设备 ID 不一致：{}",
                crate::transport::hex16(&device)
            ));
        }
        if let Some(existing) = known.get(&device) {
            if existing != &pubkey {
                return Err(format!(
                    "对端提供的设备公钥与已记录公钥不一致：{}",
                    crate::transport::hex16(&device)
                ));
            }
        } else {
            known.insert(device, pubkey);
        }
        if !store.device_keys()?.iter().any(|(d, _)| *d == device) {
            store.upsert_device_key(&device, &pubkey)?;
        }
    }
    Ok(known)
}

fn exchange_device_keys(
    store: &mut Store,
    conn: &mut Connection,
) -> Result<BTreeMap<[u8; 16], [u8; 32]>, String> {
    let local = local_device_keys(store, &conn.peer)?;
    conn.send(&Message::DeviceKeys { keys: local })?;
    match conn.recv()? {
        Message::DeviceKeys { keys } => merge_device_keys(store, &conn.peer, keys),
        Message::Error { text, .. } => Err(text),
        _ => Err("期望交换设备公钥".into()),
    }
}

fn hex_device(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// 常规批次按「累计字节 ≤ MAX_BATCH_BYTES（1 MiB）」截断成一批。
///
/// 原来只按 500 条截断：一条很大的备注能让整批超过帧上限（2 MB），
/// 消息永远发不出去、同步卡死。现在按累计字节截断，调用方用返回的最后一条
/// 的 seq 作为下次起点。单条超过 1 MiB 但仍能装进单帧负载的 Op 允许单独成批发送，
/// 只有单条编码后超过单帧负载安全上限（`frame::MAX_PAYLOAD` 减余量）才明确报错。
/// 操作链接不上时的统一中文提示：原底层错误（序号冲突/prev 不匹配）看不出原因，
/// 这里统一改写成「可能恢复过旧备份」。
fn chain_diverged(device: &[u8; 16], seq: u64) -> String {
    format!(
        "操作链分叉：设备 {} 在序号 {seq} 上的历史与本地不一致（可能恢复过旧备份）。请恢复同一份备份或重新配对后再同步。",
        hex_device(device)
    )
}

/// 把 `apply_remote_op` 的链错误改写成友好提示；非链错误（如磁盘写失败）原样返回。
fn friendly_apply_error(op: &Op, err: String) -> String {
    if err.contains("序号冲突") || err.contains("序号不连续") || err.contains("prev") {
        chain_diverged(op.device.as_bytes(), op.seq)
    } else {
        err
    }
}

fn batch_records(ops: &[Op]) -> Result<Vec<Vec<u8>>, String> {
    // 单条独立成批的最大编码字节数：Message::OpsBatch/PushOps 编码后长度 = 4(count) + Σ(4 + len)，
    // 必须严格 ≤ frame::MAX_PAYLOAD（seal 的上限），额外预留 1 KiB 余量确保绝不触帧上限。
    const MAX_SINGLE_BATCH_BYTES: usize = crate::frame::MAX_PAYLOAD - 1024;
    let mut records = Vec::with_capacity(ops.len().min(MAX_BATCH_OPS));
    let mut bytes = 4usize; // records 的 u32 长度前缀
    for op in ops.iter().take(MAX_BATCH_OPS) {
        let record = op.encode_record();
        let cost = 4 + record.len(); // 每条的 u32 长度前缀
        if records.is_empty() {
            if 4 + cost > MAX_SINGLE_BATCH_BYTES {
                return Err(format!(
                    "单条操作 {} 字节超过同步单帧上限（约 {} 字节），无法传输，请精简单条内容",
                    record.len(),
                    MAX_SINGLE_BATCH_BYTES
                ));
            }
        } else if bytes + cost > MAX_BATCH_BYTES {
            break;
        }
        bytes += cost;
        records.push(record);
    }
    Ok(records)
}

fn local_heads(store: &Store) -> Result<Vec<HeadEntry>, String> {
    Ok(store
        .heads()?
        .into_iter()
        .map(|h| HeadEntry {
            device: *h.device.as_bytes(),
            seq: h.seq,
            hash: h.hash,
        })
        .collect())
}

/// 客户端：拉取对端缺失 Op，并把本地新增推给对方。
pub fn client_sync(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
) -> Result<SyncStats, String> {
    client_sync_inner(store, conn, snapshot_import, None, None, None, None, true, None)
}

/// 客户端：在 Op 复制之外同步照片原图（按内容寻址分块传输）。
pub fn client_sync_with_photos(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
    photos_root: &Path,
    blobs: &crate::blob::BlobStore,
) -> Result<SyncStats, String> {
    client_sync_inner(store, conn, snapshot_import, Some((photos_root, blobs)), None, None, None, true, None)
}

/// 带真实进度回调的客户端同步：操作拉/推按条、照片按张 + 字节推进。
pub fn client_sync_with_progress(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
    photos_root: &Path,
    blobs: &crate::blob::BlobStore,
    progress: ProgressCallback<'_>,
) -> Result<SyncStats, String> {
    client_sync_inner(store, conn, snapshot_import, Some((photos_root, blobs)), None, None, Some(progress), true, None)
}

/// 完整客户端同步：额外交换监听端口/电脑名（用于对端回连与双向自动同步），
/// 按「初始数据 → 拉取记录 → 推送记录 → 同步照片」固定顺序推进进度；
/// 用户关闭自动同步时通过 `cancel` 标志立即中止。
pub fn client_sync_full(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
    photos_root: &Path,
    blobs: &crate::blob::BlobStore,
    listen_port: u16,
    name: &str,
    cancel: Option<&AtomicBool>,
    progress: ProgressCallback<'_>,
) -> Result<SyncStats, String> {
    client_sync_full_opts(
        store,
        conn,
        snapshot_import,
        photos_root,
        blobs,
        listen_port,
        name,
        cancel,
        progress,
        true,
        None,
    )
}

/// 完整客户端同步（可配置）：`include_photos` 控制是否同步照片；`guard` 在业务数据交换前校验对端身份。
pub fn client_sync_full_opts(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
    photos_root: &Path,
    blobs: &crate::blob::BlobStore,
    listen_port: u16,
    name: &str,
    cancel: Option<&AtomicBool>,
    progress: ProgressCallback<'_>,
    include_photos: bool,
    guard: Option<&PeerIdentityGuard<'_>>,
) -> Result<SyncStats, String> {
    client_sync_inner(
        store,
        conn,
        snapshot_import,
        Some((photos_root, blobs)),
        Some((listen_port, name)),
        cancel,
        Some(progress),
        include_photos,
        guard,
    )
}

fn client_sync_inner(
    store: &mut Store,
    conn: &mut Connection,
    snapshot_import: Option<&Path>,
    photos: Option<(&Path, &crate::blob::BlobStore)>,
    hello_info: Option<(u16, &str)>,
    cancel: Option<&AtomicBool>,
    mut progress: Option<ProgressCallback<'_>>,
    include_photos: bool,
    guard: Option<&PeerIdentityGuard<'_>>,
) -> Result<SyncStats, String> {
    conn.send(&Message::Hello {
        version: PROTOCOL_VERSION,
        device: *store.device_id().as_bytes(),
    })?;
    let mut stats = SyncStats::default();
    match conn.recv()? {
        Message::Hello { version, .. } => check_version(version)?,
        Message::Error { text, .. } => return Err(text),
        _ => return Err("握手后首条消息不是 Hello".into()),
    }
    let known = exchange_device_keys(store, conn)?;

    if hello_info.is_some() || guard.is_some() {
        let (port, name) = hello_info.unwrap_or((0u16, ""));
        conn.send(&Message::HelloInfo {
            listen_port: port,
            name: name.to_string(),
        })?;
        match conn.recv()? {
            Message::HelloInfo { listen_port, name } => {
                stats.peer_listen_port = Some(listen_port);
                if let Some(g) = guard {
                    if let Err(e) = g(&name, &conn.peer.ed25519_public) {
                        let _ = conn.send(&Message::Error { code: 1, text: e.clone() });
                        return Err(e);
                    }
                }
                stats.peer_name = name;
            }
            Message::Error { text, .. } => return Err(text),
            _ => return Err("期望 HelloInfo".into()),
        }
    }
    crate::photosync::check_cancel(cancel)?;

    let mut snapshot_merged = 0usize;
    if let Some(import_dir) = snapshot_import {
        // 本地尚无正式导入基线（含空库或先录了本地操作的新设备）：先拉对端快照补齐基线。
        // 快照 Op 只合并对端本人签名操作且幂等，本地已有 Op 不会丢；落位成功后下次不再拉。
        // 仅在「本地从未导入旧基线、且尚未成功落位过一次对端快照」时拉初始快照；
        // 对纯新建库（两端都没有旧基线 entities.ndjson）首次接管后写 .snapshot-applied 标记，
        // 之后一律走增量 Heads/op 同步，不再每次连接都重拉全量数据库快照。
        if !import_dir.join("entities.ndjson").is_file()
            && !import_dir.join(".snapshot-applied").is_file()
        {
            if let Some(cb) = progress.as_deref_mut() {
                let cb: &mut dyn FnMut(&SyncProgress) = &mut *cb;
                snapshot_merged = request_snapshot(store, conn, import_dir, cancel, Some(cb))?;
            } else {
                snapshot_merged = request_snapshot(store, conn, import_dir, cancel, None)?;
            }
        }
    }

    let heads = local_heads(store)?;
    conn.send(&Message::Heads { entries: heads.clone() })?;
    let remote = match conn.recv()? {
        Message::Heads { entries } => entries,
        Message::Error { text, .. } => return Err(text),
        _ => return Err("期望 Heads".into()),
    };
    let local_map: BTreeMap<[u8; 16], u64> =
        heads.iter().map(|h| (h.device, h.seq)).collect();
    let remote_map: BTreeMap<[u8; 16], u64> =
        remote.iter().map(|h| (h.device, h.seq)).collect();
    // 同序号但链尾哈希不同 → 操作链已分叉（常见于恢复旧备份后又写入新 Op）；立即中止。
    for r in &remote {
        if let Some(l) = heads.iter().find(|h| h.device == r.device) {
            if l.seq == r.seq && l.hash != r.hash {
                return Err(chain_diverged(&r.device, r.seq));
            }
        }
    }

    // 预计算本阶段总量，供进度条显示真实比例。
    let pull_total: u64 = remote.iter()
        .map(|h| h.seq.saturating_sub(local_map.get(&h.device).copied().unwrap_or(0)))
        .sum();
    let push_total: u64 = heads.iter()
        .map(|h| h.seq.saturating_sub(remote_map.get(&h.device).copied().unwrap_or(0)))
        .sum();

    // 固定顺序第 2 步：拉取对端比本地新的设备链（仅确有增量记录才推进度，空核对不推假阶段）。
    if pull_total > 0 {
        if let Some(cb) = progress.as_deref_mut() {
            cb(&SyncProgress {
                phase: "拉取记录", total: pull_total, done: 0,
                stage_hint: "",
                bytes_total: 0, bytes_done: 0,
            });
        }
    }
    for head in &remote {
        let have = local_map.get(&head.device).copied().unwrap_or(0);
        if head.seq <= have {
            continue;
        }
        let mut after = have;
        loop {
            crate::photosync::check_cancel(cancel)?;
            conn.send(&Message::WantOps {
                device: head.device,
                after,
            })?;
            let records = match conn.recv()? {
                Message::OpsBatch { records } => records,
                Message::Error { text, .. } => return Err(text),
                _ => return Err("期望 OpsBatch".into()),
            };
            if records.is_empty() {
                break;
            }
            for record in records {
                let op = Op::decode_record(&record).map_err(|e| e.to_string())?;
                verify_relayed_op(&op, &conn.peer, &known)?;
                if store
                    .apply_remote_op(&op)
                    .map_err(|e| friendly_apply_error(&op, e))?
                {
                    stats.pulled += 1;
                }
                after = op.seq;
            }
            if let Some(cb) = progress.as_deref_mut() {
                cb(&SyncProgress {
                    phase: "拉取记录", total: pull_total, done: stats.pulled as u64,
                    stage_hint: "",
                    bytes_total: 0, bytes_done: 0,
                });
            }
        }
    }
    if pull_total > 0 {
        if let Some(cb) = progress.as_deref_mut() {
            cb(&SyncProgress {
                phase: "拉取记录", total: pull_total, done: pull_total,
                stage_hint: "",
                bytes_total: 0, bytes_done: 0,
            });
        }
    }

    // 固定顺序第 3 步：推送本地比对方新的设备链（仅确有增量记录才推进度）。
    if push_total > 0 {
        if let Some(cb) = progress.as_deref_mut() {
            cb(&SyncProgress {
                phase: "推送记录", total: push_total, done: 0,
                stage_hint: "",
                bytes_total: 0, bytes_done: 0,
            });
        }
    }
    for head in &heads {
        let have = remote_map.get(&head.device).copied().unwrap_or(0);
        if head.seq <= have {
            continue;
        }
        let device = DeviceId::from_bytes(head.device);
        let mut after = have;
        loop {
            crate::photosync::check_cancel(cancel)?;
            let ops = store.ops_after(device, after, MAX_BATCH_OPS)?;
            if ops.is_empty() {
                break;
            }
            let records = batch_records(&ops)?;
            let batch_len = records.len();
            let last_seq = ops[batch_len - 1].seq;
            conn.send(&Message::PushOps { records })?;
            match conn.recv()? {
                Message::Ack { .. } => {}
                Message::Error { text, .. } => return Err(text),
                _ => return Err("期望 Ack".into()),
            }
            after = last_seq;
            stats.pushed += batch_len;
            if let Some(cb) = progress.as_deref_mut() {
                cb(&SyncProgress {
                    phase: "推送记录", total: push_total, done: stats.pushed as u64,
                    stage_hint: "",
                    bytes_total: 0, bytes_done: 0,
                });
            }
        }
    }
    if push_total > 0 {
        if let Some(cb) = progress.as_deref_mut() {
            cb(&SyncProgress {
                phase: "推送记录", total: push_total, done: push_total,
                stage_hint: "",
                bytes_total: 0, bytes_done: 0,
            });
        }
    }

    // 快照合并的操作也计入本次拉取，否则空设备首次同步会显示「拉取 0 条」且不触发界面刷新。
    stats.snapshot_merged = snapshot_merged;
    stats.pulled += snapshot_merged;

    // 固定顺序第 4 步：同步照片原图（未开启照片同步时跳过，直接发 Bye 结束会话）。
    if include_photos {
        if let Some((photos_root, blobs)) = photos {
        crate::photosync::check_cancel(cancel)?;
        // 不再进入/离开照片阶段时强推假进度：只有 photosync 内部确认有真实网络照片传输才回调，
        // 无照片变化时步骤条从「同步记录」直接走到「完成」，不闪现「同步照片」也不虚报大字节数。
        let tombstones = store.photo_tombstones_with_path()?;
        let photos = match progress.as_deref_mut() {
            Some(cb) => {
                let cb: &mut dyn FnMut(&SyncProgress) = &mut *cb;
                crate::photosync::client_sync_photos_phased_full(
                    conn, photos_root, blobs, &tombstones, cancel,
                    Some(&mut |phase, done, total, bdone, btotal| cb(&SyncProgress {
                        phase: if phase == "照片收尾" { "照片收尾" } else { "同步照片" },
                        stage_hint: if phase == "照片发送" { "passive-send" } else if phase == "同步照片" { "active-pull" } else { "" },
                        total, done,
                        bytes_total: if phase == "照片收尾" { 0 } else { btotal },
                        bytes_done: if phase == "照片收尾" { 0 } else { bdone },
                    })),
                )?
            }
            None => crate::photosync::client_sync_photos_phased_full(
                conn, photos_root, blobs, &tombstones, cancel, None,
            )?,
        };
        stats.add_photos(photos);
        }
    }

    conn.send(&Message::Bye)?;
    Ok(stats)
}

/// 服务端：响应一次客户端同步会话。
///
/// 会话中任一处失败，都先把原因作为 `Message::Error` 发给客户端再返回，
/// 否则客户端只会看到「连接中断」，不知道服务端为什么拒绝。
pub fn serve_once(
    store: &mut Store,
    blobs: Option<&crate::blob::BlobStore>,
    conn: &mut Connection,
) -> Result<SyncStats, String> {
    serve_once_with_progress(store, blobs, conn, 0, "", None, None)
}

/// 带进度回调与自身监听信息的服务端会话：把接收/发送/照片进度实时回报给界面，
/// 并通过 HelloInfo 把自己的监听端口与电脑名告诉客户端，双方都能回连；
/// 用户关闭自动同步时通过 `cancel` 标志立即中止。
pub fn serve_once_with_progress(
    store: &mut Store,
    blobs: Option<&crate::blob::BlobStore>,
    conn: &mut Connection,
    listen_port: u16,
    name: &str,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(&SyncProgress)>,
) -> Result<SyncStats, String> {
    serve_once_with_progress_opts(store, blobs, conn, listen_port, name, cancel, progress, true, None)
}

/// 服务端会话（可配置）：`include_photos` 为 false 时不提供也不拉取照片；
/// `guard` 在收到对端 HelloInfo（或任何业务请求）时、回复/处理业务数据前校验对端身份。
pub fn serve_once_with_progress_opts(
    store: &mut Store,
    blobs: Option<&crate::blob::BlobStore>,
    conn: &mut Connection,
    listen_port: u16,
    name: &str,
    cancel: Option<&AtomicBool>,
    progress: Option<&mut dyn FnMut(&SyncProgress)>,
    include_photos: bool,
    guard: Option<&PeerIdentityGuard<'_>>,
) -> Result<SyncStats, String> {
    let result = serve_once_inner(store, blobs, conn, listen_port, name, cancel, progress, include_photos, guard);
    if let Err(reason) = &result {
        if reason == "同步已取消" {
            // 对方主动暂停：告知对端是正常暂停而不是连接故障。
            let _ = conn.send(&Message::Error { code: 9, text: "对方电脑同步已暂停".into() });
        } else {
            let text = reason.chars().take(2048).collect::<String>();
            let _ = conn.send(&Message::Error { code: 1, text });
        }
    }
    result
}

fn serve_once_inner(
    store: &mut Store,
    blobs: Option<&crate::blob::BlobStore>,
    conn: &mut Connection,
    listen_port: u16,
    name: &str,
    cancel: Option<&AtomicBool>,
    mut progress: Option<&mut dyn FnMut(&SyncProgress)>,
    include_photos: bool,
    guard: Option<&PeerIdentityGuard<'_>>,
) -> Result<SyncStats, String> {
    let mut stats = SyncStats::default();
    let effective_blobs = if include_photos { blobs } else { None };

    match conn.recv()? {
        Message::Hello { version, .. } => {
            check_version(version)?;
            conn.send(&Message::Hello {
                version: PROTOCOL_VERSION,
                device: *store.device_id().as_bytes(),
            })?;
        }
        Message::Error { text, .. } => return Err(text),
        _ => return Err("首条消息不是 Hello".into()),
    }
    let known = exchange_device_keys(store, conn)?;
    let mut heads_sent = false;
    let mut guard_checked = false;
    let mut recv_done = 0u64;
    let mut send_done = 0u64;
    let mut srv_net_pulled_count = 0u64;
    let mut srv_net_pulled_bytes = 0u64;
    let mut srv_wanted_hashes: std::collections::BTreeMap<[u8; 32], u64> = std::collections::BTreeMap::new();
    let mut srv_sent_per_hash: std::collections::BTreeMap<[u8; 32], u64> = std::collections::BTreeMap::new();
    let mut srv_sent_done_hashes = std::collections::BTreeSet::new();
    let mut srv_sent_bytes = 0u64;
    let mut srv_photo_pull_done_signaled = false;
    loop {
        crate::photosync::check_cancel(cancel)?;
        let msg = conn.recv()?;
        // 防御：对端若不发 HelloInfo 直接请求业务数据，也必须先过 guard。
        if !guard_checked
            && matches!(
                msg,
                Message::SnapshotWant
                    | Message::Heads { .. }
                    | Message::WantOps { .. }
                    | Message::PushOps { .. }
            )
        {
            if let Some(g) = guard {
                if let Err(e) = g("", &conn.peer.ed25519_public) {
                    return Err(e);
                }
            }
            guard_checked = true;
        }
        match msg {
            Message::SnapshotWant => send_snapshot(store, conn)?,
            Message::Heads { .. } => {
                if heads_sent {
                    return Err("重复 Heads".into());
                }
                conn.send(&Message::Heads {
                    entries: local_heads(store)?,
                })?;
                heads_sent = true;
            }
            Message::HelloInfo { listen_port: peer_port, name: peer_name } => {
                // 必须在回复 HelloInfo、进入后续任何业务数据交换之前完成身份守卫。
                if let Some(g) = guard {
                    if let Err(e) = g(&peer_name, &conn.peer.ed25519_public) {
                        return Err(e);
                    }
                }
                guard_checked = true;
                stats.peer_listen_port = Some(peer_port);
                if !peer_name.is_empty() {
                    stats.peer_name = peer_name;
                }
                conn.send(&Message::HelloInfo {
                    listen_port,
                    name: name.to_string(),
                })?;
            }
            Message::WantOps { device, after } => {
                crate::photosync::check_cancel(cancel)?;
                let ops = store.ops_after(DeviceId::from_bytes(device), after, MAX_BATCH_OPS)?;
                let records = batch_records(&ops)?;
                // 按实际打包发送的条数计进度（batch_records 可能按字节截断为更少条数）。
                let count = records.len() as u64;
                conn.send(&Message::OpsBatch { records })?;
                send_done += count;
                if count > 0 {
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&SyncProgress {
                            phase: "发送记录", total: 0, done: send_done,
                            stage_hint: "",
                            bytes_total: 0, bytes_done: 0,
                        });
                    }
                }
            }
            Message::PushOps { records } => {
                let mut last = None;
                let mut applied = 0u64;
                for record in records {
                    crate::photosync::check_cancel(cancel)?;
                    let op = Op::decode_record(&record).map_err(|e| e.to_string())?;
                    verify_relayed_op(&op, &conn.peer, &known)?;
                    if store
                        .apply_remote_op(&op)
                        .map_err(|e| friendly_apply_error(&op, e))?
                    {
                        stats.pulled += 1;
                        applied += 1;
                    }
                    last = Some((op.device, op.seq));
                }
                if let Some((device, seq)) = last {
                    conn.send(&Message::Ack {
                        device: *device.as_bytes(),
                        seq,
                    })?;
                }
                if applied > 0 {
                    recv_done += applied;
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&SyncProgress {
                            phase: "接收记录", total: 0, done: recv_done,
                            stage_hint: "",
                            bytes_total: 0, bytes_done: 0,
                        });
                    }
                }
            }
            Message::BlobWant { hash, chunk } => {
                let Some(blobs) = effective_blobs else {
                    conn.send(&Message::Error {
                        code: 2,
                        text: "对端没有开启对象库".into(),
                    })?;
                    continue;
                };
                let hex = crate::blob::hex(&hash);
                match blobs.read_chunk(&hex, chunk as u64) {
                    Ok(data) => {
                        let len = data.len() as u64;
                        conn.send(&Message::BlobChunk { hash, chunk, data })?;
                        // 分母只统计对方实际通过 BlobWant 索要的照片，而不是本地全部照片清单。
                        let sz = std::fs::metadata(blobs.path_for(&hex))
                            .map(|m| m.len())
                            .unwrap_or(len);
                        let entry_sz = *srv_wanted_hashes.entry(hash).or_insert(sz);
                        srv_sent_bytes += len;
                        let cur = srv_sent_per_hash.entry(hash).or_insert(0);
                        *cur += len;
                        if entry_sz > 0 && *cur >= entry_sz {
                            srv_sent_done_hashes.insert(hash);
                        }
                        if let Some(cb) = progress.as_deref_mut() {
                            let wanted_bytes_sum: u64 = srv_wanted_hashes.values().sum();
                            cb(&SyncProgress {
                                phase: "同步照片",
                                stage_hint: "passive-send",
                                total: srv_net_pulled_count + srv_wanted_hashes.len() as u64,
                                done: srv_net_pulled_count + srv_sent_done_hashes.len() as u64,
                                bytes_total: srv_net_pulled_bytes + wanted_bytes_sum,
                                bytes_done: srv_net_pulled_bytes + srv_sent_bytes,
                            });
                        }
                    }
                    Err(e) => conn.send(&Message::Error { code: 2, text: e })?,
                }
            }
            Message::PhotoManifest { entries } => {
                let root = store
                    .db_path()
                    .parent()
                    .unwrap_or(Path::new("."))
                    .to_path_buf();
                let photos_root = root.join("photos");
                let tombstones = store.photo_tombstones_with_path()?;
                let photos = match progress.as_deref_mut() {
                    Some(cb) => {
                        let cb: &mut dyn FnMut(&SyncProgress) = &mut *cb;
                        crate::photosync::serve_manifest_phased_full(
                            effective_blobs, &photos_root, conn, entries, &tombstones, cancel,
                            Some(&mut |phase, done, total, bdone, btotal| cb(&SyncProgress {
                                phase: if phase == "照片收尾" { "照片收尾" } else { "同步照片" },
                                stage_hint: if phase == "同步照片" { "active-pull" } else { "" },
                                total, done,
                                bytes_total: if phase == "照片收尾" { 0 } else { btotal },
                                bytes_done: if phase == "照片收尾" { 0 } else { bdone },
                            })),
                        )?
                    }
                    None => crate::photosync::serve_manifest_full(
                        effective_blobs, &photos_root, conn, entries, &tombstones, cancel, None,
                    )?,
                };
                srv_net_pulled_count = photos.net_pulled_count;
                srv_net_pulled_bytes = photos.net_pulled_bytes;
                stats.add_photos(photos);
            }
            Message::PhotoPhaseDone => {
                // 客户端在拉完自己需要的照片后会发回 PhotoPhaseDone；收到它说明对端的照片网络拉取已结束，
                // 立即给界面一个确定的收尾进度信号，不再干等下一条 Bye 期间卡在被动发送百分比。
                if !srv_photo_pull_done_signaled {
                    srv_photo_pull_done_signaled = true;
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&SyncProgress {
                            phase: "照片收尾",
                            stage_hint: "",
                            total: 1, done: 1, bytes_total: 0, bytes_done: 0,
                        });
                    }
                }
            }
            Message::BlobDone { hash } => {
                // 客户端拉完一整张照片的确认：补记完成张数（幂等），不重复累加字节。
                if srv_wanted_hashes.contains_key(&hash) && srv_sent_done_hashes.insert(hash) {
                    if let Some(cb) = progress.as_deref_mut() {
                        let wanted_bytes_sum: u64 = srv_wanted_hashes.values().sum();
                        cb(&SyncProgress {
                            phase: "同步照片",
                            stage_hint: "passive-send",
                            total: srv_net_pulled_count + srv_wanted_hashes.len() as u64,
                            done: srv_net_pulled_count + srv_sent_done_hashes.len() as u64,
                            bytes_total: srv_net_pulled_bytes + wanted_bytes_sum,
                            bytes_done: (srv_net_pulled_bytes + srv_sent_bytes).min(srv_net_pulled_bytes + wanted_bytes_sum),
                        });
                    }
                }
            }
            Message::Ping => conn.send(&Message::Pong)?,
            Message::Bye => break,
            Message::Error { text, .. } => return Err(text),
            _ => return Err("同步会话中出现意外消息".into()),
        }
    }
    stats.pushed = send_done as usize;
    // 服务端在 BlobWant 分支直接发给客户端的照片不在 serve_manifest 的拉取统计内，这里统一计入发送统计。
    stats.photos_sent += srv_sent_done_hashes.len() as usize;
    stats.bytes_sent += srv_sent_bytes;
    Ok(stats)
}
/// 客户端：按块拉取一个内容寻址对象，断点续传由调用方决定从哪个块开始。
/// 返回落盘后的字节数；整文件哈希在 `commit_part` 中校验。
pub fn fetch_blob(
    blobs: &crate::blob::BlobStore,
    conn: &mut Connection,
    hash: &str,
    chunks: u32,
) -> Result<u64, String> {
    let raw = crate::blob::unhex(hash)?;
    let mut total = 0u64;
    for index in 0..chunks {
        conn.send(&Message::BlobWant {
            hash: raw,
            chunk: index,
        })?;
        match conn.recv()? {
            Message::BlobChunk { data, .. } => {
                blobs.write_part(hash, index as u64, &data)?;
                total += data.len() as u64;
            }
            Message::Error { text, .. } => return Err(text),
            _ => return Err("期望 BlobChunk".into()),
        }
    }
    conn.send(&Message::BlobDone { hash: raw })?;
    let meta = blobs.commit_part(hash)?;
    Ok(meta.size.max(total))
}

const MAX_SNAPSHOT_DB: u64 = 64 * 1024 * 1024;
const MAX_SNAPSHOT_FILE: u64 = 16 * 1024 * 1024;
const MAX_SNAPSHOT_TOTAL: u64 = 64 * 1024 * 1024;
const MAX_SNAPSHOT_FILES: usize = 512;

/// 快照导入文件名白名单：只接受 `ndjson`/`json`，挡住路径穿越、备用数据流（`:`）
/// 和 Windows 保留设备名（CON/PRN/AUX/NUL/COM1-9/LPT1-9）。
/// 服务端与客户端共用，避免已配对设备借快照往 `data/import/` 写任意文件或 ADS。
fn safe_snapshot_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 200
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name.chars().any(|c| c.is_control())
    {
        return false;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "ndjson" && ext != "json" {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0');
    !reserved
}

fn sha256_file_stream(path: &Path) -> Result<[u8; 32], String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; SNAPSHOT_CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn read_chunk(file: &mut std::fs::File, buf: &mut [u8]) -> Result<usize, String> {
    use std::io::Read;
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file
            .read(&mut buf[filled..])
            .map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// 服务端：把当前库做一致性快照（VACUUM INTO）和导入文件分块流给对端。
fn send_snapshot(store: &mut Store, conn: &mut Connection) -> Result<(), String> {
    let db_path = store.db_path().to_path_buf();
    let root = db_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let tmp_dir = root.join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建 tmp 失败：{e}"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let snap = tmp_dir.join(format!("snapshot-{}-{nonce}.db", std::process::id()));
    store.backup_snapshot(&snap)?;
    let result = (|| -> Result<(), String> {
        let db_size = std::fs::metadata(&snap)
            .map_err(|e| format!("读取快照失败：{e}"))?
            .len();
        if db_size > MAX_SNAPSHOT_DB {
            conn.send(&Message::Error {
                code: 3,
                text: "数据库超过 64 MB，暂不支持整库快照".into(),
            })?;
            return Ok(());
        }
        let db_sha256 = sha256_file_stream(&snap)?;
        let chunk_len = SNAPSHOT_CHUNK_SIZE as u64;
        let db_chunks = if db_size == 0 { 0 } else { db_size.div_ceil(chunk_len) as u32 };
        let import_dir = root.join("import");
        let mut files = Vec::new();
        let mut paths: Vec<(String, std::path::PathBuf)> = Vec::new();
        let mut total_import = 0u64;
        match std::fs::read_dir(&import_dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("读取导入目录失败：{e}")),
            Ok(entries) => {
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| format!("读取导入目录项失败：{e}"))?;
                let path = entry.path();
                if path.is_file() {
                    candidates.push(path);
                }
            }
            candidates.sort();
            for path in candidates {
                let Some(name) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_string())
                else {
                    continue;
                };
                if !safe_snapshot_name(&name) {
                    continue;
                }
                let is_entities = name == "entities.ndjson";
                // 文件大小读取 IO 失败必须显式报错，不能静默漏发基线文件。
                let size = std::fs::metadata(&path)
                    .map_err(|e| format!("读取导入文件信息失败 {}：{e}", path.display()))?
                    .len();
                if size > MAX_SNAPSHOT_FILE || total_import.saturating_add(size) > MAX_SNAPSHOT_TOTAL {
                    if is_entities {
                        return Err(format!(
                            "导入基线 entities.ndjson 大小 {size} 字节超出快照预算上限，拒绝发送缺少主基线的快照"
                        ));
                    }
                    continue;
                }
                if files.len() >= MAX_SNAPSHOT_FILES {
                    if is_entities {
                        return Err(
                            "快照文件数量超预算，主基线 entities.ndjson 未能纳入，拒绝发送不完整快照"
                                .into(),
                        );
                    }
                    // 非必需文件跳过数量超预算项，但继续扫描确保若后面遇到 entities.ndjson 仍会显式报错。
                    continue;
                }
                // 哈希读取失败（如文件被占用/读取错误）立即返回 Err，绝不漏发。
                let sha256 = sha256_file_stream(&path)
                    .map_err(|e| format!("读取导入文件哈希失败 {}：{e}", path.display()))?;
                total_import += size;
                files.push(SnapshotFile {
                    name: name.clone(),
                    size,
                    sha256,
                });
                paths.push((name, path));
            }
            if !files.iter().any(|f| f.name == "entities.ndjson")
                && import_dir.join("entities.ndjson").is_file()
            {
                return Err("导入基线 entities.ndjson 未能纳入快照，拒绝发送不完整快照".into());
            }
            }
        }
        conn.send(&Message::SnapshotMeta {
            db_size,
            db_sha256,
            db_chunks,
            files,
        })?;
        // 数据库快照流式分块发送，不在内存里整库驻留。
        let mut snap_file = std::fs::File::open(&snap).map_err(|e| format!("读取快照失败：{e}"))?;
        let mut buf = vec![0u8; SNAPSHOT_CHUNK_SIZE];
        for index in 0..db_chunks {
            let remaining = db_size - index as u64 * chunk_len;
            let want = remaining.min(chunk_len) as usize;
            let got = read_chunk(&mut snap_file, &mut buf[..want])?;
            if got != want {
                return Err("快照文件读取不完整".into());
            }
            conn.send(&Message::SnapshotChunk {
                index,
                data: buf[..want].to_vec(),
            })?;
        }
        // 导入文件同样按 1 MB 分块，单文件大于 2 MB 也能传。
        for (name, path) in paths {
            let mut file = std::fs::File::open(&path).map_err(|e| format!("读取导入文件失败：{e}"))?;
            let mut chunk = 0u32;
            loop {
                let got = read_chunk(&mut file, &mut buf)?;
                if got == 0 {
                    break;
                }
                conn.send(&Message::SnapshotFileData {
                    name: name.clone(),
                    chunk,
                    data: buf[..got].to_vec(),
                })?;
                chunk += 1;
            }
        }
        conn.send(&Message::SnapshotDone)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&snap);
    result
}

/// 客户端：拉取快照，把对端设备的 Op 合并进本地库，并把导入文件校验后落盘。
fn request_snapshot(
    store: &mut Store,
    conn: &mut Connection,
    import_dir: &Path,
    cancel: Option<&AtomicBool>,
    mut progress: Option<&mut dyn FnMut(&SyncProgress)>,
) -> Result<usize, String> {
    crate::photosync::check_cancel(cancel)?;
    conn.send(&Message::SnapshotWant)?;
    let (db_size, db_sha256, db_chunks, files) = match conn.recv()? {
        Message::SnapshotMeta {
            db_size,
            db_sha256,
            db_chunks,
            files,
        } => (db_size, db_sha256, db_chunks, files),
        Message::Error { text, .. } => return Err(text),
        _ => return Err("期望 SnapshotMeta".into()),
    };
    let files_total: u64 = files.iter().map(|f| f.size).sum();
    let total_bytes = db_size.saturating_add(files_total);
    if let Some(cb) = progress.as_deref_mut() {
        cb(&SyncProgress {
            phase: "拉取初始数据", total: 0, done: 0,
            stage_hint: "",
            bytes_total: total_bytes, bytes_done: 0,
        });
    }
    let chunk_len = SNAPSHOT_CHUNK_SIZE as u64;
    let expected_chunks = if db_size == 0 { 0 } else { db_size.div_ceil(chunk_len) };
    if db_size > MAX_SNAPSHOT_DB || db_chunks as u64 != expected_chunks {
        return Err("快照元数据非法或超过 64 MB，拒绝拉取".into());
    }
    if files.len() > MAX_SNAPSHOT_FILES {
        return Err("快照导入文件数量过多，拒绝拉取".into());
    }
    let mut total_import = 0u64;
    let mut seen_names = std::collections::BTreeSet::new();
    for expected in &files {
        if !safe_snapshot_name(&expected.name) {
            return Err(format!(
                "快照文件名非法（只允许 ndjson/json，不得含 : 或 Windows 保留设备名）：{}",
                expected.name
            ));
        }
        if !seen_names.insert(&expected.name) {
            return Err(format!("快照包含重复文件名：{}", expected.name));
        }
        if expected.size > MAX_SNAPSHOT_FILE {
            return Err(format!("快照导入文件过大：{}", expected.name));
        }
        total_import = total_import.saturating_add(expected.size);
        if total_import > MAX_SNAPSHOT_TOTAL {
            return Err("快照导入文件合计过大，拒绝拉取".into());
        }
    }
    let root = store
        .db_path()
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let tmp_dir = root.join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建 tmp 失败：{e}"))?;
    let snap = tmp_dir.join(format!("incoming-snapshot-{}.db", std::process::id()));
    let downloaded = (|| -> Result<(), String> {
        use std::io::Write;
        let mut file = std::fs::File::create(&snap).map_err(|e| format!("写快照失败：{e}"))?;
        let mut hasher = Sha256::new();
        let mut received = 0u64;
        for index in 0..db_chunks {
            crate::photosync::check_cancel(cancel)?;
            let remaining = db_size - index as u64 * chunk_len;
            let want = remaining.min(chunk_len) as usize;
            match conn.recv()? {
                Message::SnapshotChunk { index: got, data } => {
                    if got != index {
                        return Err("快照分块顺序不符".into());
                    }
                    if data.len() != want {
                        return Err("快照分块大小非法".into());
                    }
                    received += data.len() as u64;
                    if received > db_size {
                        return Err("快照总大小超过声明值".into());
                    }
                    hasher.update(&data);
                    file.write_all(&data).map_err(|e| format!("写快照失败：{e}"))?;
                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&SyncProgress {
                            phase: "拉取初始数据", total: 0, done: 0,
                            stage_hint: "",
                            bytes_total: total_bytes, bytes_done: received,
                        });
                    }
                }
                Message::Error { text, .. } => return Err(text),
                _ => return Err("期望 SnapshotChunk".into()),
            }
        }
        if received != db_size {
            return Err("快照大小不一致".into());
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if digest != db_sha256 {
            return Err("快照哈希不一致".into());
        }
        file.sync_all().map_err(|e| format!("同步快照失败：{e}"))?;
        Ok(())
    })();
    if let Err(e) = downloaded {
        let _ = std::fs::remove_file(&snap);
        return Err(e);
    }

    // 先把全部导入文件下载到 .snap.tmp 并校验，任何一步失败都不动正式文件与本地库；
    // 这样失败重试时本地仍是「空库 + 无基线」，下次同步会重新拉快照，不会永久丢基线。
    std::fs::create_dir_all(import_dir).map_err(|e| format!("创建导入目录失败：{e}"))?;
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut files_received = 0u64;
    for expected in &files {
        let tmp = import_dir.join(format!("{}.snap.tmp", expected.name));
        let written = (|| -> Result<(), String> {
            use std::io::Write;
            let mut file =
                std::fs::File::create(&tmp).map_err(|e| format!("写导入文件失败：{e}"))?;
            let mut hasher = Sha256::new();
            let mut received = 0u64;
            let mut chunk_index = 0u32;
            while received < expected.size {
                crate::photosync::check_cancel(cancel)?;
                match conn.recv()? {
                    Message::SnapshotFileData { name, chunk, data } => {
                        if name != expected.name {
                            return Err(format!(
                                "快照文件顺序不符：期望 {}，收到 {name}",
                                expected.name
                            ));
                        }
                        if chunk != chunk_index {
                            return Err(format!("快照文件分块顺序不符：{}", expected.name));
                        }
                        if data.is_empty() || data.len() > SNAPSHOT_CHUNK_SIZE {
                            return Err(format!("快照文件分块大小非法：{}", expected.name));
                        }
                        if received + data.len() as u64 > expected.size {
                            return Err(format!("快照文件大小不符：{}", expected.name));
                        }
                        hasher.update(&data);
                        file.write_all(&data).map_err(|e| format!("写导入文件失败：{e}"))?;
                        received += data.len() as u64;
                        chunk_index += 1;
                        if let Some(cb) = progress.as_deref_mut() {
                            cb(&SyncProgress {
                                phase: "拉取初始数据", total: 0, done: 0,
                                stage_hint: "",
                                bytes_total: total_bytes,
                                bytes_done: db_size + files_received + received,
                            });
                        }
                    }
                    Message::Error { text, .. } => return Err(text),
                    _ => return Err("期望 SnapshotFileData".into()),
                }
            }
            if received != expected.size {
                return Err(format!("快照文件大小不符：{}", expected.name));
            }
            let digest: [u8; 32] = hasher.finalize().into();
            if digest != expected.sha256 {
                return Err(format!("快照文件哈希不符：{}", expected.name));
            }
            file.sync_all().map_err(|e| format!("同步导入文件失败：{e}"))?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            for (old_tmp, _) in &staged {
                let _ = std::fs::remove_file(old_tmp);
            }
            let _ = std::fs::remove_file(&snap);
            return Err(e);
        }
        files_received += expected.size;
        staged.push((tmp, import_dir.join(&expected.name)));
    }
    match conn.recv()? {
        Message::SnapshotDone => {}
        Message::Error { text, .. } => {
            for (old_tmp, _) in &staged {
                let _ = std::fs::remove_file(old_tmp);
            }
            let _ = std::fs::remove_file(&snap);
            return Err(text);
        }
        _ => {
            for (old_tmp, _) in &staged {
                let _ = std::fs::remove_file(old_tmp);
            }
            let _ = std::fs::remove_file(&snap);
            return Err("期望 SnapshotDone".into());
        }
    }

    // 先合并数据库；只有合并成功才把 .snap.tmp 改名为正式导入文件。
    // 若先改名后合并，合并失败会留下「空库 + 基线已存在」，下次同步误判为
    // 非空设备而永久跳过快照，基线再也无法补回。
    let merge = (|| -> Result<usize, String> {
        let snap_conn =
            rusqlite::Connection::open(&snap).map_err(|e| format!("打开快照库失败：{e}"))?;
        let mut stmt = snap_conn
            .prepare("SELECT record FROM op_log ORDER BY device_id, seq")
            .map_err(|e| format!("读取快照日志失败：{e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .map_err(|e| e.to_string())?;
        let mut ops: Vec<Op> = Vec::new();
        for row in rows {
            let bytes = row.map_err(|e| e.to_string())?;
            ops.push(Op::decode_record(&bytes).map_err(|e| e.to_string())?);
        }
        drop(stmt);
        drop(snap_conn);
        let mut merged = 0usize;
        for op in ops {
            crate::photosync::check_cancel(cancel)?;
            // 只合并握手对端自己的操作；其他设备的操作没有公钥，等直连时再拉。
            if op.device.as_bytes() != &conn.peer.device_id {
                continue;
            }
            verify_op(&op, &conn.peer)?;
            if store
                .apply_remote_op(&op)
                .map_err(|e| friendly_apply_error(&op, e))?
            {
                merged += 1;
            }
        }
        Ok(merged)
    })();
    let merged = match merge {
        Ok(n) => n,
        Err(e) => {
            // 合并失败：正式基线文件尚未改名，仍是「空库 + 无基线」，下次可重试。
            for (tmp, _) in &staged {
                let _ = std::fs::remove_file(tmp);
            }
            let _ = std::fs::remove_file(&snap);
            return Err(e);
        }
    };

    // 合并成功后才替换正式导入文件；entities.ndjson 最后换。
    // 此时本地库已合并成功，改名失败只清理剩余临时文件，已落位的基线保留。
    staged.sort_by_key(|(_, dest)| {
        dest.file_name().and_then(|n| n.to_str()) == Some("entities.ndjson")
    });
    // 外层只在正式 entities.ndjson 不存在时才请求快照；本地 import 目录里可能已有其它同名残留文件
    // （如上次中断留下的非基线文件）。Windows 上 rename 不覆盖已存在的目标，同名时先把本地旧文件
    // 挪到 backups/ 保留备份再落位，第二步失败则恢复原文件，绝不让「拉基线」卡死报错。
    let backups_dir = root.join("backups");
    for (idx, (tmp, dest)) in staged.iter().enumerate() {
        if dest.exists() {
            if let Err(e) = std::fs::create_dir_all(&backups_dir) {
                for (left_tmp, _) in &staged {
                    let _ = std::fs::remove_file(left_tmp);
                }
                let _ = std::fs::remove_file(&snap);
                return Err(format!("创建导入备份目录失败：{e}"));
            }
            let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("import.json");
            let backup = backups_dir.join(format!("snapshot-prev-{}-{idx}-{name}", std::process::id()));
            if let Err(e) = std::fs::rename(dest, &backup) {
                for (left_tmp, _) in &staged {
                    let _ = std::fs::remove_file(left_tmp);
                }
                let _ = std::fs::remove_file(&snap);
                return Err(format!("备份已有导入文件失败：{e}"));
            }
            if let Err(e) = std::fs::rename(tmp, dest) {
                let _ = std::fs::rename(&backup, dest);
                for (left_tmp, _) in &staged {
                    let _ = std::fs::remove_file(left_tmp);
                }
                let _ = std::fs::remove_file(&snap);
                return Err(format!("替换导入文件失败：{e}"));
            }
        } else if let Err(e) = std::fs::rename(tmp, dest) {
            for (left_tmp, _) in &staged {
                let _ = std::fs::remove_file(left_tmp);
            }
            let _ = std::fs::remove_file(&snap);
            return Err(format!("替换导入文件失败：{e}"));
        }
    }
    let _ = std::fs::remove_file(&snap);
    // 写 .snapshot-applied 前做最终落位核对：meta 声明的所有文件都必须已成功落位且字节数与声明一致；
    // 若包含主基线 entities.ndjson，额外核对其内容哈希（按原字节数 + 哈希双重确认，兼容对端本身为 0 字节的空基线）。
    if staged.len() != files.len() {
        return Err("快照落位文件数与清单不一致，拒绝写入快照完成标记".into());
    }
    for expected in &files {
        let dest = import_dir.join(&expected.name);
        let landed_len = std::fs::metadata(&dest)
            .map_err(|e| format!("核对快照落位文件失败 {}：{e}", expected.name))?
            .len();
        if landed_len != expected.size {
            return Err(format!(
                "快照文件 {} 落位字节数 {landed_len} 与声明 {} 不一致，拒绝写入快照完成标记",
                expected.name, expected.size
            ));
        }
        if expected.name == "entities.ndjson" {
            let landed_sha = sha256_file_stream(&dest)?;
            if landed_sha != expected.sha256 {
                return Err(
                    "导入基线 entities.ndjson 落位哈希与快照声明不一致，拒绝写入快照完成标记".into(),
                );
            }
        }
    }
    // 快照数据已合并进本地库且导入文件落位完成：写入落位标记（点开头、非 ndjson/json，不会被当基线发送）。
    std::fs::write(import_dir.join(".snapshot-applied"), b"1")
        .map_err(|e| format!("写入快照落位标记失败：{e}"))?;
    if let Some(cb) = progress.as_deref_mut() {
        cb(&SyncProgress {
            phase: "拉取初始数据", total: merged as u64, done: merged as u64,
            stage_hint: "",
            bytes_total: total_bytes, bytes_done: total_bytes,
        });
    }
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use itm_core::clock::Hlc;
    use itm_core::ids::{DeviceId, EntityId};
    use itm_core::op::{Deps, EntityKind, Op, ZERO_HASH};
    use itm_core::value::Value;
    use std::collections::BTreeMap;

    /// 单批按累计字节截断：一条大备注不会让整批超过帧上限而永远发不出去。
    #[test]
    fn batch_is_capped_by_bytes_not_only_count() {
        let device = DeviceId::from_bytes([1u8; 16]);
        let mut ops = Vec::new();
        for seq in 1..=20u64 {
            let mut fields = BTreeMap::new();
            fields.insert(
                "remark".into(),
                Value::text(&"备".repeat(120_000)),
            );
            ops.push(Op::new(
                device,
                seq,
                Hlc::new(seq, 0),
                Deps::new(),
                EntityKind::TenantVisit,
                EntityId::derive("t", &[&seq.to_string()]),
                fields,
                ZERO_HASH,
            ));
        }
        let records = batch_records(&ops).unwrap();
        assert!(!records.is_empty());
        assert!(records.len() < ops.len(), "应该按字节截断，而不是一次全发");
        let bytes: usize = 4 + records.iter().map(|r| 4 + r.len()).sum::<usize>();
        assert!(bytes <= MAX_BATCH_BYTES, "批次字节数 {bytes} 超上限");
        assert_eq!(records.len(), 2, "每条约 360KB，1MB 上限约放 2 条");
    }

    fn big_op(seq: u64, text_len: usize) -> Op {
        let mut fields = BTreeMap::new();
        fields.insert("remark".into(), Value::text(&"x".repeat(text_len)));
        Op::new(
            DeviceId::from_bytes([2u8; 16]),
            seq,
            Hlc::new(seq, 0),
            Deps::new(),
            EntityKind::TenantVisit,
            EntityId::derive("t", &[&seq.to_string()]),
            fields,
            ZERO_HASH,
        )
    }

    #[test]
    fn single_oversized_op_is_reported_clearly() {
        // 只有超过单帧负载安全上限（接近 MAX_PAYLOAD ≈ 2 MiB）才报错；1 MiB~1.8 MiB 单条允许独立成批。
        let op = big_op(1, crate::frame::MAX_PAYLOAD);
        let err = batch_records(&[op]).unwrap_err();
        assert!(err.contains("单条操作"), "{err}");
    }

    #[test]
    fn single_op_between_batch_and_frame_limit_forms_own_batch() {
        let big = big_op(1, 1_400_000); // 约 1.4 MB：> MAX_BATCH_BYTES(1 MiB)，< 单帧上限与 1.8 MB 存储上限
        let small = big_op(2, 100);
        let big_record_len = big.encode_record().len();
        // 大条在前：第一条单独成批。
        let r1 = batch_records(&[big.clone(), small.clone()]).unwrap();
        assert_eq!(r1.len(), 1, "1.4 MiB 单条应独立成批");
        let msg = Message::PushOps { records: r1 };
        assert!(msg.encode().len() <= crate::frame::MAX_PAYLOAD, "编码后负载绝不能超单帧上限");
        // 小条在前：首批只装得下小条（连同大条会超 1 MiB 常规批上限），大条留给下一批独立成批。
        let r_first = batch_records(&[small.clone(), big.clone()]).unwrap();
        assert_eq!(r_first.len(), 1, "首批应截断在大条之前，不把小条与大条混在一批超 1 MiB");
        assert!(r_first[0].len() < 1_000);
        // 下一轮以小条 seq 之后继续取，大条成为批首后独立成批发送。
        let r_second = batch_records(&[big]).unwrap();
        assert_eq!(r_second.len(), 1, "大条在下一批作为首条时独立成批");
        assert_eq!(r_second[0].len(), big_record_len);
        assert!(big_record_len < itm_store::MAX_OP_RECORD_BYTES);
    }

    #[test]
    fn snapshot_name_whitelist_rejects_traversal_ads_and_reserved_devices() {
        for bad in [
            "",
            "a.txt",
            "a.exe",
            "a.json:stream",
            "../a.json",
            "a\\b.json",
            "a..json",
            ".hidden.json",
            "CON.json",
            "nul.json",
            "COM1.json",
            "LPT9.json",
            "a/b.json",
            "a b.json.exe",
        ] {
            assert!(!safe_snapshot_name(bad), "应拒绝：{bad}");
        }
        for good in [
            "entities.ndjson",
            "photos.json",
            "tenant_report_templates.json",
            "A.Json",
        ] {
            assert!(safe_snapshot_name(good), "应接受：{good}");
        }
    }

    #[test]
    fn chain_error_is_explained_as_possible_backup_restore() {
        let msg = friendly_apply_error(
            &Op::new(
                DeviceId::from_bytes([3u8; 16]),
                7,
                Hlc::new(7, 0),
                Deps::new(),
                EntityKind::TenantVisit,
                EntityId::derive("t", &["x"]),
                BTreeMap::new(),
                ZERO_HASH,
            ),
            "序号冲突：03030303030303030303030303030303 #7".into(),
        );
        assert!(msg.contains("恢复过旧备份"), "{msg}");
        assert!(msg.contains("分叉"), "{msg}");
        let disk = friendly_apply_error(
            &Op::new(
                DeviceId::from_bytes([4u8; 16]),
                1,
                Hlc::new(1, 0),
                Deps::new(),
                EntityKind::TenantVisit,
                EntityId::derive("t", &["y"]),
                BTreeMap::new(),
                ZERO_HASH,
            ),
            "写入操作日志失败：磁盘已满".into(),
        );
        assert!(disk.contains("磁盘已满"), "{disk}");
    }
}
