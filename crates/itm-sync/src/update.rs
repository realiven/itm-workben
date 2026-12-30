//! 更新包清单与签名（Ed25519）。
//!
//! 清单是行式文本，便于人工核对；签名覆盖整个清单字节。
//! 校验更新包时同时检查：签名、文件存在、大小、SHA-256，以及路径穿越。

use crate::blob::{hex, hex_byte, unhex};
use crate::noise::StaticIdentity;
use ring::signature::{Ed25519KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &str = "ITMUPDATE1";

/// 发布签名公钥（对应私钥由发布脚本在离线环境保管，不入仓库）。
pub const RELEASE_PUBLIC_KEY: [u8; 32] = [
    0x95, 0x25, 0xa5, 0xeb, 0xbc, 0x81, 0x3d, 0x62, 0xc6, 0xa8, 0xcc, 0x51, 0xd3, 0xa8, 0x6a, 0xab,
    0x9d, 0xcb, 0x1f, 0xfd, 0x0a, 0x69, 0x70, 0x71, 0x85, 0xa6, 0x61, 0xbe, 0x68, 0x2a, 0x37, 0x64,
];

pub const MANIFEST_FILE: &str = "manifest.txt";
pub const SIGNATURE_FILE: &str = "manifest.sig";
const PENDING_FILE: &str = "pending.txt";
/// 安装进行中的标记：开始替换文件前写入，全部替换完成并写下待确认标记后删除。
/// 启动时若它还在，说明上次安装中途被打断（断电、被强杀），需要按回滚备份恢复。
const INSTALLING_FILE: &str = "installing.txt";
const ROLLBACK_DIR: &str = "rollback";
/// 下载到本地的更新包目录前缀：`updates/online-<版本>/`。
const ONLINE_DIR_PREFIX: &str = "online-";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub version: String,
    pub files: usize,
    pub rollback_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateFile {
    pub path: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub channel: String,
    pub files: Vec<UpdateFile>,
}

impl UpdateManifest {
    pub fn new(version: &str, channel: &str, files: Vec<UpdateFile>) -> Self {
        Self {
            version: version.to_string(),
            channel: channel.to_string(),
            files,
        }
    }

    /// 规范编码：文件按路径升序，行式文本。
    pub fn encode(&self) -> Vec<u8> {
        let mut out = format!("{MAGIC}\nversion {}\nchannel {}\n", self.version, self.channel);
        let mut files = self.files.clone();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in files {
            out.push_str(&format!(
                "file {} {} {}\n",
                file.size,
                hex(&file.sha256),
                file.path
            ));
        }
        out.into_bytes()
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "清单不是 UTF-8")?;
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err("不是联齐消防工作台的更新清单".into());
        }
        let mut version = None;
        let mut channel = None;
        let mut files = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.splitn(4, ' ');
            match parts.next() {
                Some("version") => version = Some(parts.next().ok_or("版本行为空")?.to_string()),
                Some("channel") => channel = Some(parts.next().ok_or("通道行为空")?.to_string()),
                Some("file") => {
                    let size = parts
                        .next()
                        .ok_or("文件行缺大小")?
                        .parse::<u64>()
                        .map_err(|_| "文件大小非法")?;
                    let hash = unhex(parts.next().ok_or("文件行缺哈希")?)?;
                    let path = parts.next().ok_or("文件行缺路径")?.to_string();
                    check_safe_path(&path)?;
                    files.push(UpdateFile {
                        path,
                        size,
                        sha256: hash,
                    });
                }
                _ => return Err(format!("清单行无法识别：{line}")),
            }
        }
        Ok(Self {
            version: version.ok_or("清单缺版本")?,
            channel: channel.ok_or("清单缺通道")?,
            files,
        })
    }

    pub fn sign(&self, identity: &StaticIdentity) -> Result<[u8; 64], String> {
        sign_with_seed(&identity.ed25519_seed, &self.encode())
    }

    pub fn verify(&self, signature: &[u8; 64], public: &[u8; 32]) -> Result<(), String> {
        verify_bytes(&self.encode(), signature, public)
    }
}

/// 用 32 字节 Ed25519 种子对任意字节签名（供发布脚本与清单签名使用）。
pub fn sign_with_seed(seed: &[u8; 32], bytes: &[u8]) -> Result<[u8; 64], String> {
    let keys = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| "签名密钥无效")?;
    Ok(keys
        .sign(bytes)
        .as_ref()
        .try_into()
        .expect("Ed25519 签名固定 64 字节"))
}

pub fn verify_bytes(bytes: &[u8], signature: &[u8; 64], public: &[u8; 32]) -> Result<(), String> {
    UnparsedPublicKey::new(&ED25519, public)
        .verify(bytes, signature)
        .map_err(|_| "更新包签名无效".to_string())
}

/// 解析 128 个十六进制字符的清单签名。输入是下载来、尚未验签的文本：
/// 按字节取值，畸形内容只返回错误，不会 panic。
pub fn parse_signature(text: &str) -> Result<[u8; 64], String> {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() != 128 {
        return Err("更新签名长度必须是 128 个十六进制字符".into());
    }
    let mut out = [0u8; 64];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = hex_byte(&bytes[i * 2..i * 2 + 2])
            .ok_or_else(|| "更新签名包含非十六进制字符".to_string())?;
    }
    Ok(out)
}

pub fn encode_signature(signature: &[u8; 64]) -> String {
    hex(signature)
}

fn check_safe_path(path: &str) -> Result<(), String> {
    let p = PathBuf::from(path);
    if path.is_empty()
        || p.is_absolute()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(':')
    {
        return Err(format!("更新包路径非法：{path}"));
    }
    for part in path.split(['/', '\\']) {
        if part == ".." {
            return Err(format!("更新包路径包含上级目录：{path}"));
        }
        // 口径与 replica.rs 的 safe_snapshot_name 一致：拦 Windows 保留设备名
        // （CON/PRN/AUX/NUL/COM1-9/LPT1-9，含带扩展名）与尾随点/空格。
        if part.is_empty() {
            continue;
        }
        if part.trim_end_matches(['.', ' ']).len() != part.len() {
            return Err(format!("更新包路径段含尾随点或空格：{path}"));
        }
        let stem = part.split('.').next().unwrap_or("");
        let upper = stem.to_ascii_uppercase();
        let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.as_bytes()[3].is_ascii_digit()
                && upper.as_bytes()[3] != b'0');
        if reserved {
            return Err(format!("更新包路径包含 Windows 保留设备名：{path}"));
        }
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<[u8; 32], String> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(|e| format!("读取更新文件失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取更新文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/// 校验清单声明的每个文件：存在、大小、SHA-256。
pub fn verify_files(manifest: &UpdateManifest, root: &Path) -> Result<(), String> {
    for file in &manifest.files {
        check_safe_path(&file.path)?;
        let path = root.join(&file.path);
        let meta = fs::metadata(&path).map_err(|_| format!("更新包缺少文件：{}", file.path))?;
        if meta.len() != file.size {
            return Err(format!(
                "文件大小不符：{}（期望 {}，实际 {}）",
                file.path,
                file.size,
                meta.len()
            ));
        }
        let actual = sha256_file(&path)?;
        if actual != file.sha256 {
            return Err(format!("文件哈希不符：{}", file.path));
        }
    }
    Ok(())
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn validate_version(version: &str) -> Result<(), String> {
    if version.is_empty()
        || version.len() > 64
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        || version == "."
        || version == ".."
    {
        return Err(format!("更新版本号非法：{version}"));
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut file = fs::File::create(&tmp).map_err(|e| format!("写临时文件失败：{e}"))?;
        file.write_all(bytes).map_err(|e| format!("写入失败：{e}"))?;
        file.sync_all().map_err(|e| format!("同步失败：{e}"))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("替换文件失败：{e}"))
}

fn copy_file_staged(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建更新目录失败：{e}"))?;
    }
    let tmp = dst.with_extension("tmp");
    {
        use std::io::{Read, Write};
        let mut input = fs::File::open(src).map_err(|e| format!("读取更新文件失败：{e}"))?;
        let mut file = fs::File::create(&tmp).map_err(|e| format!("写更新临时文件失败：{e}"))?;
        let mut buf = [0u8; 256 * 1024];
        loop {
            let n = input.read(&mut buf).map_err(|e| format!("读取更新文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| format!("写更新文件失败：{e}"))?;
        }
        file.sync_all().map_err(|e| format!("同步更新文件失败：{e}"))?;
    }
    fs::rename(&tmp, dst).map_err(|e| format!("提交更新临时文件失败：{e}"))
}

/// 读取并完整校验一个更新包目录：签名、版本、文件存在、大小与 SHA-256。
///
/// 签名校验针对 `manifest.txt` 的原始字节（发布脚本签的就是文件字节），
/// 而不是重新排序后的规范编码——这样清单里文件行的先后顺序不影响验签。
pub fn load_package(pkg_dir: &Path, public: &[u8; 32]) -> Result<UpdateManifest, String> {
    let manifest_bytes = fs::read(pkg_dir.join(MANIFEST_FILE))
        .map_err(|_| format!("更新包缺少 {}", MANIFEST_FILE))?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    validate_version(&manifest.version)?;
    let sig_text = fs::read_to_string(pkg_dir.join(SIGNATURE_FILE))
        .map_err(|_| format!("更新包缺少 {}", SIGNATURE_FILE))?;
    let sig = parse_signature(&sig_text)?;
    verify_bytes(&manifest_bytes, &sig, public)?;
    verify_files(&manifest, pkg_dir)?;
    Ok(manifest)
}

fn clear_readonly_and_remove(path: &Path) {
    if let Ok(md) = fs::metadata(path) {
        let mut perms = md.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
    let _ = fs::remove_file(path);
}

/// 安全地把回滚备份 `backup` 放回 `target`（H1 幂等可重入版）：
/// 先把 `backup` 复制到同目录临时文件（绝不移动/删除 `rollback_dir/old/` 里的唯一备份），
/// 再把 `target` 旁路改名后把临时文件 rename 到位；任一步失败清理临时文件并恢复旁路文件。
/// 这样第一次部分回滚成功后备份原件仍在，二次重试绝不会把已恢复文件误判为「更新新增文件」删除。
fn restore_backup_file(backup: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    static COPY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let copy_tmp_name = format!(
        ".restore-copy-{}-{}.tmp",
        std::process::id(),
        COPY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let copy_tmp = target.with_file_name(copy_tmp_name);
    let _ = fs::remove_file(&copy_tmp);
    fs::copy(backup, &copy_tmp)
        .map_err(|e| format!("读取回滚备份失败 {}：{e}（回滚备份保留）", backup.display()))?;
    if !target.exists() {
        if let Err(e) = fs::rename(&copy_tmp, target) {
            let _ = fs::remove_file(&copy_tmp);
            return Err(format!("恢复旧文件失败 {}：{e}", target.display()));
        }
        return Ok(());
    }
    let mut side_name = target
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    side_name.push(".pre-rollback");
    let sideline = target.with_file_name(side_name);
    if sideline.exists() {
        clear_readonly_and_remove(&sideline);
    }
    if let Err(e) = fs::rename(target, &sideline) {
        let _ = fs::remove_file(&copy_tmp);
        return Err(format!("移开现有文件失败 {}：{e}", target.display()));
    }
    match fs::rename(&copy_tmp, target) {
        Ok(()) => {
            clear_readonly_and_remove(&sideline);
            Ok(())
        }
        Err(e) => {
            let _ = fs::rename(&sideline, target);
            let _ = fs::remove_file(&copy_tmp);
            Err(format!("恢复旧文件失败 {}：{e}", target.display()))
        }
    }
}

fn restore_from_rollback(root: &Path, rollback_dir: &Path) -> Result<(), String> {
    let manifest_bytes = fs::read(rollback_dir.join(MANIFEST_FILE))
        .map_err(|e| format!("读取回滚清单失败：{e}"))?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    for file in &manifest.files {
        check_safe_path(&file.path)?;
        let target = root.join(&file.path);
        let backup = rollback_dir.join("old").join(&file.path);
        if backup.exists() {
            restore_backup_file(&backup, &target).map_err(|e| {
                format!("{e}（回滚备份保留在 {}）", rollback_dir.display())
            })?;
        } else if target.exists() {
            // 更新新增的文件，回滚时删除；删除失败必须报错保留备份目录供重试，绝不带着残留文件假报成功清备份。
            if let Err(e) = fs::remove_file(&target) {
                return Err(format!("清理新增文件失败 {}：{e}（回滚备份保留在 {}）", target.display(), rollback_dir.display()));
            }
        }
    }
    Ok(())
}

/// 恢复「安装中途被打断」的现场。
///
/// 不能复用 `restore_from_rollback`：那个函数假定安装已全部完成，会把「回滚备份里没有」
/// 的文件一律当成更新新增的文件删掉；而中断安装里这类文件很可能是旧文件还没轮到替换。
/// 这里靠 `old/`（旧文件备份）和 `new/`（原本不存在、已放置的新文件标记）区分三种状态：
/// 有 old 备份 → 恢复；只有 new 标记 → 删掉新文件；两者都没有 → 还没处理，原样不动。
fn restore_interrupted(root: &Path, rollback_dir: &Path) -> Result<usize, String> {
    let manifest_bytes = fs::read(rollback_dir.join(MANIFEST_FILE))
        .map_err(|e| format!("读取回滚清单失败：{e}"))?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    let mut restored = 0usize;
    for file in &manifest.files {
        check_safe_path(&file.path)?;
        let target = root.join(&file.path);
        let backup = rollback_dir.join("old").join(&file.path);
        let new_mark = rollback_dir.join("new").join(&file.path);
        if backup.is_file() {
            restore_backup_file(&backup, &target).map_err(|e| {
                format!("{e}（回滚备份保留在 {}）", rollback_dir.display())
            })?;
            restored += 1;
        } else if new_mark.is_file() && target.exists() {
            // 更新新增的文件，回滚时删除；删除失败不阻断其余恢复。
            let _ = fs::remove_file(&target);
        }
        // 两者都没有：这个文件还没轮到处理，保持原样。
    }
    Ok(restored)
}

fn rollback_commit(
    root: &Path,
    rollback_dir: &Path,
    processed: &[(String, bool)],
) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    for (path, had_old) in processed.iter().rev() {
        let target = root.join(path);
        if *had_old {
            let backup = rollback_dir.join("old").join(path);
            if let Err(e) = restore_backup_file(&backup, &target) {
                errors.push(e);
            }
        } else if target.exists() {
            if let Err(e) = fs::remove_file(&target) {
                errors.push(format!("清理新增文件失败 {}：{e}", target.display()));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("；"))
    }
}

/// 更新工作目录统一放 data/updates/（与 LanSync 布局一致）；
/// root 仍是程序根目录，仅用于替换 exe/DLL 等程序文件。
fn updates_root(root: &Path) -> PathBuf {
    root.join("data").join("updates")
}

fn read_marker(updates_dir: &Path, name: &str) -> Option<(String, String)> {
    let text = fs::read_to_string(updates_dir.join(name)).ok()?;
    let mut version = None;
    let mut rollback_id = None;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("version=") {
            version = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("rollback_id=") {
            rollback_id = Some(v.trim().to_string());
        }
        // 其它行（如 installed_at）留给看门狗用，旧版本读到这里会忽略。
    }
    Some((version?, rollback_id?))
}

fn read_pending(updates_dir: &Path) -> Option<(String, String)> {
    read_marker(updates_dir, PENDING_FILE)
}

/// 标记内容：版本 + 回滚身份 + 安装时刻（秒）。
fn marker_text(version: &str, rollback_id: &str) -> String {
    let installed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "version={version}\nrollback_id={rollback_id}\ninstalled_at={installed_at}\n"
    )
}

/// 判断回滚标记里的身份是否安全（只用于拼子目录名，必须挡住路径穿越）。
fn valid_rollback_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && id != "."
        && id != ".."
}

/// 安装更新包：先完整校验，再拷入 updates/ 临时目录，逐个原子替换并保留旧文件；
/// 任一文件替换失败都会回滚已替换的文件。
pub fn install_update(root: &Path, pkg_dir: &Path, public: &[u8; 32]) -> Result<InstallReport, String> {
    let manifest = load_package(pkg_dir, public)?;
    let updates_dir = updates_root(root);
    fs::create_dir_all(&updates_dir).map_err(|e| format!("创建 updates 目录失败：{e}"))?;
    let stamp = now_nanos();
    let rollback_id = format!("{}-{stamp}", manifest.version);
    let stage_dir = updates_dir.join(format!(".stage-{}", rollback_id));
    let rollback_dir = updates_dir.join(ROLLBACK_DIR).join(&rollback_id);

    // 1) 把已校验的文件写入临时目录并再次校验落盘后的哈希，避免拷贝期间损坏。
    let stage_result = (|| -> Result<(), String> {
        for file in &manifest.files {
            let src = pkg_dir.join(&file.path);
            let dst = stage_dir.join(&file.path);
            copy_file_staged(&src, &dst)?;
            let actual = sha256_file(&dst)?;
            if actual != file.sha256 || fs::metadata(&dst).map_err(|e| e.to_string())?.len() != file.size {
                return Err(format!("更新文件写入临时目录后校验失败：{}", file.path));
            }
        }
        Ok(())
    })();
    if let Err(e) = stage_result {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(e);
    }

    // 2) 分阶段替换：旧文件先移入 rollback/old，成功后再把新文件放到目标路径。
    fs::create_dir_all(&rollback_dir).map_err(|e| format!("创建回滚目录失败：{e}"))?;
    if let Err(e) = write_atomic(&rollback_dir.join(MANIFEST_FILE), &manifest.encode()) {
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&rollback_dir);
        return Err(e);
    }

    // 2b) 替换前先写「安装中」标记：此后任意一步断电/被强杀，下次启动时都能发现并自愈。
    //     只有全部替换完成、待确认标记也写好之后才会删除它。
    if let Err(e) = write_atomic(
        &updates_dir.join(INSTALLING_FILE),
        marker_text(&manifest.version, &rollback_id).as_bytes(),
    ) {
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&rollback_dir);
        return Err(e);
    }

    let mut processed: Vec<(String, bool)> = Vec::new();
    let mut swap_error: Option<String> = None;
    let mut rollback_failed = false;
    for file in &manifest.files {
        let target = root.join(&file.path);
        let backup = rollback_dir.join("old").join(&file.path);
        let new_mark = rollback_dir.join("new").join(&file.path);
        let had_old = target.exists();
        if had_old {
            if let Err(e) = fs::create_dir_all(backup.parent().unwrap_or(&rollback_dir))
                .map_err(|err| format!("创建回滚子目录失败：{err}"))
                .and_then(|_| {
                    fs::rename(&target, &backup)
                        .map_err(|err| format!("备份旧文件失败 {}：{err}", file.path))
                })
            {
                swap_error = Some(match rollback_commit(root, &rollback_dir, &processed) {
                    Ok(()) => e,
                    Err(re) => {
                        rollback_failed = true;
                        format!("{e}；回滚已替换文件时出错：{re}")
                    }
                });
                break;
            }
        }
        let place_result = (|| -> Result<(), String> {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| format!("创建目标目录失败 {}：{err}", file.path))?;
            }
            fs::rename(stage_dir.join(&file.path), &target)
                .map_err(|err| format!("替换更新文件失败 {}：{err}", file.path))?;
            // 原本不存在的文件：留下标记，中断恢复时才知道它是「新增且已放置」。
            if !had_old {
                write_atomic(&new_mark, b"1")?;
            }
            Ok(())
        })();
        if let Err(e) = place_result {
            let mut notes: Vec<String> = Vec::new();
            if had_old {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(re) = restore_backup_file(&backup, &target) {
                    rollback_failed = true;
                    notes.push(re);
                }
            } else {
                // 新增文件已 rename 到目标位置、但写 new 标记失败：清掉它，
                // 否则它既不在回滚清单里，中断恢复时也认不出是「新增已放置」。
                let _ = fs::remove_file(&target);
            }
            if let Err(re) = rollback_commit(root, &rollback_dir, &processed) {
                rollback_failed = true;
                notes.push(re);
            }
            swap_error = Some(if notes.is_empty() {
                e
            } else {
                format!("{e}；回滚已替换文件时出错：{}", notes.join("；"))
            });
            break;
        }
        processed.push((file.path.clone(), had_old));
    }
    if let Some(e) = swap_error {
        let _ = fs::remove_dir_all(&stage_dir);
        if rollback_failed {
            // 回滚未完全成功时绝不能删掉仅剩的旧文件备份，也不删「安装中」标记（下次启动继续恢复）。
            return Err(format!(
                "{e}；部分旧文件未能恢复，旧文件备份已保留在 {}（重启后将自动继续恢复）",
                rollback_dir.display()
            ));
        }
        let _ = fs::remove_dir_all(&rollback_dir);
        let _ = fs::remove_file(updates_dir.join(INSTALLING_FILE));
        return Err(e);
    }

    let _ = fs::remove_dir_all(&stage_dir);
    let pending = marker_text(&manifest.version, &rollback_id);
    if let Err(e) = write_atomic(&updates_dir.join(PENDING_FILE), pending.as_bytes()) {
        // 写不了确认标记时立刻回滚，避免留下无人负责的半更新。
        // 恢复失败时保留回滚目录，下次启动还能继续恢复；并把恢复的真实错误返回。
        if let Err(restore_err) = restore_from_rollback(root, &rollback_dir) {
            return Err(format!(
                "写待确认标记失败：{e}；回滚恢复也失败：{restore_err}（旧文件备份保留在 {}）",
                rollback_dir.display()
            ));
        }
        let _ = fs::remove_dir_all(&rollback_dir);
        let _ = fs::remove_file(updates_dir.join(INSTALLING_FILE));
        return Err(e);
    }
    // 到这一步安装已经完整落盘：安装中标记可以撤了，接下来交给待确认标记。
    let _ = fs::remove_file(updates_dir.join(INSTALLING_FILE));
    Ok(InstallReport {
        version: manifest.version,
        files: manifest.files.len(),
        rollback_id,
    })
}

/// 启动时调用：先把「上次安装中途被打断」的现场恢复，再处理待确认更新。
///
/// 断电/强杀可能发生在文件替换的任意一步：旧文件已挪走、新文件还没就位，
/// 或新文件已放置但确认标记没写。此时 `installing.txt` 会留下来，
/// 本函数据回滚目录把已处理的文件恢复到安装前状态，再返回提示供界面显示。
fn recover_interrupted_install(root: &Path, updates_dir: &Path) -> Result<Option<String>, String> {
    let Some((version, rollback_id)) = read_marker(updates_dir, INSTALLING_FILE) else {
        return Ok(None);
    };
    if !valid_rollback_id(&rollback_id) {
        return Err("未完成安装的回滚标记非法".into());
    }
    let rollback_dir = updates_dir.join(ROLLBACK_DIR).join(&rollback_id);
    // 极端窗口：待确认标记已写、安装中标记没来得及删。安装其实已完成，交给正常流程。
    if let Some((pending_version, pending_id)) = read_pending(updates_dir) {
        if pending_id == rollback_id {
            let _ = fs::remove_file(updates_dir.join(INSTALLING_FILE));
            let _ = pending_version;
            return Ok(None);
        }
    }
    let restored = restore_interrupted(root, &rollback_dir)?;
    // 恢复成功后才清标记：失败时保留现场，下次启动还能再试。
    fs::remove_file(updates_dir.join(INSTALLING_FILE))
        .map_err(|e| format!("清除安装中标记失败：{e}"))?;
    let _ = fs::remove_dir_all(updates_dir.join(format!(".stage-{rollback_id}")));
    let _ = fs::remove_dir_all(&rollback_dir);
    Ok(Some(format!(
        "上次更新 v{version} 未完成，已恢复 {restored} 个文件到更新前状态"
    )))
}

/// 启动时调用：确认新版本已成功启动并清理回滚备份；
/// 若当前版本与待确认更新不一致，说明新版本未起来，自动回滚。
pub fn startup_check(root: &Path, current_version: &str) -> Result<Option<String>, String> {
    let updates_dir = updates_root(root);
    if let Some(msg) = recover_interrupted_install(root, &updates_dir)? {
        return Ok(Some(msg));
    }
    let Some((version, rollback_id)) = read_pending(&updates_dir) else {
        return Ok(None);
    };
    if !valid_rollback_id(&rollback_id) {
        return Err("待确认更新的回滚标记非法".into());
    }
    let rollback_dir = updates_dir.join(ROLLBACK_DIR).join(&rollback_id);
    if version == current_version {
        let _ = fs::remove_file(updates_dir.join(PENDING_FILE));
        let _ = fs::remove_dir_all(&rollback_dir);
        // 更新已确认：本地那份下载包没用了，顺手清掉，避免 updates/ 越积越大。
        let _ = fs::remove_dir_all(updates_dir.join(format!("{ONLINE_DIR_PREFIX}{version}")));
        Ok(Some(format!("已确认版本 v{version} 正常启动")))
    } else {
        restore_from_rollback(root, &rollback_dir)?;
        let _ = fs::remove_file(updates_dir.join(PENDING_FILE));
        let _ = fs::remove_dir_all(&rollback_dir);
        Ok(Some(format!(
            "更新 v{version} 未正常启动，已自动回滚到 v{current_version}"
        )))
    }
}

/// 手动回滚尚未确认的更新；没有待确认更新时返回 None。
pub fn rollback_pending(root: &Path) -> Result<Option<String>, String> {
    let updates_dir = updates_root(root);
    let Some((version, rollback_id)) = read_pending(&updates_dir) else {
        return Ok(None);
    };
    if !valid_rollback_id(&rollback_id) {
        return Err("待确认更新的回滚标记非法".into());
    }
    let rollback_dir = updates_dir.join(ROLLBACK_DIR).join(&rollback_id);
    restore_from_rollback(root, &rollback_dir)?;
    let _ = fs::remove_file(updates_dir.join(PENDING_FILE));
    let _ = fs::remove_dir_all(&rollback_dir);
    Ok(Some(version))
}

/// 待确认更新的 (版本号, 回滚标记)。
pub fn pending_info(root: &Path) -> Option<(String, String)> {
    read_pending(&updates_root(root))
}

/// 新版本完成界面启动后调用：写确认（删除待确认标记与回滚备份）。
/// 确认之前回滚备份一直保留，看门狗进程可在新版本异常退出时还原旧文件。
pub fn confirm_update(root: &Path, current_version: &str) -> Result<Option<String>, String> {
    let updates_dir = updates_root(root);
    let Some((version, rollback_id)) = read_pending(&updates_dir) else {
        return Ok(None);
    };
    if version != current_version {
        return Ok(None);
    }
    if !valid_rollback_id(&rollback_id) {
        return Err("待确认更新的回滚标记非法".into());
    }
    fs::remove_file(updates_dir.join(PENDING_FILE)).map_err(|e| format!("写更新确认失败：{e}"))?;
    let rollback_dir = updates_dir.join(ROLLBACK_DIR).join(&rollback_id);
    let _ = fs::remove_dir_all(&rollback_dir);
    // 已确认的更新包无需留着；未确认/已回滚的版本保留，方便用户重新安装。
    let _ = fs::remove_dir_all(updates_dir.join(format!("{ONLINE_DIR_PREFIX}{version}")));
    Ok(Some(format!("已确认版本 v{version} 正常启动")))
}

/// 更新目录中是否有待确认的更新版本。
pub fn pending_version(root: &Path) -> Option<String> {
    read_pending(&updates_root(root)).map(|(version, _)| version)
}

/// 待确认更新的状态（供看门狗查询）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingStatus {
    pub version: String,
    pub rollback_id: String,
    /// 标记写入时刻（Unix 秒）；旧格式标记没有这个字段时为 0。
    pub installed_at_secs: u64,
}

/// 读取标记里的安装时刻。旧标记没有 `installed_at=` 时返回 0，保持兼容。
fn read_status(root: &Path) -> Option<PendingStatus> {
    let updates_dir = updates_root(root);
    // 安装中标记优先：此时还没写待确认标记，但更新已经动过文件了。
    let (file, (version, rollback_id)) = if let Some(pair) = read_marker(&updates_dir, INSTALLING_FILE)
    {
        (INSTALLING_FILE, pair)
    } else {
        (PENDING_FILE, read_marker(&updates_dir, PENDING_FILE)?)
    };
    let installed_at_secs = fs::read_to_string(updates_dir.join(file))
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("installed_at="))
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    Some(PendingStatus {
        version,
        rollback_id,
        installed_at_secs,
    })
}

/// 看门狗可查询的完整状态：有未确认的更新时返回 Some。
pub fn pending_status(root: &Path) -> Result<Option<PendingStatus>, String> {
    Ok(read_status(root))
}

/// 判断一个看门狗是否该回滚：待确认更新已超过 `grace` 仍未被确认。
///
/// 由「安装进程自己启动的看门狗」周期性调用（见报告里的界面层调用说明）：
/// 调用方只需在后台线程里按固定间隔调用本函数，`Ok(Some(text))` 表示已回滚、
/// 应把提示写到日志/界面。这样即使新版本入口前就崩溃、永远起不来，也能被回滚。
pub fn watchdog_tick(root: &Path, grace: Duration) -> Result<Option<String>, String> {
    let Some(status) = pending_status(root)? else {
        return Ok(None);
    };
    if !valid_rollback_id(&status.rollback_id) {
        return Err("待确认更新的回滚标记非法".into());
    }
    if status.installed_at_secs == 0 {
        // 旧格式标记没有时间：无法判断超时，不擅自回滚。
        return Ok(None);
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let age = secs.saturating_sub(status.installed_at_secs);
    if Duration::from_secs(age) < grace {
        return Ok(None);
    }
    // 安装中标记还在：本次安装可能仍未完成，交给启动自愈处理，不在这里动。
    if read_marker(&updates_root(root), INSTALLING_FILE).is_some() {
        return Ok(None);
    }
    let version = status.version.clone();
    let rolled = rollback_pending(root)?;
    Ok(Some(
        rolled
            .map(|_| format!("更新 v{version} 超时未确认，已自动回滚"))
            .unwrap_or_else(|| format!("更新 v{version} 超时未确认")),
    ))
}

/// 清掉更新目录里已知模式的残留（启动时调用，界面层在 `startup_check` 之后调用）。
/// 只处理本模块自己命名的临时目录/文件，不碰 `updates/online-<版本>/` 里可用的下载包。
///
/// 返回清掉的条目数。
pub fn cleanup_updates(root: &Path) -> Result<usize, String> {
    let updates_dir = updates_root(root);
    if !updates_dir.is_dir() {
        return Ok(0);
    }
    let pending_id = read_pending(&updates_dir).map(|(_, id)| id);
    let installing_id = read_marker(&updates_dir, INSTALLING_FILE).map(|(_, id)| id);
    let mut removed = 0usize;
    let entries = fs::read_dir(&updates_dir).map_err(|e| format!("读取更新目录失败：{e}"))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        // 下载/安装的中间目录：正常流程成功时会自行删除，残留的是强杀或断电留下的。
        let is_stage = name.starts_with(".download-") || name.starts_with(".stage-");
        let is_orphan_rollback = path.is_dir()
            && name == ROLLBACK_DIR
            && fs::read_dir(&path)
                .map(|entries| {
                    for sub in entries.flatten() {
                        let id = sub.file_name().to_string_lossy().to_string();
                        if Some(id.as_str()) == pending_id.as_deref()
                            || Some(id.as_str()) == installing_id.as_deref()
                        {
                            continue;
                        }
                        if sub.path().is_dir() && fs::remove_dir_all(sub.path()).is_ok() {
                            removed += 1;
                        }
                    }
                    false
                })
                .unwrap_or(false);
        if is_stage || is_orphan_rollback {
            let ok = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if ok.is_ok() {
                removed += 1;
            }
        } else if name.ends_with(".tmp") && path.is_file() {
            // write_atomic / copy_file_staged 的临时文件。
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// 在线更新结果：`None` 表示当前已是最新版本。
#[derive(Clone, Debug)]
pub struct DownloadedUpdate {
    pub version: String,
    pub pkg_dir: PathBuf,
}

/// 更新地址只允许 `https://`——清单和签名都在传输层之外校验，明文 HTTP 会被中间人换成
/// 另一份「签名正确」的包（只要对方也拿到发布公钥，或换掉公钥来源）。测试用的本机回环
/// 例外：`127.0.0.1` / `localhost` / `[::1]` 允许 `http://`，用于本地起一个测试服务器。
fn loopback_host(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| host.split(':').next().unwrap_or(host));
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

pub fn validate_update_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() || url.len() > 512 {
        return Err("更新地址不能为空且不超过 512 个字符".into());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("更新地址不能包含空白或控制字符".into());
    }
    if url.starts_with("https://") {
        return Ok(());
    }
    if url.starts_with("http://") && loopback_host(url) {
        return Ok(());
    }
    Err("更新地址必须采用 https://（仅本机回环测试地址允许 http://）".into())
}

/// 预发布标识符：数字标识符优先级低于非数字标识符；同类内部按数值/字典序比。
/// 变体声明顺序即优先级顺序，derive 的 Ord 正好满足 SemVer 的标识符比较规则。
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum PreId {
    Num(u64),
    Text(String),
}

/// 超长数字段按 u64::MAX 饱和，避免 parse 失败被当成 0 而误判为「更旧」。
fn parse_version_num(s: &str) -> u64 {
    s.parse::<u64>().unwrap_or(u64::MAX)
}

/// 拆成 (核心数字段, 预发布标识符)。构建元数据（+ 之后）不参与比较，直接忽略。
fn version_key(v: &str) -> (Vec<u64>, Option<Vec<PreId>>) {
    let core_and_pre = v.split('+').next().unwrap_or(v);
    let mut parts = core_and_pre.splitn(2, '-');
    let core_str = parts.next().unwrap_or("");
    let pre_str = parts.next();
    let core = core_str
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(parse_version_num)
        .collect();
    let pre = pre_str.map(|p| {
        p.split('.')
            .filter(|s| !s.is_empty())
            .map(|id| {
                if id.chars().all(|c| c.is_ascii_digit()) {
                    PreId::Num(parse_version_num(id))
                } else {
                    PreId::Text(id.to_string())
                }
            })
            .collect()
    });
    (core, pre)
}

pub fn version_newer(candidate: &str, current: &str) -> bool {
    let (a_core, a_pre) = version_key(candidate);
    let (b_core, b_pre) = version_key(current);
    let len = a_core.len().max(b_core.len());
    for i in 0..len {
        let av = a_core.get(i).copied().unwrap_or(0);
        let bv = b_core.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    // 核心版本号相同：无预发布比有预发布更新；同为预发布则逐个标识符比较。
    match (a_pre, b_pre) {
        (None, None) => false,
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (Some(a), Some(b)) => {
            for (x, y) in a.iter().zip(b.iter()) {
                if x != y {
                    return x > y;
                }
            }
            // 前缀相同：标识符更多的那个更新（SemVer：1.0.0-rc.2 > 1.0.0-rc）。
            a.len() > b.len()
        }
    }
}

// ==================== 更新源与下载通道 ====================

/// 一个可用的更新源：更新包目录基址 + 可选代理（None 表示直连）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateSource {
    pub label: String,
    pub url: String,
    pub proxy: Option<String>,
}

/// 公共 GitHub 加速镜像。第三方镜像可能投毒，但这里所有内容都以签名清单为准：
/// 清单签名不对直接拒绝，文件 SHA-256 不对直接拒绝，换镜像不会降低安全性。
const UPDATE_MIRRORS: [(&str, &str); 4] = [
    ("gh-proxy", "https://gh-proxy.com/"),
    ("ghfast", "https://ghfast.top/"),
    ("ghproxy.net", "https://ghproxy.net/"),
    ("gh.ddlc", "https://gh.ddlc.top/"),
];

fn normalize_base(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

fn valid_proxy_url(p: &str) -> bool {
    p.starts_with("http://")
        || p.starts_with("https://")
        || p.starts_with("socks5://")
        || p.starts_with("socks4://")
}

/// 环境变量代理。用户机器上可能残留指向没开的端口的 HTTPS_PROXY，所以只作为候选之一。
fn env_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_string();
            if v.is_empty() {
                continue;
            }
            let url = if v.contains("://") {
                v
            } else {
                format!("http://{v}")
            };
            if valid_proxy_url(&url) {
                return Some(url);
            }
        }
    }
    None
}

/// 读取 Windows 系统代理（设置 → 网络和 Internet → 代理）；未启用或读不到返回 None。
#[cfg(windows)]
pub fn system_proxy() -> Option<String> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
        REG_SZ, REG_VALUE_TYPE,
    };
    unsafe {
        let mut hkey = HKEY::default();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"),
            0,
            KEY_READ,
            &mut hkey,
        );
        if rc.0 != 0 {
            return None;
        }
        let read_dword = |name: PCWSTR| -> Option<u32> {
            let mut ty = REG_VALUE_TYPE::default();
            let mut val = 0u32;
            let mut size = std::mem::size_of::<u32>() as u32;
            let rc = RegQueryValueExW(
                hkey,
                name,
                None,
                Some(&mut ty),
                Some(&mut val as *mut u32 as *mut u8),
                Some(&mut size),
            );
            if rc.0 == 0 && ty == REG_DWORD {
                Some(val)
            } else {
                None
            }
        };
        let read_str = |name: PCWSTR| -> Option<String> {
            let mut ty = REG_VALUE_TYPE::default();
            let mut size = 0u32;
            let rc = RegQueryValueExW(hkey, name, None, Some(&mut ty), None, Some(&mut size));
            if rc.0 != 0 || ty != REG_SZ || size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            let rc = RegQueryValueExW(
                hkey,
                name,
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            );
            if rc.0 != 0 {
                return None;
            }
            let u16s: Vec<u16> = buf
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            Some(String::from_utf16_lossy(&u16s))
        };
        let enabled = read_dword(w!("ProxyEnable")).unwrap_or(0) != 0;
        let server = read_str(w!("ProxyServer"));
        let _ = RegCloseKey(hkey);
        if !enabled {
            return None;
        }
        let mut s = server?;
        // 有些配置写成 `http=host:port;https=host:port`
        if s.contains('=') {
            let mut chosen: Option<String> = None;
            for part in s.split(';') {
                let Some((k, v)) = part.split_once('=') else { continue };
                if k.trim().eq_ignore_ascii_case("https") {
                    chosen = Some(v.trim().to_string());
                    break;
                }
                if k.trim().eq_ignore_ascii_case("http") && chosen.is_none() {
                    chosen = Some(v.trim().to_string());
                }
            }
            s = chosen?;
        }
        let s = s.trim().to_string();
        if s.is_empty() {
            return None;
        }
        let url = if s.contains("://") {
            s
        } else {
            format!("http://{s}")
        };
        if valid_proxy_url(&url) {
            Some(url)
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
pub fn system_proxy() -> Option<String> {
    None
}

/// 快速检查代理服务器端口是否真实可连接（最多 500ms）：连不上的死代理直接不进候选源，
/// 避免每个代理候选都白等 4~19 秒连接/读取超时（如环境变量残留指向未开启的本机代理端口）。
fn proxy_tcp_reachable(proxy_url: &str) -> bool {
    let rest = proxy_url.split_once("://").map(|(_, r)| r).unwrap_or(proxy_url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host_port = authority.rsplit_once('@').map(|(_, r)| r).unwrap_or(authority);
    if host_port.is_empty() {
        return false;
    }
    let (host, port) = if host_port.starts_with('[') {
        // IPv6 字面量 [::1]:port
        if let Some(end) = host_port.find(']') {
            let h = host_port[..=end].to_string();
            let p = host_port[end + 1..].trim_start_matches(':').parse::<u16>().unwrap_or(1080);
            (h, p)
        } else {
            return false;
        }
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            (h.to_string(), port)
        } else {
            return false;
        }
    } else {
        let default_port = if proxy_url.starts_with("https://") { 443 } else { 1080 };
        (host_port.to_string(), default_port)
    };
    let target = format!("{host}:{port}");
    let Ok(addrs) = target.to_socket_addrs() else { return false };
    for addr in addrs.take(2) {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok() {
            return true;
        }
    }
    false
}

/// 候选更新源：直连 → 可达的环境/系统代理（自动识别且端口探测可达）→ 公共镜像。
/// 不扫描、不写死任何本机代理端口：代理只来自环境变量或系统代理设置且必须真实可连。
/// 本机回环地址（测试服务器）只走直连，不套代理和镜像。
pub fn candidate_sources(base_url: &str) -> Vec<UpdateSource> {
    let base = normalize_base(base_url);
    let mut out = vec![UpdateSource {
        label: "GitHub 直连".into(),
        url: base.clone(),
        proxy: None,
    }];
    if base.starts_with("http://") && loopback_host(&base) {
        return out;
    }
    let mut proxies: Vec<(String, String)> = Vec::new();
    if let Some(p) = env_proxy() {
        proxies.push(("环境代理".to_string(), p));
    }
    if let Some(p) = system_proxy() {
        if !proxies.iter().any(|(_, existing)| existing == &p) {
            proxies.push(("系统代理".to_string(), p));
        }
    }
    for (label, proxy) in proxies {
        if !proxy_tcp_reachable(&proxy) {
            continue;
        }
        out.push(UpdateSource {
            label,
            url: base.clone(),
            proxy: Some(proxy),
        });
    }
    // 只对 GitHub 原始地址启用公共镜像（自建源不经过第三方）。
    if base.contains("github.com/") {
        for (name, prefix) in UPDATE_MIRRORS {
            out.push(UpdateSource {
                label: format!("镜像 {name}"),
                url: format!("{prefix}{base}"),
                proxy: None,
            });
        }
    }
    out
}

fn build_agent(proxy: Option<&str>, read_secs: u64) -> Result<ureq::Agent, String> {
    build_agent_redirects(proxy, read_secs, 5)
}

fn build_agent_redirects(proxy: Option<&str>, read_secs: u64, redirects: u32) -> Result<ureq::Agent, String> {
    let mut builder = ureq::AgentBuilder::new()
        // 显式关闭环境变量代理：直连与镜像绝不因残留 HTTPS_PROXY 被悄悄导到死端口；
        // 只有显式传入 proxy 的「环境/系统代理」候选源才走代理。
        .try_proxy_from_env(false)
        .redirects(redirects)
        .timeout_connect(Duration::from_secs(4))
        .timeout_read(Duration::from_secs(read_secs))
        .timeout_write(Duration::from_secs(read_secs));
    if let Some(p) = proxy {
        let proxy = ureq::Proxy::new(p).map_err(|e| format!("代理地址无效 {p}：{e}"))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

fn http_get_bytes_checked(
    agent: &ureq::Agent,
    url: &str,
    limit: u64,
    headers: &[(&str, &str)],
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    if cancelled() {
        return Err("更新下载已取消".into());
    }
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = req.call().map_err(|e| http_error(url, e))?;
    if let Some(len) = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > limit {
            return Err(format!("下载内容超过大小上限：{url}"));
        }
    }
    let mut reader = resp.into_reader();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if cancelled() {
            drop(reader);
            return Err("更新下载已取消".into());
        }
        let n = reader.read(&mut chunk).map_err(|e| {
            if cancelled() { "更新下载已取消".to_string() } else { format!("读取下载内容失败：{e}") }
        })?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() as u64 > limit {
            drop(reader);
            return Err(format!("下载内容超过大小上限：{url}"));
        }
    }
    Ok(buf)
}

struct FetchedManifest {
    manifest: UpdateManifest,
    signature: [u8; 64],
    /// 下载到的清单原始字节（签名覆盖的就是它，落盘时必须原样保存）。
    manifest_bytes: Vec<u8>,
}

fn fmt_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1_048_576.0)
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{n} B")
    }
}

fn http_error(url: &str, err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("更新服务器返回 HTTP {code}（{url}）"),
        ureq::Error::Transport(t) => format!("无法连接更新服务器：{t}"),
    }
}

// ==================== 多协议更新源规划（GitHub 官方 API→CDN / Gitee / 代理 / 镜像） ====================

/// 内置的 Gitee 国内备用更新仓库根地址（只作第二顺位备用，GitHub API→CDN 仍为第一优先）。
/// 任何时候都可用环境变量 `ITM_GITEE_URL` 覆盖指定其他 Gitee 仓库根地址（或把 `ITM_UPDATE_URL` 直接设为 Gitee 仓库地址仅走 Gitee）。
pub const DEFAULT_GITEE_REPO_URL: &str = "https://gitee.com/realiven/itm-workben";

/// 规划层额外兜底的公共镜像（排在 GitHub 官方 API 直连、Gitee、用户代理之后，仅作最后备选）。
const PLAN_MIRRORS: [(&str, &str); 2] = [
    ("gh-proxy", "https://gh-proxy.com/"),
    ("gh-proxy.org", "https://gh-proxy.org/"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceFlavor {
    /// 普通目录地址：`{url}/{rel_path}`（自建源、本地回环测试、GitHub latest 地址与镜像前缀）。
    Plain,
    /// GitHub 官方 API→CDN：经 `api.github.com` 资产接口 302 直达 `release-assets.githubusercontent.com`，
    /// 绕开直连常被阻断/超时的 `github.com` 主域名；支持 206 Range 并发分段与断点续传。
    GitHubApi,
    /// Gitee 发行版附件：按 `tag` 拼接 `/releases/download/{tag}/{file}` 直链（不支持 `latest/download` 路由，
    /// 且附件 CDN 忽略 Range 返回 200 全量流——因此走整包流式下载，不强行分段）。
    Gitee,
}

#[derive(Clone, Debug)]
struct PlannedSource {
    label: String,
    url: String,
    proxy: Option<String>,
    flavor: SourceFlavor,
}

impl PlannedSource {
    fn is_loopback(&self) -> bool {
        self.flavor == SourceFlavor::Plain && loopback_host(&self.url)
    }
}

fn parse_host_repo(url: &str, host_marker: &str) -> Option<(String, String)> {
    let idx = url.find(host_marker)?;
    let rest = &url[idx + host_marker.len()..];
    let mut segs = rest.split('/').filter(|s| !s.is_empty());
    let owner = segs.next()?.to_string();
    let repo_raw = segs.next()?.to_string();
    let repo = repo_raw.strip_suffix(".git").unwrap_or(&repo_raw).to_string();
    if owner.is_empty()
        || repo.is_empty()
        || !owner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || !repo.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some((owner, repo))
}

fn parse_github_repo(url: &str) -> Option<(String, String)> {
    parse_host_repo(url, "github.com/")
}

fn parse_gitee_repo(url: &str) -> Option<(String, String)> {
    parse_host_repo(url, "gitee.com/")
}

fn urlencode_seg(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn gitee_repo_url(base_url: &str) -> Option<String> {
    if let Some((owner, repo)) = parse_gitee_repo(base_url) {
        return Some(format!("https://gitee.com/{owner}/{repo}"));
    }
    if let Ok(v) = std::env::var("ITM_GITEE_URL") {
        let t = normalize_base(&v);
        if !t.is_empty() && validate_update_url(&t).is_ok() {
            if let Some((owner, repo)) = parse_gitee_repo(&t) {
                return Some(format!("https://gitee.com/{owner}/{repo}"));
            }
        }
    }
    let t = normalize_base(DEFAULT_GITEE_REPO_URL);
    if !t.is_empty() && validate_update_url(&t).is_ok() {
        if let Some((owner, repo)) = parse_gitee_repo(&t) {
            return Some(format!("https://gitee.com/{owner}/{repo}"));
        }
    }
    None
}

/// 内部下载源规划：保持公开 `candidate_sources` 返回结构不变（兼容外部调用与既有测试），
/// 实际下载/查版本走本规划——优先国内可达的 GitHub 官方 API→CDN 与 Gitee，再用户代理与网页/镜像兜底。
fn plan_sources(base_url: &str) -> Vec<PlannedSource> {
    let base = normalize_base(base_url);
    if base.starts_with("http://") && loopback_host(&base) {
        return vec![PlannedSource {
            label: "本机测试源".into(),
            url: base,
            proxy: None,
            flavor: SourceFlavor::Plain,
        }];
    }
    // 用户直接把 ITM_UPDATE_URL 指向 Gitee 仓库时，只走 Gitee 通道。
    if let Some((owner, repo)) = parse_gitee_repo(&base) {
        return vec![PlannedSource {
            label: "Gitee 国内镜像".into(),
            url: format!("https://gitee.com/{owner}/{repo}"),
            proxy: None,
            flavor: SourceFlavor::Gitee,
        }];
    }
    let mut out: Vec<PlannedSource> = Vec::new();
    if parse_github_repo(&base).is_some() {
        out.push(PlannedSource {
            label: "GitHub 官方直连".into(),
            url: base.clone(),
            proxy: None,
            flavor: SourceFlavor::GitHubApi,
        });
    }
    if let Some(g) = gitee_repo_url(&base) {
        out.push(PlannedSource {
            label: "Gitee 国内镜像".into(),
            url: g,
            proxy: None,
            flavor: SourceFlavor::Gitee,
        });
    }
    let mut proxies: Vec<(String, String)> = Vec::new();
    if let Some(p) = env_proxy() {
        proxies.push(("环境代理".to_string(), p));
    }
    if let Some(p) = system_proxy() {
        if !proxies.iter().any(|(_, existing)| existing == &p) {
            proxies.push(("系统代理".to_string(), p));
        }
    }
    for (label, proxy) in proxies {
        if !proxy_tcp_reachable(&proxy) {
            continue;
        }
        out.push(PlannedSource {
            label,
            url: base.clone(),
            proxy: Some(proxy),
            flavor: SourceFlavor::Plain,
        });
    }
    out.push(PlannedSource {
        label: if base.contains("github.com/") { "GitHub 网页直连" } else { "更新源直连" }.into(),
        url: base.clone(),
        proxy: None,
        flavor: SourceFlavor::Plain,
    });
    if base.contains("github.com/") {
        for (name, prefix) in PLAN_MIRRORS {
            out.push(PlannedSource {
                label: format!("镜像 {name}"),
                url: format!("{prefix}{base}"),
                proxy: None,
                flavor: SourceFlavor::Plain,
            });
        }
    }
    out
}

#[derive(Clone)]
struct MetaAsset {
    api_url: String,
    size: Option<u64>,
}

struct SourceMeta {
    tag: String,
    assets_by_name: std::collections::HashMap<String, MetaAsset>,
}

#[derive(Default)]
struct SourceMetaCache {
    releases: Mutex<std::collections::HashMap<String, Result<Arc<SourceMeta>, String>>>,
    /// GitHub asset API URL → 已解析出的 CDN 签名直链（每个文件整个更新过程只解析一次，不重复消耗 API 配额）。
    cdn_urls: Mutex<std::collections::HashMap<String, String>>,
}

fn meta_cache_key(src: &PlannedSource) -> String {
    format!("{:?}|{}|{:?}", src.flavor, src.url, src.proxy)
}

fn meta_for(src: &PlannedSource, cache: &SourceMetaCache, cancel: &Arc<AtomicBool>) -> Result<Arc<SourceMeta>, String> {
    let key = meta_cache_key(src);
    if let Ok(guard) = cache.releases.lock() {
        // 只命中成功结果；历史遗留或并发写入的 Err 一律视为未命中重新查询，避免一次临时限流/抖动判死整轮备用通道。
        if let Some(Ok(hit)) = guard.get(&key) {
            return Ok(hit.clone());
        }
    }
    let computed = compute_source_meta(src, cancel);
    // 只缓存成功结果，不缓存临时失败 Err。
    if computed.is_ok() {
        if let Ok(mut guard) = cache.releases.lock() {
            guard.insert(key, computed.clone());
        }
    }
    computed
}

/// 下载更新文件时要求源上的发行版 tag 与目标清单版本一致（允许 tag 带 'v' 前缀）。
fn release_tag_matches(tag: &str, expected: &str) -> bool {
    tag.trim().trim_start_matches('v') == expected.trim().trim_start_matches('v')
}

fn compute_source_meta(src: &PlannedSource, cancel: &Arc<AtomicBool>) -> Result<Arc<SourceMeta>, String> {
    let is_stop = || cancel.load(Ordering::SeqCst);
    match src.flavor {
        SourceFlavor::GitHubApi => {
            let (owner, repo) = parse_github_repo(&src.url).ok_or_else(|| "非 GitHub 仓库地址".to_string())?;
            let api = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
            let agent = build_agent(src.proxy.as_deref(), 10)?;
            let bytes = http_get_bytes_checked(
                &agent,
                &api,
                2 * 1024 * 1024,
                &[("User-Agent", "itm-workben-updater"), ("Accept", "application/vnd.github+json")],
                &is_stop,
            )?;
            let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| format!("解析 GitHub 版本信息失败：{e}"))?;
            let tag = v.get("tag_name").and_then(|t| t.as_str()).unwrap_or("").to_string();
            if tag.is_empty() {
                return Err("GitHub 最新发行版缺少 tag_name".into());
            }
            let mut assets_by_name = std::collections::HashMap::new();
            if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
                for a in arr {
                    let Some(name) = a.get("name").and_then(|x| x.as_str()) else { continue };
                    let Some(u) = a.get("url").and_then(|x| x.as_str()) else { continue };
                    let size = a.get("size").and_then(|x| x.as_u64());
                    assets_by_name.insert(name.to_string(), MetaAsset { api_url: u.to_string(), size });
                }
            }
            Ok(Arc::new(SourceMeta { tag, assets_by_name }))
        }
        SourceFlavor::Gitee => {
            let (owner, repo) = parse_gitee_repo(&src.url).ok_or_else(|| "非 Gitee 仓库地址".to_string())?;
            let agent = build_agent(src.proxy.as_deref(), 10)?;
            let api = format!("https://gitee.com/api/v5/repos/{owner}/{repo}/releases/latest");
            let api_res = http_get_bytes_checked(
                &agent,
                &api,
                2 * 1024 * 1024,
                &[("User-Agent", "itm-workben-updater")],
                &is_stop,
            );
            if let Ok(bytes) = api_res {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if let Some(tag) = v.get("tag_name").and_then(|t| t.as_str()).filter(|s| !s.is_empty()) {
                        let mut assets_by_name = std::collections::HashMap::new();
                        if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
                            for a in arr {
                                let Some(name) = a.get("name").and_then(|x| x.as_str()) else { continue };
                                let u = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                let size = a.get("size").and_then(|x| x.as_u64());
                                assets_by_name.insert(name.to_string(), MetaAsset { api_url: u, size });
                            }
                        }
                        return Ok(Arc::new(SourceMeta { tag: tag.to_string(), assets_by_name }));
                    }
                }
            }
            if is_stop() {
                return Err("更新下载已取消".into());
            }
            // API 限流（匿名共享出口可能 403）兜底：跟随 `/releases/latest` 网页 302 跳转，从最终地址 `/tag/<tag>` 取 tag。
            // Gitee 网页跳转不占用 API 配额，实测国内直连约 0.5~1 秒。
            let page = format!("https://gitee.com/{owner}/{repo}/releases/latest");
            let resp = agent
                .get(&page)
                .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) itm-workben-updater")
                .call()
                .map_err(|e| format!("Gitee 查询最新发行版失败：{}", http_error(&page, e)))?;
            let final_url = resp.get_url().to_string();
            drop(resp);
            let tag = final_url
                .split("/tag/")
                .nth(1)
                .map(|s| s.split(['?', '#']).next().unwrap_or("").trim_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("无法从 Gitee 跳转地址解析最新版本号：{final_url}"))?;
            Ok(Arc::new(SourceMeta { tag, assets_by_name: std::collections::HashMap::new() }))
        }
        SourceFlavor::Plain => Err("普通目录源无需元数据".into()),
    }
}

/// 解析某更新源上指定文件的直接下载 URL、额外请求头与已知大小（可选）。
fn resolve_asset_url(
    src: &PlannedSource,
    rel_path: &str,
    cache: &SourceMetaCache,
    cancel: &Arc<AtomicBool>,
    expected_version: Option<&str>,
) -> Result<(String, Vec<(String, String)>, Option<u64>), String> {
    match src.flavor {
        SourceFlavor::Plain => {
            let base = normalize_base(&src.url);
            Ok((
                format!("{base}/{}", rel_path.trim_start_matches('/')),
                Vec::new(),
                None,
            ))
        }
        SourceFlavor::GitHubApi => {
            let meta = meta_for(src, cache, cancel)?;
            if let Some(ev) = expected_version {
                if !release_tag_matches(&meta.tag, ev) {
                    return Err(format!("该线路当前发行版为 {}，与目标更新版本 {ev} 不一致，跳过该源", meta.tag));
                }
            }
            let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
            let asset = meta
                .assets_by_name
                .get(rel_path)
                .or_else(|| meta.assets_by_name.get(name))
                .ok_or_else(|| format!("该线路未发布文件 {name}"))?;
            if let Ok(guard) = cache.cdn_urls.lock() {
                if let Some(u) = guard.get(&asset.api_url) {
                    return Ok((u.clone(), Vec::new(), asset.size));
                }
            }
            let agent = build_agent_redirects(src.proxy.as_deref(), 10, 0)?;
            let resolved: Option<String> = match agent
                .get(&asset.api_url)
                .set("Accept", "application/octet-stream")
                .set("User-Agent", "itm-workben-updater")
                .call()
            {
                Ok(resp) if (300..400).contains(&resp.status()) => resp
                    .header("Location")
                    .map(|s| s.trim().to_string())
                    .filter(|loc| loc.starts_with("https://")),
                _ => None,
            };
            if let Some(loc) = resolved {
                if let Ok(mut guard) = cache.cdn_urls.lock() {
                    guard.insert(asset.api_url.clone(), loc.clone());
                }
                Ok((loc, Vec::new(), asset.size))
            } else {
                // 直跳解析失败时退化为跟随重定向 + Accept 头（ureq 跨域跳转保留 Accept 头，最终 CDN 也不校验该头）。
                Ok((
                    asset.api_url.clone(),
                    vec![("Accept".to_string(), "application/octet-stream".to_string())],
                    asset.size,
                ))
            }
        }
        SourceFlavor::Gitee => {
            let (owner, repo) = parse_gitee_repo(&src.url).ok_or_else(|| "非 Gitee 仓库地址".to_string())?;
            let meta = meta_for(src, cache, cancel)?;
            if let Some(ev) = expected_version {
                if !release_tag_matches(&meta.tag, ev) {
                    return Err(format!("该线路当前发行版为 {}，与目标更新版本 {ev} 不一致，跳过该源", meta.tag));
                }
            }
            let size = meta.assets_by_name.get(rel_path).and_then(|a| a.size);
            let url = format!(
                "https://gitee.com/{owner}/{repo}/releases/download/{}/{}",
                urlencode_seg(&meta.tag),
                urlencode_seg(rel_path.rsplit('/').next().unwrap_or(rel_path))
            );
            Ok((url, Vec::new(), size))
        }
    }
}

/// 从单个 `PlannedSource` 拉取清单与签名并验签；所有读取循环都实时检查 `cancel`/`done`。
fn fetch_manifest_from_plan(
    source: &PlannedSource,
    public: &[u8; 32],
    meta_cache: &SourceMetaCache,
    cancel: &Arc<AtomicBool>,
    done: &Arc<AtomicBool>,
) -> Result<FetchedManifest, String> {
    let is_stop = || cancel.load(Ordering::SeqCst) || done.load(Ordering::SeqCst);
    if is_stop() {
        return Err("更新下载已取消".into());
    }
    let (m_url, m_hdrs, _) = resolve_asset_url(source, MANIFEST_FILE, meta_cache, cancel, None)?;
    if is_stop() {
        return Err("更新下载已取消".into());
    }
    let (s_url, s_hdrs, _) = resolve_asset_url(source, SIGNATURE_FILE, meta_cache, cancel, None)?;

    // manifest 与 sig 并发拉取，两者都带取消检查：一方失败或用户取消时另一方立即断流退出，不留孤儿线程。
    let pair_res: Result<(Result<Vec<u8>, String>, Result<Vec<u8>, String>), String> = std::thread::scope(|s| {
        let agent_sig = build_agent(source.proxy.as_deref(), 12)?;
        let s_url_ref = &s_url;
        let s_hdrs_ref = &s_hdrs;
        let is_stop_sig = &is_stop;
        let sig_handle = s.spawn(move || -> Result<Vec<u8>, String> {
            let m_refs: Vec<(&str, &str)> = s_hdrs_ref.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            http_get_bytes_checked(&agent_sig, s_url_ref, 4096, &m_refs, is_stop_sig)
        });
        let m_res = (|| -> Result<Vec<u8>, String> {
            let agent_m = build_agent(source.proxy.as_deref(), 12)?;
            let m_refs: Vec<(&str, &str)> = m_hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            http_get_bytes_checked(&agent_m, &m_url, 1024 * 1024, &m_refs, &is_stop)
        })();
        let s_res = sig_handle.join().unwrap_or_else(|_| Err("读取更新签名线程异常".into()));
        Ok((m_res, s_res))
    });
    let (m_res, s_res) = pair_res?;
    if cancel.load(Ordering::SeqCst) {
        return Err("更新下载已取消".into());
    }
    let manifest_bytes = m_res?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    validate_version(&manifest.version)?;
    let sig_bytes = s_res?;
    let sig_text = std::str::from_utf8(&sig_bytes).map_err(|_| "更新签名不是 UTF-8".to_string())?;
    let sig = parse_signature(sig_text)?;
    verify_bytes(&manifest_bytes, &sig, public)?;
    Ok(FetchedManifest {
        manifest,
        signature: sig,
        manifest_bytes,
    })
}

/// 可取消的多源清单竞速：第一个验签通过的源立即胜出并置 `done` 通知其余线路断开连接，
/// 所有线程都在 `thread::scope` 内汇合（无游离孤儿线程），取消信号在毫秒级~百毫秒内生效。
fn fetch_manifest_race_plan(
    sources: &[PlannedSource],
    public: &[u8; 32],
    meta_cache: &Arc<SourceMetaCache>,
    cancel: &Arc<AtomicBool>,
) -> Result<(usize, FetchedManifest), String> {
    if sources.is_empty() {
        return Err("没有可用的更新源".into());
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("更新下载已取消".into());
    }
    if sources.len() == 1 {
        let done = Arc::new(AtomicBool::new(false));
        return fetch_manifest_from_plan(&sources[0], public, meta_cache, cancel, &done)
            .map(|f| (0, f))
            .map_err(|e| {
                if cancel.load(Ordering::SeqCst) {
                    "更新下载已取消".to_string()
                } else {
                    format!("无法获取线上版本（{}：{e}）", sources[0].label)
                }
            });
    }
    let done = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel();
        for (idx, src) in sources.iter().enumerate() {
            let tx = tx.clone();
            let done_c = done.clone();
            s.spawn(move || {
                let res = fetch_manifest_from_plan(src, public, meta_cache, cancel, &done_c);
                let _ = tx.send((idx, res));
            });
        }
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(25);
        // 备源先到时的主源优先窗口：兑现「GitHub 第一、Gitee 第二」，防止国内更快的 Gitee 停留在旧版时顶掉新版。
        // 主源先返回则立即胜出（零额外延迟）；备源先返回时最多再给它 2.5s 拿更高/同版本，窗口耗尽或主源失败即用当前最优。
        const PRIMARY_WINDOW: Duration = Duration::from_millis(2500);
        let mut errors = Vec::new();
        let mut best: Option<(usize, FetchedManifest)> = None;
        let mut primary_done = false;
        let mut alt_deadline: Option<Instant> = None;
        let result: Result<(usize, FetchedManifest), String> = loop {
            if cancel.load(Ordering::SeqCst) {
                break Err("更新下载已取消".to_string());
            }
            if let Some((b_idx, _)) = &best {
                if *b_idx == 0 || primary_done {
                    break Ok(best.take().unwrap());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                if let Some(b) = best.take() {
                    break Ok(b);
                }
                errors.push("查询更新版本超时".into());
                break Err(format!("无法获取线上版本（{}）", errors.join("；")));
            }
            let mut slice = (deadline.saturating_duration_since(now)).min(Duration::from_millis(150));
            if let Some(ad) = alt_deadline {
                if now >= ad {
                    if let Some(b) = best.take() {
                        break Ok(b);
                    }
                }
                slice = slice.min(ad.saturating_duration_since(now));
            }
            match rx.recv_timeout(slice) {
                Ok((idx, Ok(fetched))) => {
                    if idx == 0 {
                        primary_done = true;
                    }
                    let replace = match &best {
                        None => true,
                        Some((b_idx, b_f)) => {
                            version_newer(&fetched.manifest.version, &b_f.manifest.version)
                                || (fetched.manifest.version == b_f.manifest.version && idx < *b_idx)
                        }
                    };
                    if replace {
                        best = Some((idx, fetched));
                    }
                    if alt_deadline.is_none() {
                        alt_deadline = Some(Instant::now() + PRIMARY_WINDOW);
                    }
                }
                Ok((idx, Err(e))) => {
                    if idx == 0 {
                        primary_done = true;
                    }
                    errors.push(format!("{}：{e}", sources[idx].label));
                    // 若全部源都已明确失败，recv_timeout 会立即 Disconnected，下方统一返回手中最优结果或错误。
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(b) = best.take() {
                        break Ok(b);
                    }
                    if errors.is_empty() {
                        errors.push("所有更新线路均无响应".into());
                    }
                    break Err(format!("无法获取线上版本（{}）", errors.join("；")));
                }
            }
        };
        done.store(true, Ordering::SeqCst);
        result
    })
}

/// 只查询线上最新版本号（拉签名清单并验签，不下载更新包）。
pub fn fetch_latest_version(base_url: &str, public: &[u8; 32]) -> Result<String, String> {
    fetch_latest_version_with_cancel(base_url, public, &|| false)
}

/// 带外部取消检查的查版本：走多协议源规划（GitHub 官方 API 直连 + 可选 Gitee + 代理/镜像）。
pub fn fetch_latest_version_with_cancel(
    base_url: &str,
    public: &[u8; 32],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<String, String> {
    validate_update_url(base_url)?;
    let sources = plan_sources(base_url);
    let cancel = Arc::new(AtomicBool::new(false));
    // 用短时桥接轮询外部取消闭包：所有 scoped 拉取线程只读 Arc<AtomicBool>，取消时全部立即断开连接。
    let stop_bridge = Arc::new(AtomicBool::new(false));
    let bridge_res = std::thread::scope(|s| {
        let cancel_b = cancel.clone();
        let stop_b = stop_bridge.clone();
        s.spawn(move || {
            while !stop_b.load(Ordering::SeqCst) {
                if cancelled() {
                    cancel_b.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        let meta_cache = Arc::new(SourceMetaCache::default());
        let res = fetch_manifest_race_plan(&sources, public, &meta_cache, &cancel);
        stop_bridge.store(true, Ordering::SeqCst);
        res
    });
    let (_idx, fetched) = bridge_res?;
    Ok(fetched.manifest.version)
}

/// 从单个更新源用 ureq 下载到指定的 `part` 临时文件路径（不 rename；由外层校验大小与 SHA-256 后改名）。
/// 带取消检查与 8 秒滑动窗口低速熔断（窗口内平均速度低于 32KB/s 立即中断换源）。
fn download_file_ureq(
    source: &UpdateSource,
    rel_path: &str,
    part: &Path,
    size: u64,
    cancelled: &dyn Fn() -> bool,
    mut on_bytes: impl FnMut(u64),
) -> Result<(), String> {
    if size > 1024 * 1024 * 1024 {
        return Err(format!("更新文件过大：{rel_path}"));
    }
    if cancelled() {
        return Err("更新下载已取消".into());
    }
    let agent = build_agent(source.proxy.as_deref(), 15)?;
    let base = normalize_base(&source.url);
    let url = format!("{base}/{}", rel_path.trim_start_matches('/'));
    let resp = agent.get(&url).call().map_err(|e| http_error(&url, e))?;
    if let Some(parent) = part.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    {
        use std::io::Write;
        let mut reader = resp.into_reader().take(size + 1);
        let mut file = fs::File::create(part).map_err(|e| format!("创建下载文件失败：{e}"))?;
        let mut buf = [0u8; 64 * 1024];
        let mut copied = 0u64;
        let started = Instant::now();
        let mut win: std::collections::VecDeque<(Instant, u64)> = std::collections::VecDeque::new();
        loop {
            if cancelled() {
                drop(file);
                let _ = fs::remove_file(part);
                return Err("更新下载已取消".into());
            }
            let n = match reader.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(part);
                    return Err(format!("下载更新文件失败：{e}"));
                }
            };
            if n == 0 {
                break;
            }
            if let Err(e) = file.write_all(&buf[..n]) {
                drop(file);
                let _ = fs::remove_file(part);
                return Err(format!("写入更新文件失败：{e}"));
            }
            copied += n as u64;
            on_bytes(copied);
            let now = Instant::now();
            win.push_back((now, n as u64));
            while win.front().map(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(8)).unwrap_or(false) {
                win.pop_front();
            }
            if now.saturating_duration_since(started) >= Duration::from_secs(8) {
                let win_bytes: u64 = win.iter().map(|(_, b)| *b).sum();
                if win_bytes < 8 * 32 * 1024 {
                    drop(file);
                    let _ = fs::remove_file(part);
                    return Err("下载速度过慢（8 秒平均低于 32KB/s），切换更快下载源".into());
                }
            }
            if copied > size {
                drop(file);
                let _ = fs::remove_file(part);
                return Err(format!("更新文件大小不符：{rel_path}（期望 {size}）"));
            }
        }
        file.sync_all().map_err(|e| format!("同步下载文件失败：{e}"))?;
        if copied != size {
            let _ = fs::remove_file(part);
            return Err(format!(
                "更新文件大小不符：{rel_path}（期望 {size}，实际 {copied}）"
            ));
        }
    }
    Ok(())
}

/// 定位 Windows 自带 curl.exe（绝对路径优先，避免 PATH 被同名程序劫持）。
fn find_system_curl() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let p = PathBuf::from(root).join("System32").join("curl.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    Some(PathBuf::from("curl.exe"))
}

fn quiet_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：全程后台静默，绝不弹黑窗、不抢焦点
    }
    cmd
}

// ==================== curl 单流/分段下载与便携压缩包快路径 ====================

#[derive(Clone, Copy, Debug)]
struct CurlStreamOpts {
    expected_size: Option<u64>,
    can_resume: bool,
    max_time_secs: u64,
    speed_limit: u64,
    speed_time: u64,
}

fn child_http_code(child: &mut std::process::Child) -> String {
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    out.trim().to_string()
}

/// 单流 curl 下载到 `part`（供 zip 单流回退与清单散文件使用）：
/// - `can_resume=true` 且本地 `part` 已有字节时加 `-C -` 断点续传；遇退出码 33 或 HTTP 416（服务端不支持断点）
///   删 `part` 并在同一源立即重试一次不带 `-C -` 的全量下载。
/// - `can_resume=false` 开始时删旧 `part` 从头下。
/// - 网络中断/超时/低速熔断一律保留 `can_resume` 的 `.part` 供下一源或下次重开续传；只有完整下完但大小不符
///   （或调用方校验 SHA-256 不符时）才删 `.part`。HTTP 4xx/5xx 带 `-f` 不会把错误页写进 `part`。
fn curl_download_stream(
    curl: &Path,
    url: &str,
    proxy: Option<&str>,
    headers: &[(String, String)],
    part: &Path,
    opts: &CurlStreamOpts,
    stop: &(dyn Fn() -> bool + Sync),
    mut report: impl FnMut(u64),
) -> Result<(), String> {
    if let Some(parent) = part.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    if !opts.can_resume {
        let _ = fs::remove_file(part);
    }
    let size_cap = opts
        .expected_size
        .map(|s| s.saturating_add(1024 * 1024))
        .unwrap_or(512 * 1024 * 1024)
        .min(1024 * 1024 * 1024);
    let mut tried_fresh = false;
    let mut stalled_retries = 0u32;
    loop {
        if stop() {
            return Err("更新下载已取消".into());
        }
        let have = if opts.can_resume {
            fs::metadata(part).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        if let Some(sz) = opts.expected_size {
            if have > sz {
                // 本地残留比期望还大：不带着错误字节续传，清掉重下。
                let _ = fs::remove_file(part);
            }
        }
        let have = if opts.can_resume {
            fs::metadata(part).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let use_resume = opts.can_resume && have > 0;
        report(have);

        let mut cmd = quiet_command(curl);
        cmd.arg("-q") // 首参禁用 ~/.curlrc，防外部配置注入代理
            .arg("-f")
            .arg("-sS")
            .arg("-L")
            .arg("--connect-timeout").arg("5")
            .arg("--max-time").arg(opts.max_time_secs.to_string())
            .arg("--speed-limit").arg(opts.speed_limit.to_string())
            .arg("--speed-time").arg(opts.speed_time.to_string());
        if let Some(p) = proxy {
            cmd.arg("--proxy").arg(p);
        } else {
            cmd.arg("--noproxy").arg("*");
        }
        for (k, v) in headers {
            cmd.arg("-H").arg(format!("{k}: {v}"));
        }
        if use_resume {
            cmd.arg("-C").arg("-");
        }
        cmd.arg("-o").arg(part)
            .arg("-w").arg("%{http_code}")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("启动下载器失败：{e}"))?;
        let started = Instant::now();
        let hard_deadline = Duration::from_secs(opts.max_time_secs.saturating_add(15));
        let outcome: Result<(std::process::ExitStatus, String), String> = loop {
            if stop() {
                let _ = child.kill();
                let _ = child.wait();
                if !opts.can_resume {
                    let _ = fs::remove_file(part);
                }
                return Err("更新下载已取消".into());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = child_http_code(&mut child);
                    break Ok((status, code));
                }
                Ok(None) => {
                    let cur = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
                    report(cur);
                    if cur > size_cap {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = fs::remove_file(part);
                        break Err("下载文件超过大小安全上限".to_string());
                    }
                    if started.elapsed() > hard_deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        if !opts.can_resume {
                            let _ = fs::remove_file(part);
                        }
                        break Err("下载超时（超过最大时限），切换下载源".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(120));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("下载进程异常：{e}"));
                }
            }
        };

        if stop() {
            if !opts.can_resume {
                let _ = fs::remove_file(part);
            }
            return Err("更新下载已取消".into());
        }
        let (status, code) = outcome?;
        let exit_code = status.code().unwrap_or(-1);
        let http_ok = code.starts_with('2');
        if status.success() && http_ok {
            let got = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
            if got > size_cap {
                let _ = fs::remove_file(part);
                return Err("下载文件超过大小安全上限".into());
            }
            if let Some(sz) = opts.expected_size {
                if got != sz {
                    // 已完整结束但大小不符：清掉坏字节避免下次续传累积。
                    let _ = fs::remove_file(part);
                    return Err(format!("文件大小不符（期望 {sz}，实际 {got}）"));
                }
            }
            report(got);
            return Ok(());
        }

        // 服务端不支持断点续传（curl 33 或 HTTP 416）：删 part 在同一源重试一次全量下载。
        if opts.can_resume && !tried_fresh && (exit_code == 33 || code == "416") {
            tried_fresh = true;
            let _ = fs::remove_file(part);
            continue;
        }

        if code.starts_with('4') || code.starts_with('5') || exit_code == 22 {
            // HTTP 错误：`-f` 保证错误页未写入 part；已有部分仍是有效字节（can_resume 时保留）。
            if !opts.can_resume {
                let _ = fs::remove_file(part);
            }
            return Err(format!("更新服务器返回 HTTP {code}（curl 退出码 {exit_code}）"));
        }
        // 网络中断/超时/低速熔断：保留 can_resume 的 part 供下一源或下次重开续传。
        if !opts.can_resume {
            let _ = fs::remove_file(part);
        }
        let got = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        // 瞬时网络错误（部分传输中断 18、超时 28、空回复 52、发送失败 55、接收重置 56）按断点续传自动重试，
        // 连续零进展最多重试 2 次（一旦有新增字节立即清零计数，既兜得住偶发掉线又不会死循环）。
        let is_transient_net = matches!(exit_code, 18 | 28 | 52 | 55 | 56);
        if is_transient_net && !stop() {
            if got > have {
                stalled_retries = 0;
            } else {
                stalled_retries += 1;
            }
            if stalled_retries <= 2 {
                std::thread::sleep(Duration::from_millis(250 * u64::from(stalled_retries)));
                if stop() {
                    return Err("更新下载已取消".into());
                }
                continue;
            }
        }
        let reason = if exit_code == 28 { "下载超时或速度过慢" } else { "网络传输中断" };
        return Err(format!("{reason}（curl 退出码 {exit_code}，HTTP {code}，已保留 {got} 字节）"));
    }
}

#[derive(Debug)]
enum ChunkFail {
    Cancelled,
    RangeUnsupported,
    Failed(String),
}

fn chunk_bounds(size: u64) -> Vec<(u64, u64)> {
    let mib = 1024 * 1024;
    let n = (size.saturating_add(mib - 1) / mib).clamp(1, 6);
    let n = n.min(size.max(1));
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let start = size.saturating_mul(i) / n;
        let end = if i + 1 == n { size - 1 } else { size.saturating_mul(i + 1) / n - 1 };
        out.push((start, end));
    }
    out
}

fn append_chunk_file(seg_tmp: &Path, seg_file: &Path, max_bytes: u64) -> Result<u64, String> {
    let mut input = fs::File::open(seg_tmp).map_err(|e| format!("读取分段临时文件失败：{e}"))?;
    let mut output = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(seg_file)
        .map_err(|e| format!("打开分段缓存文件失败：{e}"))?;
    let mut limited = std::io::Read::by_ref(&mut input).take(max_bytes);
    let copied = std::io::copy(&mut limited, &mut output)
        .map_err(|e| format!("写入分段缓存失败：{e}"))?;
    output.sync_all().map_err(|e| format!("同步分段缓存失败：{e}"))?;
    Ok(copied)
}

/// 最多 6 段并发 HTTP Range 下载（每段独立 `c{i}` 文件，支持断点与跨重开续传），全部完成后流式拼成 `dest`。
fn download_chunked_range(
    curl: &Path,
    url: &str,
    proxy: Option<&str>,
    headers: &[(String, String)],
    size: u64,
    chunks_dir: &Path,
    dest: &Path,
    stop: &(dyn Fn() -> bool + Sync),
    mut report: impl FnMut(u64),
) -> Result<(), ChunkFail> {
    if size == 0 {
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(dest, b"").map_err(|e| ChunkFail::Failed(format!("写入空文件失败：{e}")))?;
        return Ok(());
    }
    fs::create_dir_all(chunks_dir).map_err(|e| ChunkFail::Failed(format!("创建分段目录失败：{e}")))?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| ChunkFail::Failed(format!("创建目标目录失败：{e}")))?;
    }
    let ranges = chunk_bounds(size);
    let n = ranges.len();
    let seg_paths: Vec<PathBuf> = (0..n).map(|i| chunks_dir.join(format!("c{i}"))).collect();
    let mut seg_done: Vec<AtomicU64> = Vec::with_capacity(n);
    for i in 0..n {
        let (s, e) = ranges[i];
        let len_i = e - s + 1;
        let mut cur = fs::metadata(&seg_paths[i]).map(|m| m.len()).unwrap_or(0);
        if cur > len_i {
            let _ = fs::remove_file(&seg_paths[i]);
            cur = 0;
        }
        seg_done.push(AtomicU64::new(cur));
    }

    struct DecOnDrop<'a>(&'a AtomicU64);
    impl Drop for DecOnDrop<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    let local_abort = AtomicBool::new(false);
    let unsupported = AtomicBool::new(false);
    let remaining = AtomicU64::new(n as u64);
    let slots: Vec<Mutex<Option<Result<(), ChunkFail>>>> = (0..n).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|s| {
        for i in 0..n {
            let slot = &slots[i];
            let seg_path = &seg_paths[i];
            let seg_counter = &seg_done[i];
            let ranges_ref = &ranges;
            let stop_ext = stop;
            let local_abort_ref = &local_abort;
            let unsupported_ref = &unsupported;
            let remaining_ref = &remaining;
            s.spawn(move || {
                let _dec = DecOnDrop(remaining_ref);
                let res = (|| -> Result<(), ChunkFail> {
                    let (start_i, end_i) = ranges_ref[i];
                    let len_i = end_i - start_i + 1;
                    let seg_tmp = chunks_dir.join(format!(".c{i}.seg-{}", std::process::id()));
                    let is_stop = || stop_ext() || local_abort_ref.load(Ordering::SeqCst);
                    let mut consecutive_fails = 0u32;
                    loop {
                        if is_stop() {
                            let _ = fs::remove_file(&seg_tmp);
                            if stop_ext() {
                                return Err(ChunkFail::Cancelled);
                            }
                            if unsupported_ref.load(Ordering::SeqCst) {
                                return Err(ChunkFail::RangeUnsupported);
                            }
                            return Err(ChunkFail::Failed("分段下载已被其它失败分段中止".into()));
                        }
                        let mut cur = fs::metadata(seg_path).map(|m| m.len()).unwrap_or(0);
                        if cur > len_i {
                            let _ = fs::remove_file(seg_path);
                            cur = 0;
                        }
                        if cur == len_i {
                            seg_counter.store(len_i, Ordering::Relaxed);
                            return Ok(());
                        }
                        seg_counter.store(cur, Ordering::Relaxed);
                        let _ = fs::remove_file(&seg_tmp);

                        let mut cmd = quiet_command(curl);
                        cmd.arg("-q")
                            .arg("-sS")
                            .arg("-L")
                            .arg("--connect-timeout").arg("5")
                            .arg("--max-time").arg("40")
                            .arg("--speed-limit").arg("32768")
                            .arg("--speed-time").arg("6");
                        if let Some(p) = proxy {
                            cmd.arg("--proxy").arg(p);
                        } else {
                            cmd.arg("--noproxy").arg("*");
                        }
                        for (k, v) in headers {
                            cmd.arg("-H").arg(format!("{k}: {v}"));
                        }
                        cmd.arg("-r")
                            .arg(format!("{}-{}", start_i + cur, end_i))
                            .arg("-o").arg(&seg_tmp)
                            .arg("-w").arg("%{http_code}")
                            .arg(url)
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null());
                        let mut child = match cmd.spawn() {
                            Ok(c) => c,
                            Err(e) => {
                                consecutive_fails += 1;
                                if consecutive_fails >= 4 {
                                    local_abort_ref.store(true, Ordering::SeqCst);
                                    return Err(ChunkFail::Failed(format!("启动下载器失败：{e}")));
                                }
                                continue;
                            }
                        };
                        let exited = loop {
                            if is_stop() {
                                let _ = child.kill();
                                let _ = child.wait();
                                break None;
                            }
                            match child.try_wait() {
                                Ok(Some(status)) => break Some(status),
                                Ok(None) => {
                                    std::thread::sleep(Duration::from_millis(110));
                                }
                                Err(e) => {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    consecutive_fails += 1;
                                    if consecutive_fails >= 4 {
                                        local_abort_ref.store(true, Ordering::SeqCst);
                                        return Err(ChunkFail::Failed(format!("下载进程异常：{e}")));
                                    }
                                    break None;
                                }
                            }
                        };
                        let Some(status) = exited else {
                            let _ = child_http_code(&mut child);
                            let _ = fs::remove_file(&seg_tmp);
                            if stop_ext() {
                                return Err(ChunkFail::Cancelled);
                            }
                            if is_stop() {
                                if unsupported_ref.load(Ordering::SeqCst) {
                                    return Err(ChunkFail::RangeUnsupported);
                                }
                                return Err(ChunkFail::Failed("分段下载已中止".into()));
                            }
                            continue;
                        };
                        let code = child_http_code(&mut child);
                        if is_stop() {
                            let _ = fs::remove_file(&seg_tmp);
                            if stop_ext() {
                                return Err(ChunkFail::Cancelled);
                            }
                            return Err(ChunkFail::Failed("分段下载已中止".into()));
                        }
                        let seg_len = fs::metadata(&seg_tmp).map(|m| m.len()).unwrap_or(0);
                        if status.success() && code == "206" {
                            if seg_len == 0 || cur.saturating_add(seg_len) > len_i {
                                let _ = fs::remove_file(&seg_tmp);
                                let _ = fs::remove_file(seg_path);
                                seg_counter.store(0, Ordering::Relaxed);
                                consecutive_fails += 1;
                                if consecutive_fails >= 4 {
                                    local_abort_ref.store(true, Ordering::SeqCst);
                                    return Err(ChunkFail::Failed("分段数据长度异常，已重置分段".into()));
                                }
                                continue;
                            }
                            let appended = append_chunk_file(&seg_tmp, seg_path, len_i - cur)
                                .map_err(ChunkFail::Failed)?;
                            let _ = fs::remove_file(&seg_tmp);
                            let new_len = fs::metadata(seg_path).map(|m| m.len()).unwrap_or(0).min(len_i);
                            seg_counter.store(new_len, Ordering::Relaxed);
                            if appended == 0 {
                                consecutive_fails += 1;
                                if consecutive_fails >= 4 {
                                    local_abort_ref.store(true, Ordering::SeqCst);
                                    return Err(ChunkFail::Failed("分段追加无进展".into()));
                                }
                            } else {
                                consecutive_fails = 0;
                            }
                            continue;
                        }
                        if code == "200" {
                            if cur == 0 && seg_len == len_i {
                                let _ = fs::remove_file(seg_path);
                                if fs::rename(&seg_tmp, seg_path).is_err() {
                                    let _ = fs::copy(&seg_tmp, seg_path);
                                    let _ = fs::remove_file(&seg_tmp);
                                }
                                seg_counter.store(len_i, Ordering::Relaxed);
                                continue;
                            }
                            if seg_len == size && size != len_i {
                                // 明确忽略 Range 返回整文件全量流：标记该源分段不可用，交给外层回退单流。
                                let _ = fs::remove_file(&seg_tmp);
                                unsupported_ref.store(true, Ordering::SeqCst);
                                local_abort_ref.store(true, Ordering::SeqCst);
                                return Err(ChunkFail::RangeUnsupported);
                            }
                            let _ = fs::remove_file(&seg_tmp);
                            consecutive_fails += 1;
                            if consecutive_fails >= 4 {
                                local_abort_ref.store(true, Ordering::SeqCst);
                                return Err(ChunkFail::Failed(format!("分段 Range 请求返回 HTTP 200 且长度不符（{seg_len}）")));
                            }
                            continue;
                        }

                        let _ = fs::remove_file(&seg_tmp);
                        if code == "416" {
                            if cur > 0 {
                                // 本地断点越界：清掉该段重来一次。
                                let _ = fs::remove_file(seg_path);
                                seg_counter.store(0, Ordering::Relaxed);
                            }
                            consecutive_fails += 1;
                            if consecutive_fails >= 4 || cur == 0 {
                                local_abort_ref.store(true, Ordering::SeqCst);
                                return Err(ChunkFail::Failed("分段请求返回 HTTP 416".into()));
                            }
                            continue;
                        }
                        consecutive_fails += 1;
                        if consecutive_fails >= 4 {
                            local_abort_ref.store(true, Ordering::SeqCst);
                            return Err(ChunkFail::Failed(format!(
                                "分段 Range 下载失败（curl 退出码 {}，HTTP {}）",
                                status.code().unwrap_or(-1),
                                code
                            )));
                        }
                    }
                })();
                if let Ok(mut g) = slot.lock() {
                    *g = Some(res);
                }
            });
        }

        let mut last_reported = u64::MAX;
        while remaining.load(Ordering::SeqCst) > 0 {
            let done_sum: u64 = seg_done.iter().map(|a| a.load(Ordering::Relaxed)).sum();
            if done_sum != last_reported {
                report(done_sum.min(size));
                last_reported = done_sum;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        report(size.min(seg_done.iter().map(|a| a.load(Ordering::Relaxed)).sum::<u64>()));
    });

    if stop() {
        return Err(ChunkFail::Cancelled);
    }
    let mut results = Vec::with_capacity(n);
    for slot in &slots {
        results.push(slot.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
    for r in &results {
        if matches!(r, Some(Err(ChunkFail::RangeUnsupported))) {
            return Err(ChunkFail::RangeUnsupported);
        }
    }
    for r in results {
        match r {
            Some(Ok(())) => {}
            Some(Err(ChunkFail::Cancelled)) => return Err(ChunkFail::Cancelled),
            Some(Err(ChunkFail::Failed(msg))) => return Err(ChunkFail::Failed(msg)),
            Some(Err(ChunkFail::RangeUnsupported)) => return Err(ChunkFail::RangeUnsupported),
            None => return Err(ChunkFail::Failed("分段线程异常退出".into())),
        }
    }
    for i in 0..n {
        let (s, e) = ranges[i];
        let len_i = e - s + 1;
        let got = fs::metadata(&seg_paths[i]).map(|m| m.len()).unwrap_or(0);
        if got != len_i {
            return Err(ChunkFail::Failed(format!("分段 {i} 长度不完整（{got}/{len_i}）")));
        }
    }

    // 按顺序流式拼接（io::copy + sync_all）到临时文件后原子替换 dest。
    let dest_name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "bundle.zip".to_string());
    let asm_tmp = dest.with_file_name(format!("{dest_name}.assembling"));
    let _ = fs::remove_file(&asm_tmp);
    let assemble_res = (|| -> Result<(), String> {
        let mut out = fs::File::create(&asm_tmp).map_err(|e| format!("创建合并临时文件失败：{e}"))?;
        let mut total = 0u64;
        for p in &seg_paths {
            let mut input = fs::File::open(p).map_err(|e| format!("打开分段文件失败：{e}"))?;
            let copied = std::io::copy(&mut input, &mut out).map_err(|e| format!("流式拼接分段失败：{e}"))?;
            total += copied;
        }
        if total != size {
            return Err(format!("合并后字节数不符（期望 {size}，实际 {total}）"));
        }
        out.sync_all().map_err(|e| format!("同步合并文件失败：{e}"))?;
        drop(out);
        if dest.exists() {
            let _ = fs::remove_file(dest);
        }
        fs::rename(&asm_tmp, dest).map_err(|e| format!("保存合并文件失败：{e}"))
    })();
    match assemble_res {
        Ok(()) => {
            report(size);
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&asm_tmp);
            Err(ChunkFail::Failed(e))
        }
    }
}

/// 满足压缩 zip 快路径条件时返回 zip 资产名 `<exe_stem>-portable-<version>.zip`，否则 None。
fn zip_bundle_name(manifest: &UpdateManifest) -> Option<String> {
    if manifest.files.is_empty() {
        return None;
    }
    let mut total = 0u64;
    let mut best_exe: Option<(&str, u64)> = None;
    for f in &manifest.files {
        if f.path.is_empty() || f.path.contains('/') || f.path.contains('\\') {
            return None;
        }
        total = total.saturating_add(f.size);
        if f.path.to_ascii_lowercase().ends_with(".exe") {
            let better = match best_exe {
                None => true,
                Some((name, sz)) => {
                    let new_main = f.path.eq_ignore_ascii_case("itm-workben.exe");
                    let cur_main = name.eq_ignore_ascii_case("itm-workben.exe");
                    (new_main && !cur_main) || (new_main == cur_main && f.size > sz)
                }
            };
            if better {
                best_exe = Some((f.path.as_str(), f.size));
            }
        }
    }
    if total < 4 * 1024 * 1024 {
        return None;
    }
    let (exe_name, _) = best_exe?;
    let stem = exe_name.strip_suffix(".exe").or_else(|| exe_name.strip_suffix(".EXE")).unwrap_or(exe_name);
    if stem.is_empty() {
        return None;
    }
    Some(format!("{stem}-portable-{}.zip", manifest.version))
}

/// 安全解压 zip：只按 `manifest.files` 声明路径提取，先落 `dest_dir/.unzip-tmp` 逐个核对大小与 SHA-256，
/// 全部通过后再原子移入 `dest_dir`——忽略 zip 内 `使用说明.txt` 等额外文件，`../evil.txt` 永不落盘，
/// 坏包绝不覆盖已下好的散文件。
fn extract_zip_bundle(zip_path: &Path, manifest: &UpdateManifest, dest_dir: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let file = fs::File::open(zip_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("读取压缩包目录失败：{e}"))?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("创建解压目录失败：{e}"))?;
    let tmp_root = dest_dir.join(".unzip-tmp");
    let _ = fs::remove_dir_all(&tmp_root);
    fs::create_dir_all(&tmp_root).map_err(|e| format!("创建解压临时目录失败：{e}"))?;

    let result = (|| -> Result<(), String> {
        for item in &manifest.files {
            check_safe_path(&item.path)?;
            let out_tmp = tmp_root.join(&item.path);
            {
                let entry = archive
                    .by_name(&item.path)
                    .map_err(|e| format!("压缩包内缺少清单文件 {}：{e}", item.path))?;
                if entry.is_dir() {
                    return Err(format!("压缩包条目是目录而非文件：{}", item.path));
                }
                if entry.size() != item.size {
                    return Err(format!(
                        "压缩包内文件大小不符：{}（期望 {}，实际 {}）",
                        item.path,
                        item.size,
                        entry.size()
                    ));
                }
                if let Some(parent) = out_tmp.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("创建解压子目录失败：{e}"))?;
                }
                let mut out = fs::File::create(&out_tmp).map_err(|e| format!("创建解压文件失败：{e}"))?;
                let mut hasher = Sha256::new();
                let mut written = 0u64;
                let mut buf = [0u8; 64 * 1024];
                {
                    let mut reader = entry.take(item.size.saturating_add(1));
                    loop {
                        let n = reader.read(&mut buf).map_err(|e| format!("解压读取失败：{e}"))?;
                        if n == 0 {
                            break;
                        }
                        written += n as u64;
                        if written > item.size {
                            return Err(format!("压缩包内文件超出声明大小：{}", item.path));
                        }
                        hasher.update(&buf[..n]);
                        out.write_all(&buf[..n]).map_err(|e| format!("写入解压文件失败：{e}"))?;
                    }
                }
                out.sync_all().map_err(|e| format!("同步解压文件失败：{e}"))?;
                drop(out);
                let digest: [u8; 32] = hasher.finalize().into();
                if written != item.size || digest != item.sha256 {
                    let _ = fs::remove_file(&out_tmp);
                    return Err(format!("压缩包内文件内容哈希不符：{}", item.path));
                }
            }
        }
        // 全部核对通过后才覆盖进 dest_dir。
        for item in &manifest.files {
            let src = tmp_root.join(&item.path);
            let dst = dest_dir.join(&item.path);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目标子目录失败：{e}"))?;
            }
            if dst.exists() {
                fs::remove_file(&dst).map_err(|e| format!("替换旧文件失败 {}：{e}", item.path))?;
            }
            fs::rename(&src, &dst).map_err(|e| format!("移入解压文件失败 {}：{e}", item.path))?;
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp_root);
    result
}

fn staged_part_path(stage_dir: &Path, rel_path: &str) -> PathBuf {
    stage_dir.join(format!("{}.part", rel_path.replace(['/', '\\'], "_")))
}

fn collect_loose_reuse(
    stage_dir: &Path,
    manifest: &UpdateManifest,
) -> Result<(u64, Vec<UpdateFile>), String> {
    let mut done_bytes = 0u64;
    let mut todo = Vec::new();
    for file in &manifest.files {
        check_safe_path(&file.path)?;
        let target = stage_dir.join(&file.path);
        let mut reused = false;
        if target.is_file() {
            if let Ok(meta) = fs::metadata(&target) {
                if meta.len() == file.size {
                    if let Ok(actual) = sha256_file(&target) {
                        reused = actual == file.sha256;
                    }
                }
            }
        }
        if reused {
            done_bytes = done_bytes.saturating_add(file.size);
        } else {
            todo.push(file.clone());
        }
    }
    Ok((done_bytes, todo))
}

/// 写清单与签名 → `load_package` 权威总校验 → 清理暂存目录内所有下载临时文件 → 原子改名为 `final_dir`。
fn commit_stage_dir(
    stage_dir: &Path,
    final_dir: &Path,
    manifest: &UpdateManifest,
    manifest_bytes: &[u8],
    sig: &[u8; 64],
    public: &[u8; 32],
) -> Result<(), String> {
    write_atomic(&stage_dir.join(MANIFEST_FILE), manifest_bytes)?;
    write_atomic(
        &stage_dir.join(SIGNATURE_FILE),
        format!("{}\n", encode_signature(sig)).as_bytes(),
    )?;
    load_package(stage_dir, public)?;

    let _ = fs::remove_dir_all(stage_dir.join(".bundle"));
    let _ = fs::remove_dir_all(stage_dir.join(".unzip-tmp"));
    let declared: std::collections::HashSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    if let Ok(entries) = fs::read_dir(stage_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".part") && !declared.contains(name.as_str()) {
                let _ = fs::remove_file(&path);
            }
        }
    }
    if final_dir.exists() {
        fs::remove_dir_all(final_dir).map_err(|e| format!("清理旧下载目录失败：{e}"))?;
    }
    fs::rename(stage_dir, final_dir).map_err(|e| format!("保存更新包目录失败：{e}"))
}

/// 回环测试源分支：保持原有语义与请求次数完全不变——串行 ureq `download_file_ureq` 写 `.part`，
/// 跳过已验签文件，下完写原始 `manifest.txt` 与 `manifest.sig` 后 `load_package` 再原子改名 `online-<ver>`。
fn download_loopback_files(
    stage_dir: &Path,
    final_dir: &Path,
    src: &PlannedSource,
    manifest: &UpdateManifest,
    manifest_bytes: &[u8],
    sig: &[u8; 64],
    public: &[u8; 32],
    cancel: &Arc<AtomicBool>,
    progress: &(dyn Fn(&str, u8, Option<String>) + Sync),
) -> Result<(), String> {
    let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    let (mut done_bytes, todo) = collect_loose_reuse(stage_dir, manifest)?;
    for file in &manifest.files {
        if !todo.iter().any(|t| t.path == file.path) {
            progress(
                &format!("已就绪 {} / {}", fmt_bytes(done_bytes.min(total_bytes)), fmt_bytes(total_bytes)),
                14,
                Some(format!("↷ {} 已下载且校验通过，直接复用", file.path)),
            );
        }
    }
    let ureq_src = UpdateSource {
        label: src.label.clone(),
        url: src.url.clone(),
        proxy: src.proxy.clone(),
    };
    let shared: std::sync::Mutex<(u64, u8)> = std::sync::Mutex::new((done_bytes, 12));
    let is_stop = || cancel.load(Ordering::SeqCst);

    for file in &todo {
        if is_stop() {
            return Err("更新下载已取消".into());
        }
        let target = stage_dir.join(&file.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建下载子目录失败：{e}"))?;
        }
        let part = staged_part_path(stage_dir, &file.path);
        let _ = fs::remove_file(&part);
        let mut last_phase_ms = Instant::now() - Duration::from_secs(2);
        let mut last_bytes = 0u64;
        let mut last_tick = Instant::now();
        let mut on_part_bytes = |cur: u64| {
            let now = Instant::now();
            if now.saturating_duration_since(last_phase_ms) < Duration::from_millis(300) && cur < file.size {
                return;
            }
            let dt = now.saturating_duration_since(last_tick).as_secs_f64().max(0.05);
            let rate = if cur >= last_bytes && now > last_tick { (cur - last_bytes) as f64 / dt } else { 0.0 };
            last_bytes = cur;
            last_tick = now;
            last_phase_ms = now;
            let speed_txt = if rate > 1024.0 { format!(" · {}", fmt_bytes(rate as u64) + "/s") } else { String::new() };
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            let overall = (g.0 + cur).min(total_bytes);
            let mut pct = if total_bytes > 0 { (10 + overall * 78 / total_bytes.max(1)) as u8 } else { 80 };
            pct = pct.clamp(14, 85).max(g.1.min(85));
            g.1 = g.1.max(pct);
            let pct_out = g.1;
            drop(g);
            progress(
                &format!("正在下载 {}（{} / {}{}）", file.path, fmt_bytes(cur), fmt_bytes(file.size), speed_txt),
                pct_out,
                None,
            );
        };

        download_file_ureq(&ureq_src, &file.path, &part, file.size, &is_stop, &mut on_part_bytes).map_err(|e| {
            let _ = fs::remove_file(&part);
            if is_stop() || e.contains("已取消") { "更新下载已取消".to_string() } else { e }
        })?;
        if is_stop() {
            let _ = fs::remove_file(&part);
            return Err("更新下载已取消".into());
        }
        let got_len = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if got_len != file.size {
            let _ = fs::remove_file(&part);
            return Err(format!("文件大小不符：{}（期望 {}，实际 {got_len}）", file.path, file.size));
        }
        match sha256_file(&part) {
            Ok(actual) if actual == file.sha256 => {}
            Ok(_) => {
                let _ = fs::remove_file(&part);
                return Err(format!("文件内容哈希不符：{}", file.path));
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
        }
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        fs::rename(&part, &target).map_err(|e| format!("保存文件失败：{e}"))?;
        done_bytes = done_bytes.saturating_add(file.size);
        {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = done_bytes;
        }
        let pct = if total_bytes > 0 { (10 + (done_bytes * 78 / total_bytes.max(1))) as u8 } else { 80 };
        progress(
            &format!("已下载 {}", file.path),
            pct.clamp(14, 85),
            Some(format!("✓ {} 下载完成并校验通过", file.path)),
        );
    }
    commit_stage_dir(stage_dir, final_dir, manifest, manifest_bytes, sig, public)
}

/// 非回环 zip 快路径：按 `plan_sources` 顺序逐个源尝试便携 zip；任一源完整下载、解压并权威校验通过
/// 即写入 `final_dir` 并返回 `Ok(true)`；所有源 zip 均失败返回 `Ok(false)`（交由散文件回退）。
fn try_zip_bundle_sources(
    curl: &Path,
    zip_name: &str,
    sources: &[PlannedSource],
    manifest: &UpdateManifest,
    manifest_bytes: &[u8],
    sig: &[u8; 64],
    public: &[u8; 32],
    stage_dir: &Path,
    final_dir: &Path,
    meta_cache: &Arc<SourceMetaCache>,
    cancel: &Arc<AtomicBool>,
    emit_dl: &(dyn Fn(u64, String) + Sync),
) -> Result<bool, String> {
    let bundle_dir = stage_dir.join(".bundle");
    let bundle_zip = bundle_dir.join("bundle.zip");
    let chunks_dir = bundle_dir.join("chunks");
    let size_marker = bundle_dir.join("chunks.size");
    fs::create_dir_all(&bundle_dir).map_err(|e| format!("创建压缩包暂存目录失败：{e}"))?;

    for src in sources {
        if cancel.load(Ordering::SeqCst) {
            return Err("更新下载已取消".into());
        }
        let (url, headers, known_size) = match resolve_asset_url(src, zip_name, meta_cache, cancel, Some(manifest.version.as_str())) {
            Ok(v) => v,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("更新下载已取消".into());
                }
                let _ = e;
                continue;
            }
        };
        emit_dl(
            20,
            format!("正在尝试从{}下载便携压缩包 {}", src.label, zip_name),
        );

        let mut zip_ready = false;
        let can_chunk = src.flavor == SourceFlavor::GitHubApi
            && known_size.map(|s| s >= 4 * 1024 * 1024).unwrap_or(false);
        if can_chunk {
            let sz = known_size.unwrap_or(0);
            let recorded = fs::read_to_string(&size_marker).unwrap_or_default();
            if recorded.trim() != sz.to_string() {
                let _ = fs::remove_dir_all(&chunks_dir);
                fs::create_dir_all(&chunks_dir).map_err(|e| format!("创建分段目录失败：{e}"))?;
                let _ = fs::write(&size_marker, sz.to_string().as_bytes());
            } else {
                let _ = fs::create_dir_all(&chunks_dir);
            }
            let stop_c = || cancel.load(Ordering::SeqCst);
            let label_c = src.label.clone();
            let mut last_p = Instant::now() - Duration::from_secs(1);
            let chunk_res = download_chunked_range(
                curl,
                &url,
                src.proxy.as_deref(),
                &headers,
                sz,
                &chunks_dir,
                &bundle_zip,
                &stop_c,
                |bytes_done: u64| {
                    let now = Instant::now();
                    if bytes_done < sz && now.saturating_duration_since(last_p) < Duration::from_millis(250) {
                        return;
                    }
                    last_p = now;
                    let permille = if sz > 0 { bytes_done.min(sz) * 900 / sz } else { 0 };
                    emit_dl(
                        permille,
                        format!(
                            "{} 分段并发下载便携压缩包（{} / {}）",
                            label_c,
                            fmt_bytes(bytes_done.min(sz)),
                            fmt_bytes(sz)
                        ),
                    );
                },
            );
            match chunk_res {
                Ok(()) => zip_ready = true,
                Err(ChunkFail::Cancelled) if cancel.load(Ordering::SeqCst) => {
                    return Err("更新下载已取消".into());
                }
                Err(ChunkFail::RangeUnsupported) | Err(ChunkFail::Cancelled) | Err(ChunkFail::Failed(_)) => {
                    // 分段不可用或分段失败：保留 c{i} 与已完成散文件，尝试同源单流或下一源。
                }
            }
        }

        if !zip_ready {
            if cancel.load(Ordering::SeqCst) {
                return Err("更新下载已取消".into());
            }
            let can_resume = src.flavor != SourceFlavor::Gitee;
            let is_gitee = src.flavor == SourceFlavor::Gitee;
            let opts = CurlStreamOpts {
                expected_size: known_size,
                can_resume,
                max_time_secs: 180,
                // Gitee foruda 实测约 190 KB/s 且偶有短时波动，128 KiB/s 熔断线过窄易误杀；放宽到 64 KiB/s 持续 10s 判死链。
                speed_limit: 65536,
                speed_time: if is_gitee { 10 } else { 8 },
            };
            let stop_s = || cancel.load(Ordering::SeqCst);
            let denom = known_size.unwrap_or(8 * 1024 * 1024).max(1);
            let label_s = src.label.clone();
            let mut last_p = Instant::now() - Duration::from_secs(1);
            let single_res = curl_download_stream(
                curl,
                &url,
                src.proxy.as_deref(),
                &headers,
                &bundle_zip,
                &opts,
                &stop_s,
                |cur: u64| {
                    let now = Instant::now();
                    if now.saturating_duration_since(last_p) < Duration::from_millis(250) {
                        return;
                    }
                    last_p = now;
                    let permille = cur.saturating_mul(900) / denom;
                    emit_dl(
                        permille.min(900),
                        format!(
                            "{} 单流下载便携压缩包（{}）",
                            label_s,
                            fmt_bytes(cur)
                        ),
                    );
                },
            );
            match single_res {
                Ok(()) => zip_ready = true,
                Err(_) if cancel.load(Ordering::SeqCst) => {
                    return Err("更新下载已取消".into());
                }
                Err(_) => continue,
            }
        }

        if !zip_ready {
            continue;
        }
        emit_dl(920, format!("{} 便携压缩包下载完成，正在安全解压并核对哈希…", src.label));
        match extract_zip_bundle(&bundle_zip, manifest, stage_dir) {
            Ok(()) => match commit_stage_dir(stage_dir, final_dir, manifest, manifest_bytes, sig, public) {
                Ok(()) => {
                    emit_dl(1000, "便携压缩包解压与全量签名校验通过".into());
                    return Ok(true);
                }
                Err(_) => {
                    // 理论上 extract 已核对每个清单文件 SHA-256，这里兜底继续换源/回退散文件。
                    continue;
                }
            },
            Err(_) => {
                // 压缩包或分段内容不可信：清掉 .bundle（含 bundle.zip 与 c{i}），防止坏字节被下次续传复用。
                let _ = fs::remove_dir_all(&bundle_dir);
                let _ = fs::create_dir_all(&bundle_dir);
                continue;
            }
        }
    }
    Ok(false)
}

fn download_one_loose_non_loopback(
    file: &UpdateFile,
    expected_version: &str,
    curl: &Path,
    sources: &[PlannedSource],
    stage_dir: &Path,
    meta_cache: &Arc<SourceMetaCache>,
    cancel: &Arc<AtomicBool>,
    abort_all: &Arc<AtomicBool>,
    on_part: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let target = stage_dir.join(&file.path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载子目录失败：{e}"))?;
    }
    let part = staged_part_path(stage_dir, &file.path);
    let mut last_err = String::from("无可用线路");
    for src in sources {
        if cancel.load(Ordering::SeqCst) {
            return Err("更新下载已取消".into());
        }
        if abort_all.load(Ordering::SeqCst) {
            return Err("其它更新文件下载失败，已停止剩余下载".into());
        }
        let (url, hdrs, _) = match resolve_asset_url(src, &file.path, meta_cache, cancel, Some(expected_version)) {
            Ok(v) => v,
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("更新下载已取消".into());
                }
                last_err = format!("{}：{e}", src.label);
                continue;
            }
        };
        let is_gitee = src.flavor == SourceFlavor::Gitee;
        let opts = CurlStreamOpts {
            expected_size: Some(file.size),
            can_resume: !is_gitee,
            // Gitee 散文件回退（exe 约 15MB）在 64 KiB/s 下最长需约 235s，给 300s 上限配合 10s 低速熔断。
            max_time_secs: if is_gitee { 300 } else { 180 },
            speed_limit: 65536,
            speed_time: if is_gitee { 10 } else { 8 },
        };
        let stop_s = || cancel.load(Ordering::SeqCst) || abort_all.load(Ordering::SeqCst);
        match curl_download_stream(curl, &url, src.proxy.as_deref(), &hdrs, &part, &opts, &stop_s, &mut *on_part) {
            Ok(()) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("更新下载已取消".into());
                }
                let got_len = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                if got_len != file.size {
                    let _ = fs::remove_file(&part);
                    last_err = format!("{}：文件大小不符（期望 {}，实际 {got_len}）", src.label, file.size);
                    continue;
                }
                match sha256_file(&part) {
                    Ok(actual) if actual == file.sha256 => {
                        if target.exists() {
                            let _ = fs::remove_file(&target);
                        }
                        match fs::rename(&part, &target) {
                            Ok(()) => return Ok(()),
                            Err(e) => {
                                last_err = format!("{}：保存文件失败：{e}", src.label);
                                let _ = fs::remove_file(&part);
                            }
                        }
                    }
                    Ok(_) => {
                        // 完整下完但哈希不符：删 part 换源，避免坏字节续传累积。
                        last_err = format!("{}：文件内容哈希不符", src.label);
                        let _ = fs::remove_file(&part);
                    }
                    Err(e) => {
                        last_err = format!("{}：读取文件校验失败：{e}", src.label);
                        let _ = fs::remove_file(&part);
                    }
                }
            }
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    return Err("更新下载已取消".into());
                }
                if abort_all.load(Ordering::SeqCst) {
                    return Err("其它更新文件下载失败，已停止剩余下载".into());
                }
                last_err = format!("{}：{e}", src.label);
            }
        }
    }
    abort_all.store(true, Ordering::SeqCst);
    Err(format!("下载更新文件失败 {}（最后原因：{last_err}）", file.path))
}

/// 散文件回退（非回环）：复用 `stage_dir` 已验签文件，其余最多 3 路并发按源顺序单流可续传 curl 下载。
fn download_loose_files_non_loopback(
    curl: &Path,
    sources: &[PlannedSource],
    stage_dir: &Path,
    manifest: &UpdateManifest,
    total_bytes: u64,
    meta_cache: &Arc<SourceMetaCache>,
    cancel: &Arc<AtomicBool>,
    abort_all: &Arc<AtomicBool>,
    emit_dl: &(dyn Fn(u64, String) + Sync),
) -> Result<(), String> {
    let (done_bytes, todo) = collect_loose_reuse(stage_dir, manifest)?;
    emit_dl(
        done_bytes.saturating_mul(950) / total_bytes.max(1),
        format!("分文件模式：已复用 {} 个已校验文件，待下载 {} 个文件", manifest.files.len() - todo.len(), todo.len()),
    );
    if todo.is_empty() {
        return Ok(());
    }

    let committed = AtomicU64::new(done_bytes);
    let inflight: std::sync::Mutex<std::collections::HashMap<String, u64>> =
        std::sync::Mutex::new(std::collections::HashMap::new());
    let next_idx = AtomicU64::new(0);
    let first_err: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let workers = todo.len().min(3);

    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if cancel.load(Ordering::SeqCst) || abort_all.load(Ordering::SeqCst) {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::SeqCst) as usize;
                if idx >= todo.len() {
                    break;
                }
                let file = &todo[idx];
                let mut last_emit = Instant::now() - Duration::from_secs(1);
                let mut on_part = |cur: u64| {
                    if let Ok(mut map) = inflight.lock() {
                        map.insert(file.path.clone(), cur.min(file.size));
                    }
                    let now = Instant::now();
                    if cur < file.size && now.saturating_duration_since(last_emit) < Duration::from_millis(250) {
                        return;
                    }
                    last_emit = now;
                    let inflight_sum: u64 = inflight
                        .lock()
                        .map(|m| m.values().sum())
                        .unwrap_or(0);
                    let overall = (committed.load(Ordering::Relaxed) + inflight_sum).min(total_bytes);
                    let permille = overall.saturating_mul(1000) / total_bytes.max(1);
                    emit_dl(
                        permille,
                        format!(
                            "正在下载 {}（{} / {}）",
                            file.path,
                            fmt_bytes(cur.min(file.size)),
                            fmt_bytes(file.size)
                        ),
                    );
                };
                match download_one_loose_non_loopback(
                    file, manifest.version.as_str(), curl, sources, stage_dir, meta_cache, cancel, abort_all, &mut on_part,
                ) {
                    Ok(()) => {
                        if let Ok(mut map) = inflight.lock() {
                            map.remove(&file.path);
                        }
                        committed.fetch_add(file.size, Ordering::SeqCst);
                        let now_done = committed.load(Ordering::Relaxed).min(total_bytes);
                        emit_dl(
                            now_done.saturating_mul(1000) / total_bytes.max(1),
                            format!("✓ {} 已下载并校验通过（累计 {} / {}）", file.path, fmt_bytes(now_done), fmt_bytes(total_bytes)),
                        );
                    }
                    Err(e) => {
                        if let Ok(mut g) = first_err.lock() {
                            if g.is_none() && !e.starts_with("其它更新文件下载失败") {
                                *g = Some(e);
                            }
                        }
                        abort_all.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            });
        }
    });

    if cancel.load(Ordering::SeqCst) {
        return Err("更新下载已取消".into());
    }
    if let Some(err) = first_err.into_inner().unwrap_or(None) {
        return Err(err);
    }
    Ok(())
}

fn run_download_inner(
    root: &Path,
    base_url: &str,
    public: &[u8; 32],
    current_version: &str,
    sources: &[PlannedSource],
    meta_cache: &Arc<SourceMetaCache>,
    cancel: &Arc<AtomicBool>,
    progress: &(dyn Fn(&str, u8, Option<String>) + Sync),
) -> Result<Option<DownloadedUpdate>, String> {
    if sources.is_empty() {
        return Err("没有可用的更新源".into());
    }
    progress("正在查询线上版本", 4, Some("正在连接 GitHub 官方 API 等更新源，自动选择最快可达线路…".into()));
    let (primary_idx, fetched) = fetch_manifest_race_plan(sources, public, meta_cache, cancel)?;
    if cancel.load(Ordering::SeqCst) {
        return Err("更新下载已取消".into());
    }
    let manifest = fetched.manifest;
    let sig = fetched.signature;
    let manifest_bytes = fetched.manifest_bytes;
    let primary_label = sources.get(primary_idx).map(|s| s.label.as_str()).unwrap_or("更新源");
    progress(
        "已获取线上版本",
        10,
        Some(format!("当前 v{current_version}，线上 v{}（最快线路：{primary_label}）", manifest.version)),
    );
    if !version_newer(&manifest.version, current_version) {
        progress("已是最新版本", 100, Some(format!("✓ 当前已是最新版本 v{current_version}")));
        return Ok(None);
    }

    let updates_dir = updates_root(root);
    fs::create_dir_all(&updates_dir).map_err(|e| format!("创建 updates 目录失败：{e}"))?;
    // 清理旧 `.download-*` 残目录，并把非本次版本的 `.partial-*` 清掉（同版本 `.partial` 保留供跨重启续传）。
    if let Ok(entries) = fs::read_dir(&updates_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !e.path().is_dir() {
                continue;
            }
            let stale_partial = name
                .strip_prefix(".partial-")
                .map(|v| v != manifest.version.as_str())
                .unwrap_or(false);
            if name.starts_with(".download-") || stale_partial {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    let final_dir = updates_dir.join(format!("{ONLINE_DIR_PREFIX}{}", manifest.version));

    // 整包缓存命中：本地已有该版本完整包且验签/哈希全通过则零文件下载直接复用。
    if final_dir.is_dir() {
        if let Ok(m) = load_package(&final_dir, public) {
            if m.version == manifest.version {
                progress(
                    "更新包已就绪",
                    88,
                    Some(format!("✓ 本地已有 v{} 完整更新包且校验通过，跳过下载直接安装", manifest.version)),
                );
                return Ok(Some(DownloadedUpdate {
                    version: manifest.version,
                    pkg_dir: final_dir,
                }));
            }
        }
    }

    let stage_dir = updates_dir.join(format!(".partial-{}", manifest.version));
    fs::create_dir_all(&stage_dir).map_err(|e| format!("创建下载暂存目录失败：{e}"))?;

    let is_loopback_source = loopback_host(base_url) && sources.iter().all(|s| s.is_loopback());
    if is_loopback_source {
        download_loopback_files(
            &stage_dir, &final_dir, &sources[0], &manifest, &manifest_bytes, &sig, public, cancel, progress,
        )?;
        if cancel.load(Ordering::SeqCst) {
            return Err("更新下载已取消".into());
        }
        progress(
            "下载完成",
            88,
            Some(format!("✓ 新版本 v{} 已下载并全部校验通过", manifest.version)),
        );
        return Ok(Some(DownloadedUpdate {
            version: manifest.version,
            pkg_dir: final_dir,
        }));
    }

    let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    let last_dl_pct = std::sync::Mutex::new(10u8);
    let emit_dl = |permille: u64, detail: String| {
        let target = (10 + permille.min(1000) * 75 / 1000) as u8;
        let pct = {
            let mut g = last_dl_pct.lock().unwrap_or_else(|e| e.into_inner());
            if target > *g {
                *g = target;
            }
            *g
        };
        progress("正在下载更新包", pct, Some(detail));
    };

    let curl = find_system_curl().ok_or_else(|| "未找到系统下载器 curl.exe".to_string())?;

    if let Some(zip_name) = zip_bundle_name(&manifest) {
        if try_zip_bundle_sources(
            &curl, &zip_name, sources, &manifest, &manifest_bytes, &sig, public,
            &stage_dir, &final_dir, meta_cache, cancel, &emit_dl,
        )? {
            if cancel.load(Ordering::SeqCst) {
                return Err("更新下载已取消".into());
            }
            progress(
                "下载完成",
                88,
                Some(format!("✓ 新版本 v{} 已下载并全部校验通过", manifest.version)),
            );
            return Ok(Some(DownloadedUpdate {
                version: manifest.version,
                pkg_dir: final_dir,
            }));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err("更新下载已取消".into());
        }
        emit_dl(0, "便携压缩包通道未成功，自动切换为分文件续传下载（不影响更新）…".into());
    }

    let abort_all = Arc::new(AtomicBool::new(false));
    download_loose_files_non_loopback(
        &curl, sources, &stage_dir, &manifest, total_bytes, meta_cache, cancel, &abort_all, &emit_dl,
    )?;
    if cancel.load(Ordering::SeqCst) {
        return Err("更新下载已取消".into());
    }
    commit_stage_dir(&stage_dir, &final_dir, &manifest, &manifest_bytes, &sig, public)?;
    progress(
        "下载完成",
        88,
        Some(format!("✓ 新版本 v{} 已下载并全部校验通过", manifest.version)),
    );
    Ok(Some(DownloadedUpdate {
        version: manifest.version,
        pkg_dir: final_dir,
    }))
}

/// 从 `base_url`（目录 URL）下载 `manifest.txt` 与 `manifest.sig`，验证签名；
/// 若版本比 `current_version` 新，则下载更新包并校验签名/大小/SHA-256，
/// 完整校验通过后放入 `updates/online-<version>/` 供本地安装流程使用。
pub fn download_update(
    root: &Path,
    base_url: &str,
    public: &[u8; 32],
    current_version: &str,
) -> Result<Option<DownloadedUpdate>, String> {
    download_update_with_progress(root, base_url, public, current_version, &mut |_, _, _| {})
}

/// 与 `download_update` 相同，但带进度回调（阶段、百分比 0–100、可选明细）。
pub fn download_update_with_progress<F>(
    root: &Path,
    base_url: &str,
    public: &[u8; 32],
    current_version: &str,
    progress: &mut F,
) -> Result<Option<DownloadedUpdate>, String>
where
    F: FnMut(&str, u8, Option<String>) + Send,
{
    download_update_with_cancel(root, base_url, public, current_version, &|| false, progress)
}

/// 带外部取消检查的完整下载流程：内部统一用 `Arc<AtomicBool>` 桥接外部 `cancelled()`（40ms 轮询），
/// 所有拉取/下载/分段线程都在 `thread::scope` 内汇合退出，不留孤儿线程。
pub fn download_update_with_cancel<F>(
    root: &Path,
    base_url: &str,
    public: &[u8; 32],
    current_version: &str,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &mut F,
) -> Result<Option<DownloadedUpdate>, String>
where
    F: FnMut(&str, u8, Option<String>) + Send,
{
    validate_update_url(base_url)?;
    if cancelled() {
        return Err("更新下载已取消".into());
    }
    let sources = plan_sources(base_url);
    let meta_cache = Arc::new(SourceMetaCache::default());
    let cancel = Arc::new(AtomicBool::new(false));
    let stop_bridge = Arc::new(AtomicBool::new(false));
    let progress_slot = std::sync::Mutex::new(&mut *progress);
    let emit = |phase: &str, pct: u8, detail: Option<String>| {
        if let Ok(mut g) = progress_slot.lock() {
            (*g)(phase, pct, detail);
        }
    };

    let result = std::thread::scope(|s| {
        let cancel_b = cancel.clone();
        let stop_b = stop_bridge.clone();
        s.spawn(move || {
            while !stop_b.load(Ordering::SeqCst) {
                if cancelled() {
                    cancel_b.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        });
        let inner = run_download_inner(
            root, base_url, public, current_version, &sources, &meta_cache, &cancel, &emit,
        );
        stop_bridge.store(true, Ordering::SeqCst);
        inner
    });

    if cancel.load(Ordering::SeqCst) || cancelled() {
        return Err("更新下载已取消".into());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp() -> tempfile::TempDir {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new()
            .prefix("update-")
            .tempdir_in(base)
            .unwrap()
    }

    fn manifest() -> UpdateManifest {
        UpdateManifest::new(
            "1.0.1",
            "stable",
            vec![
                UpdateFile {
                    path: "assets/readme.txt".into(),
                    size: 2,
                    sha256: Sha256::digest(b"ok").into(),
                },
                UpdateFile {
                    path: "itm-workbench.exe".into(),
                    size: 5,
                    sha256: Sha256::digest(b"hello").into(),
                },
            ],
        )
    }

    fn write_plain_manifest_files(dir: &Path, version: &str, id: &StaticIdentity) {
        fs::create_dir_all(dir).unwrap();
        let m = UpdateManifest::new(
            version,
            "stable",
            vec![UpdateFile {
                path: "itm-workben.exe".into(),
                size: 4,
                sha256: Sha256::digest(b"data").into(),
            }],
        );
        let bytes = m.encode();
        let sig = m.sign(id).unwrap();
        fs::write(dir.join(MANIFEST_FILE), &bytes).unwrap();
        fs::write(dir.join(SIGNATURE_FILE), format!("{}\n", encode_signature(&sig))).unwrap();
    }

    fn spawn_delayed_static_server(root: std::path::PathBuf, delay_ms: u64) -> (String, Arc<AtomicBool>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();
        std::thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let root_c = root.clone();
                        let stop_s = stop_c.clone();
                        std::thread::spawn(move || {
                            handle_delayed_conn(stream, root_c, delay_ms, stop_s);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), stop)
    }

    fn handle_delayed_conn(mut stream: std::net::TcpStream, root: std::path::PathBuf, delay_ms: u64, stop: Arc<AtomicBool>) {
        use std::io::{Read, Write};
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            match stream.read(&mut chunk) {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n") {
                        break;
                    }
                    if buf.len() > 16384 { return; }
                }
                _ => return,
            }
        }
        if stop.load(Ordering::SeqCst) { return; }
        std::thread::sleep(Duration::from_millis(delay_ms));
        let head = String::from_utf8_lossy(&buf);
        let first = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        let rel = first.trim_start_matches('/');
        if rel.contains("..") { return; }
        let fp = root.join(rel);
        match fs::read(&fp) {
            Ok(bytes) => {
                let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(&bytes);
            }
            Err(_) => {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
    }

    #[test]
    fn meta_cache_err_is_not_returned_as_cached_hit() {
        let cache = SourceMetaCache::default();
        let src = PlannedSource {
            label: "普通源".into(),
            url: "http://127.0.0.1:9/unused".into(),
            proxy: None,
            flavor: SourceFlavor::Plain,
        };
        let key = meta_cache_key(&src);
        cache.releases.lock().unwrap().insert(key, Err("临时限流 403".to_string()));
        let cancel = Arc::new(AtomicBool::new(false));
        let got = meta_for(&src, &cache, &cancel);
        let got_err = match got {
            Err(e) => e,
            Ok(_) => panic!("期望 Plain 源重算后返回 Err，实际返回了 Ok"),
        };
        assert_eq!(
            got_err,
            "普通目录源无需元数据",
            "命中缓存的临时失败 Err 必须视为未命中并重新计算，不得直接返回陈旧 Err"
        );
    }

    #[test]
    fn race_prefers_primary_and_newer_version_over_faster_stale_alt() {
        let id = StaticIdentity::generate().unwrap();
        let d_main = tmp();
        let d_alt = tmp();
        write_plain_manifest_files(d_main.path(), "1.0.31", &id);
        write_plain_manifest_files(d_alt.path(), "1.0.30", &id);

        let (u_main, stop_main) = spawn_delayed_static_server(d_main.path().to_path_buf(), 350);
        let (u_alt, stop_alt) = spawn_delayed_static_server(d_alt.path().to_path_buf(), 25);
        let sources = vec![
            PlannedSource { label: "GitHub 主源".into(), url: u_main, proxy: None, flavor: SourceFlavor::Plain },
            PlannedSource { label: "Gitee 备源".into(), url: u_alt, proxy: None, flavor: SourceFlavor::Plain },
        ];
        let cache = Arc::new(SourceMetaCache::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let res = fetch_manifest_race_plan(&sources, &id.ed25519_public, &cache, &cancel);
        stop_main.store(true, Ordering::SeqCst);
        stop_alt.store(true, Ordering::SeqCst);
        let (winner_idx, fetched) = res.expect("至少一个源应拉取成功");
        assert_eq!(
            fetched.manifest.version, "1.0.31",
            "备源虽快但停留在旧版 1.0.30 时，不得抢先顶掉主源新版 1.0.31；实际胜者 idx={winner_idx} 版本={}",
            fetched.manifest.version
        );
        assert_eq!(winner_idx, 0, "同窗口内应选优先级更高的主源 GitHub（GitHub 第一、Gitee 第二）");
    }

    #[test]
    fn race_falls_back_to_alt_within_primary_window_when_primary_hangs() {
        let id = StaticIdentity::generate().unwrap();
        let d_alt = tmp();
        write_plain_manifest_files(d_alt.path(), "1.0.30", &id);
        // 主源 accept 后挂起不回数据（模拟网络黑洞）
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let main_addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_main = Arc::new(AtomicBool::new(false));
        let stop_main_c = stop_main.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_main_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => held.push(s),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        let (u_alt, stop_alt) = spawn_delayed_static_server(d_alt.path().to_path_buf(), 30);
        let sources = vec![
            PlannedSource { label: "主源黑洞".into(), url: format!("http://{main_addr}"), proxy: None, flavor: SourceFlavor::Plain },
            PlannedSource { label: "备源可用".into(), url: u_alt, proxy: None, flavor: SourceFlavor::Plain },
        ];
        let cache = Arc::new(SourceMetaCache::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let res = fetch_manifest_race_plan(&sources, &id.ed25519_public, &cache, &cancel);
        let elapsed = t0.elapsed();
        stop_main.store(true, Ordering::SeqCst);
        stop_alt.store(true, Ordering::SeqCst);
        let (_idx, fetched) = res.expect("主源挂起时应在优先窗口后回退到备源");
        assert_eq!(fetched.manifest.version, "1.0.30");
        // 注：主循环在约 2.5s 窗口即选定备源，但 thread::scope 需等黑洞连接的 ureq 读超时（12s）退出才汇合，故总墙钟受底层 socket 超时约束。
        assert!(
            elapsed < Duration::from_secs(15),
            "主源不可用时最终应正常回退到备源而不是报错或卡死，实际耗时 {elapsed:?}"
        );
    }

    #[test]
    fn asset_url_rejects_tag_mismatch_for_download() {
        let cache = SourceMetaCache::default();
        let src = PlannedSource {
            label: "Gitee".into(),
            url: "https://gitee.com/example-owner/example-repo".into(),
            proxy: None,
            flavor: SourceFlavor::Gitee,
        };
        let key = meta_cache_key(&src);
        let meta = SourceMeta { tag: "v1.0.30".into(), assets_by_name: std::collections::HashMap::new() };
        cache.releases.lock().unwrap().insert(key, Ok(Arc::new(meta)));
        let cancel = Arc::new(AtomicBool::new(false));
        let got = resolve_asset_url(&src, "itm-workben.exe", &cache, &cancel, Some("1.0.31"));
        assert!(got.is_err(), "源上 tag 与目标清单版本不一致时必须跳过该源，防止跨版本拉错包；实际 {got:?}");
        let ok = resolve_asset_url(&src, "itm-workben.exe", &cache, &cancel, Some("1.0.30"));
        assert!(ok.is_ok(), "tag v1.0.30 与目标 1.0.30 匹配时应正常放行: {ok:?}");
    }

    #[test]
    fn manifest_roundtrip_and_signature() {
        let id = StaticIdentity::generate().unwrap();
        let manifest = manifest();
        let bytes = manifest.encode();
        let parsed = UpdateManifest::parse(&bytes).unwrap();
        assert_eq!(parsed, manifest);
        let sig = manifest.sign(&id).unwrap();
        assert!(manifest.verify(&sig, &id.ed25519_public).is_ok());
    }

    #[test]
    fn tampered_manifest_or_wrong_key_fails() {
        let id = StaticIdentity::generate().unwrap();
        let other = StaticIdentity::generate().unwrap();
        let manifest = manifest();
        let sig = manifest.sign(&id).unwrap();

        let mut tampered = manifest.clone();
        tampered.version = "9.9.9".into();
        assert!(tampered.verify(&sig, &id.ed25519_public).is_err());
        assert!(manifest.verify(&sig, &other.ed25519_public).is_err());

        let mut bad_sig = sig;
        bad_sig[0] ^= 1;
        assert!(manifest.verify(&bad_sig, &id.ed25519_public).is_err());
    }

    #[test]
    fn files_are_checked() {
        let dir = tmp();
        let root = dir.path().join("pkg");
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("itm-workbench.exe"), b"hello").unwrap();
        fs::write(root.join("assets/readme.txt"), b"ok").unwrap();
        let manifest = manifest();
        assert!(verify_files(&manifest, &root).is_ok());

        fs::write(root.join("assets/readme.txt"), b"no").unwrap();
        assert!(verify_files(&manifest, &root).is_err());

        fs::remove_file(root.join("assets/readme.txt")).unwrap();
        assert!(verify_files(&manifest, &root).is_err());
    }

    #[test]
    fn path_traversal_is_rejected() {
        for bad in ["../outside.exe", "C:/windows/x.exe", "/etc/passwd", "a/../../b"] {
            let line = format!("{MAGIC}\nversion 1.0.1\nchannel stable\nfile 1 {} {}\n", hex(&[0u8; 32]), bad);
            assert!(
                UpdateManifest::parse(line.as_bytes()).is_err(),
                "应拒绝 {bad}"
            );
        }
        // 合法相对路径必须被接受（与上面的穿越/绝对路径拒绝形成对照）。
        let ok = format!(
            "{MAGIC}\nversion 1.0.1\nchannel stable\nfile 1 {} assets/icons/app.ico\n",
            hex(&[0u8; 32])
        );
        let parsed = UpdateManifest::parse(ok.as_bytes()).expect("合法相对路径应可解析");
        assert_eq!(parsed.files[0].path, "assets/icons/app.ico");
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(UpdateManifest::parse(b"garbage").is_err());
        assert!(UpdateManifest::parse(b"ITMUPDATE1\nversion\n").is_err());
    }

    fn make_package(dir: &Path, version: &str, files: &[(&str, &[u8])], seed: &[u8; 32]) -> [u8; 32] {
        let id = StaticIdentity::from_secrets([7u8; 32], *seed).unwrap();
        // 由同一个种子构造签名身份；公钥从身份读取。
        let pkg = dir.join("pkg-src");
        for (path, bytes) in files {
            let p = pkg.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, bytes).unwrap();
        }
        let entries = files
            .iter()
            .map(|(path, bytes)| UpdateFile {
                path: (*path).to_string(),
                size: bytes.len() as u64,
                sha256: Sha256::digest(bytes).into(),
            })
            .collect();
        let manifest = UpdateManifest::new(version, "stable", entries);
        let sig = manifest.sign(&id).unwrap();
        fs::write(pkg.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(pkg.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        id.ed25519_public
    }

    #[test]
    fn install_confirm_and_rollback_cycle() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old-exe").unwrap();
        fs::write(root.join("notes.txt"), b"old-notes").unwrap();
        let seed = [9u8; 32];
        let id = StaticIdentity::from_secrets([7u8; 32], seed).unwrap();
        let public = make_package(
            dir.path(),
            "1.0.1",
            &[
                ("app.exe", b"new-exe"),
                ("notes.txt", b"new-notes"),
                ("assets/new.txt", b"added"),
            ],
            &seed,
        );
        assert_eq!(public, id.ed25519_public);

        let report = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert_eq!(report.version, "1.0.1");
        assert_eq!(report.files, 3);
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe");
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"new-notes");
        assert_eq!(fs::read(root.join("assets/new.txt")).unwrap(), b"added");
        assert_eq!(pending_version(&root), Some("1.0.1".to_string()));

        // 启动新版本后确认健康。
        let msg = startup_check(&root, "1.0.1").unwrap().unwrap();
        assert!(msg.contains("1.0.1"));
        assert_eq!(pending_version(&root), None);
        assert!(!updates_root(&root).join(ROLLBACK_DIR).join(&report.rollback_id).exists());

        // 再装一次，模拟新版本未启动成功时自动回滚。
        let report2 = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert_eq!(pending_version(&root), Some("1.0.1".to_string()));
        let msg = startup_check(&root, "1.0.0").unwrap().unwrap();
        assert!(msg.contains("回滚"));
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe");
        // 回滚恢复的是第二次安装前的文件（上一轮安装结果）。
        assert_eq!(fs::read(root.join("assets/new.txt")).unwrap(), b"added");
        assert_eq!(pending_version(&root), None);
        assert!(!updates_root(&root).join(ROLLBACK_DIR).join(&report2.rollback_id).exists());
    }

    #[test]
    fn tampered_package_is_rejected_without_touching_targets() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old").unwrap();
        let seed = [11u8; 32];
        let public = make_package(dir.path(), "1.0.1", &[("app.exe", b"new")], &seed);
        // 篡改包内文件。
        fs::write(dir.path().join("pkg-src/app.exe"), b"evil").unwrap();
        assert!(install_update(&root, &dir.path().join("pkg-src"), &public).is_err());
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old");
        assert_eq!(pending_version(&root), None);
        // 换错公钥也应拒绝。
        let wrong = [0u8; 32];
        assert!(install_update(&root, &dir.path().join("pkg-src"), &wrong).is_err());
    }

    #[test]
    fn failed_swap_rolls_back_already_installed_files() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("ok.txt"), b"old-ok").unwrap();
        // 用同名文件占用 blocked 路径，使 blocked/foo.txt 无法放置。
        fs::write(root.join("blocked"), b"i am a file").unwrap();
        let seed = [13u8; 32];
        let id = StaticIdentity::from_secrets([7u8; 32], seed).unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("blocked")).unwrap();
        fs::write(pkg.join("ok.txt"), b"new-ok").unwrap();
        fs::write(pkg.join("blocked/foo.txt"), b"new-foo").unwrap();
        let entries = vec![
            UpdateFile {
                path: "ok.txt".into(),
                size: 6,
                sha256: Sha256::digest(b"new-ok").into(),
            },
            UpdateFile {
                path: "blocked/foo.txt".into(),
                size: 7,
                sha256: Sha256::digest(b"new-foo").into(),
            },
        ];
        let manifest = UpdateManifest::new("1.0.2", "stable", entries);
        let sig = manifest.sign(&id).unwrap();
        fs::write(pkg.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(pkg.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        let err = install_update(&root, &pkg, &id.ed25519_public).unwrap_err();
        assert!(err.contains("blocked/foo.txt"), "{err}");
        assert_eq!(fs::read(root.join("ok.txt")).unwrap(), b"old-ok");
        assert_eq!(pending_version(&root), None);
    }

    #[test]
    fn signature_hex_roundtrip() {
        let sig = [0xabu8; 64];
        let text = encode_signature(&sig);
        assert_eq!(parse_signature(&text).unwrap(), sig);
        assert!(parse_signature("zz").is_err());
        // 未验签的下载内容：多字节字符不能 panic。
        assert!(parse_signature(&format!("{}aa", "消".repeat(21))).is_err());
        assert!(parse_signature(&format!("{}g", "a".repeat(127))).is_err());
        assert!(parse_signature(&format!("-1{}", "a".repeat(126))).is_err());
        assert_eq!(parse_signature(&"a".repeat(128)).unwrap(), [0xaa; 64]);
    }

    /// 安装全部完成后只剩 pending.txt，不再有「安装中」标记。
    #[test]
    fn installing_marker_is_removed_after_complete_install() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old").unwrap();
        let seed = [29u8; 32];
        let public = make_package(dir.path(), "1.0.1", &[("app.exe", b"new")], &seed);
        let updates = updates_root(&root);
        assert!(!updates.join(INSTALLING_FILE).exists());
        install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert!(!updates.join(INSTALLING_FILE).exists(), "安装完成要撤掉安装中标记");
        assert_eq!(pending_version(&root).as_deref(), Some("1.0.1"));
        assert!(pending_status(&root).unwrap().unwrap().installed_at_secs > 0);
    }

    /// 模拟「旧 exe 已挪进回滚目录、新文件还没就位」的断电现场。
    /// 启动时必须靠安装中标记把旧文件放回去，且不能误删还没轮到处理的旧文件。
    #[test]
    fn interrupted_install_is_recovered_on_startup() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old-exe").unwrap();
        fs::write(root.join("notes.txt"), b"old-notes").unwrap();
        let updates = updates_root(&root);
        // 手工制造「只处理了第一个文件」的中断现场（不先跑 install，避免覆盖现场）。
        let rollback_id = "1.0.1-test";
        let rb = updates.join(ROLLBACK_DIR).join(rollback_id);
        fs::create_dir_all(rb.join("old")).unwrap();
        fs::create_dir_all(rb.join("new")).unwrap();
        let manifest = UpdateManifest::new(
            "1.0.1",
            "stable",
            vec![
                UpdateFile { path: "app.exe".into(), size: 7, sha256: Sha256::digest(b"new-exe").into() },
                UpdateFile { path: "notes.txt".into(), size: 9, sha256: Sha256::digest(b"new-notes").into() },
                UpdateFile { path: "added.txt".into(), size: 5, sha256: Sha256::digest(b"added").into() },
            ],
        );
        fs::write(rb.join(MANIFEST_FILE), manifest.encode()).unwrap();
        // app.exe：旧文件已挪走（old 里有备份），新文件没就位。
        fs::rename(root.join("app.exe"), rb.join("old/app.exe")).unwrap();
        // notes.txt：还没轮到处理，旧文件仍在原位，old 里没有备份。
        // added.txt：更新新增，已放置，new 里有标记。
        fs::write(root.join("added.txt"), b"added").unwrap();
        fs::write(rb.join("new/added.txt"), b"1").unwrap();
        fs::write(updates.join(INSTALLING_FILE), marker_text("1.0.1", rollback_id)).unwrap();
        let _ = fs::remove_file(updates.join(PENDING_FILE));

        let msg = startup_check(&root, "1.0.0").unwrap().unwrap();
        assert!(msg.contains("未完成"), "{msg}");
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old-exe", "旧 exe 要放回去");
        assert_eq!(fs::read(root.join("notes.txt")).unwrap(), b"old-notes", "未处理的旧文件不能被删");
        assert!(!root.join("added.txt").exists(), "新增文件要清掉");
        assert!(!updates.join(INSTALLING_FILE).exists());
        assert!(pending_version(&root).is_none());
    }

    #[test]
    fn watchdog_only_rolls_back_after_grace() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old").unwrap();
        let seed = [37u8; 32];
        let public = make_package(dir.path(), "1.0.1", &[("app.exe", b"new")], &seed);
        install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert_eq!(watchdog_tick(&root, Duration::from_secs(600)).unwrap(), None);
        let msg = watchdog_tick(&root, Duration::from_secs(0)).unwrap().unwrap();
        assert!(msg.contains("回滚"), "{msg}");
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old");
        assert!(pending_version(&root).is_none());
    }

    #[test]
    fn update_url_requires_https_except_loopback() {
        for ok in [
            "https://example.com/itm/",
            "http://127.0.0.1:8080/updates/",
            "http://localhost/updates/",
            "http://[::1]:9000/updates/",
        ] {
            assert!(validate_update_url(ok).is_ok(), "应允许：{ok}");
        }
        for bad in [
            "http://example.com/itm/",
            "http://192.168.1.10:8080/",
            "ftp://example.com/",
            "file:///C:/updates/",
            "",
        ] {
            assert!(validate_update_url(bad).is_err(), "应拒绝：{bad}");
        }
    }

    #[test]
    fn cleanup_updates_removes_only_known_residue() {
        let dir = tmp();
        let root = dir.path().join("app");
        let updates = updates_root(&root);
        fs::create_dir_all(updates.join(".download-1.9.9-123")).unwrap();
        fs::create_dir_all(updates.join(".stage-1.9.8-456")).unwrap();
        fs::create_dir_all(updates.join("rollback/orphan-1")).unwrap();
        fs::create_dir_all(updates.join("online-1.0.1")).unwrap();
        fs::write(updates.join("pending.tmp"), b"half").unwrap();
        fs::write(updates.join("notes.txt"), b"keep").unwrap();
        // 有效的回滚目录必须保留。
        fs::write(updates.join(PENDING_FILE), "version=1.0.1\nrollback_id=keep-1\n").unwrap();
        fs::create_dir_all(updates.join("rollback/keep-1")).unwrap();
        let removed = cleanup_updates(&root).unwrap();
        assert_eq!(removed, 4, "应清掉两个中间目录、一个孤儿回滚目录和一个 .tmp");
        assert!(!updates.join(".download-1.9.9-123").exists());
        assert!(!updates.join(".stage-1.9.8-456").exists());
        assert!(!updates.join("rollback/orphan-1").exists());
        assert!(!updates.join("pending.tmp").exists());
        assert!(updates.join("rollback/keep-1").is_dir(), "待确认更新的回滚备份不能清");
        assert!(updates.join("online-1.0.1").is_dir(), "未安装的下载包不能清");
        assert!(updates.join("notes.txt").exists());
    }

    fn serve_http_dir(dir: PathBuf, requests: usize) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let body = fs::read(dir.join(&path)).unwrap_or_default();
                let status = if body.is_empty() && !dir.join(&path).is_file() {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn online_download_verifies_and_stages_update() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let seed = [17u8; 32];
        let id = StaticIdentity::from_secrets([3u8; 32], seed).unwrap();
        let web = dir.path().join("web");
        fs::create_dir_all(web.join("assets")).unwrap();
        fs::write(web.join("itm-workbench.exe"), b"new-exe-bytes").unwrap();
        fs::write(web.join("assets/notes.txt"), b"notes").unwrap();
        let manifest = UpdateManifest::new(
            "1.0.1",
            "stable",
            vec![
                UpdateFile {
                    path: "itm-workbench.exe".into(),
                    size: 13,
                    sha256: Sha256::digest(b"new-exe-bytes").into(),
                },
                UpdateFile {
                    path: "assets/notes.txt".into(),
                    size: 5,
                    sha256: Sha256::digest(b"notes").into(),
                },
            ],
        );
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();

        let (url, server) = serve_http_dir(web, 4); // manifest + sig + 2 files
        let result = download_update(&root, &url, &id.ed25519_public, "1.0.0").unwrap();
        server.join().unwrap();
        let downloaded = result.expect("应发现新版本");
        assert_eq!(downloaded.version, "1.0.1");
        assert_eq!(
            fs::read(downloaded.pkg_dir.join("itm-workbench.exe")).unwrap(),
            b"new-exe-bytes"
        );
        assert_eq!(
            fs::read(downloaded.pkg_dir.join("assets/notes.txt")).unwrap(),
            b"notes"
        );
        // 下载目录可被本地安装流程再次完整验签。
        let pkg_manifest = load_package(&downloaded.pkg_dir, &id.ed25519_public).unwrap();
        assert_eq!(pkg_manifest.version, "1.0.1");
    }

    #[test]
    fn online_download_rejects_tampered_file() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let seed = [19u8; 32];
        let id = StaticIdentity::from_secrets([4u8; 32], seed).unwrap();
        let web = dir.path().join("webbad");
        fs::create_dir_all(&web).unwrap();
        fs::write(web.join("app.exe"), b"evil").unwrap();
        let manifest = UpdateManifest::new(
            "1.0.2",
            "stable",
            vec![UpdateFile {
                path: "app.exe".into(),
                size: 4,
                sha256: Sha256::digest(b"good").into(),
            }],
        );
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        let (url, server) = serve_http_dir(web, 3);
        let err = download_update(&root, &url, &id.ed25519_public, "1.0.0").unwrap_err();
        server.join().unwrap();
        assert!(err.contains("哈希不符") || err.contains("大小不符"), "{err}");
        assert!(!updates_root(&root).join("online-1.0.2").exists());
    }

    #[test]
    fn online_download_reports_up_to_date() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let seed = [23u8; 32];
        let id = StaticIdentity::from_secrets([6u8; 32], seed).unwrap();
        let web = dir.path().join("webup");
        fs::create_dir_all(&web).unwrap();
        let manifest = UpdateManifest::new("1.0.0", "stable", vec![]);
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        let (url, server) = serve_http_dir(web, 2);
        let result = download_update(&root, &url, &id.ed25519_public, "1.0.0").unwrap();
        server.join().unwrap();
        assert!(result.is_none());
        assert!(validate_update_url("ftp://x").is_err());
        assert!(validate_update_url("https://example.com/itm/").is_ok());
        assert!(version_newer("1.0.10", "1.0.9"));
        assert!(!version_newer("1.0.0", "1.0.0"));
    }

    #[test]
    fn confirm_update_keeps_rollback_until_called() {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("update-confirm-")
            .tempdir_in(base)
            .unwrap();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old-exe").unwrap();
        let seed = [13u8; 32];
        let id = StaticIdentity::from_secrets([15u8; 32], seed).unwrap();
        let public = make_package(&dir.path(), "1.0.1", &[("app.exe", b"new-exe")], &seed);
        assert_eq!(public, id.ed25519_public);
        let _ = id;
        let report = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert!(pending_info(&root).is_some());
        let rollback_dir = updates_root(&root).join(ROLLBACK_DIR).join(&report.rollback_id);
        assert!(rollback_dir.exists(), "确认前必须保留回滚备份");
        let msg = confirm_update(&root, "1.0.1").unwrap().unwrap();
        assert!(msg.contains("1.0.1"));
        assert!(pending_info(&root).is_none(), "确认后清除待确认标记");
        assert!(!rollback_dir.exists(), "确认后才删除回滚备份");
        // 已确认后看门狗再检查也不会回滚。
        assert_eq!(rollback_pending(&root).unwrap(), None);
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe");
    }

    /// 只读目标文件（旧逻辑先 remove_file 会失败导致 rename 覆盖失败）走旁路 rename 可安全回滚。
    #[test]
    fn rollback_replaces_readonly_target_via_sideline() {
        let dir = tmp();
        let root = dir.path().join("app");
        let rb = dir.path().join("rollback-test");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(rb.join("old")).unwrap();
        fs::write(root.join("app.exe"), b"new-exe").unwrap();
        let mut perms = fs::metadata(root.join("app.exe")).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(root.join("app.exe"), perms).unwrap();

        fs::write(rb.join("old/app.exe"), b"old-exe").unwrap();
        let manifest = UpdateManifest::new(
            "1.0.1",
            "stable",
            vec![UpdateFile {
                path: "app.exe".into(),
                size: 7,
                sha256: Sha256::digest(b"new-exe").into(),
            }],
        );
        fs::write(rb.join(MANIFEST_FILE), manifest.encode()).unwrap();

        restore_from_rollback(&root, &rb).unwrap();
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old-exe");
        assert!(!root.join("app.exe.pre-rollback").exists(), "成功后不应残留旁路文件");
    }

    /// restore_interrupted 同样走安全旁路替换，旧文件备份恢复原位。
    #[test]
    fn restore_interrupted_replaces_existing_target_safely() {
        let dir = tmp();
        let root = dir.path().join("app");
        let rb = dir.path().join("rollback-interrupted");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(rb.join("old")).unwrap();
        fs::create_dir_all(rb.join("new")).unwrap();
        fs::write(root.join("app.exe"), b"half-new-exe").unwrap();
        fs::write(rb.join("old/app.exe"), b"old-exe").unwrap();
        let manifest = UpdateManifest::new(
            "1.0.1",
            "stable",
            vec![UpdateFile {
                path: "app.exe".into(),
                size: 12,
                sha256: Sha256::digest(b"half-new-exe").into(),
            }],
        );
        fs::write(rb.join(MANIFEST_FILE), manifest.encode()).unwrap();
        let n = restore_interrupted(&root, &rb).unwrap();
        assert_eq!(n, 1);
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old-exe");
        assert!(!root.join("app.exe.pre-rollback").exists());
    }

    /// 回滚失败时保留回滚目录与标记、错误带备份路径；解除占用后再次 startup_check 能恢复成功。
    #[cfg(windows)]
    #[test]
    fn rollback_failure_keeps_backup_dir_until_unlocked() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("app.exe"), b"old-exe").unwrap();
        let seed = [41u8; 32];
        let public = make_package(dir.path(), "1.0.1", &[("app.exe", b"new-exe")], &seed);
        let report = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        let updates = updates_root(&root);
        let rb = updates.join(ROLLBACK_DIR).join(&report.rollback_id);
        assert!(rb.is_dir());

        // 对回滚备份文件加「独占不共享读/写/删除」锁，使第一步读取备份 copy 失败（H1 改复制备份后不再移动备份），
        // 验证备份原样保留、标记保留、原目标文件不被破坏，解锁后可重新回滚成功。
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(rb.join("old/app.exe"))
            .unwrap();
        let err = startup_check(&root, "1.0.0").unwrap_err();
        assert!(err.contains("回滚备份保留在"), "{err}");
        assert!(rb.exists(), "回滚失败时备份目录必须保留");
        assert!(rb.join("old/app.exe").is_file(), "失败的备份文件不能被挪丢");
        assert!(updates.join(PENDING_FILE).exists(), "回滚失败时待确认标记必须保留");
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe", "第二步失败应把旁路恢复原目标文件");
        assert!(!root.join("app.exe.pre-rollback").exists(), "恢复后不应残留旁路文件");
        drop(locked);

        let msg = startup_check(&root, "1.0.0").unwrap().unwrap();
        assert!(msg.contains("回滚"), "{msg}");
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old-exe");
        assert!(!rb.exists(), "回滚成功后才清理备份目录");
        assert_eq!(pending_version(&root), None);
    }

    /// H1：第一次回滚 a.dll 成功、b.dll 被锁失败；第二次重试绝不能把已恢复的 a.dll 当新增文件删掉。
    #[cfg(windows)]
    #[test]
    fn rollback_retry_after_partial_failure_is_idempotent() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.dll"), b"old-a").unwrap();
        fs::write(root.join("b.dll"), b"old-b").unwrap();
        let seed = [42u8; 32];
        let public = make_package(dir.path(), "1.0.1", &[("a.dll", b"new-a"), ("b.dll", b"new-b")], &seed);
        let report = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        let updates = updates_root(&root);
        let rb = updates.join(ROLLBACK_DIR).join(&report.rollback_id);
        assert_eq!(fs::read(root.join("a.dll")).unwrap(), b"new-a");
        assert_eq!(fs::read(root.join("b.dll")).unwrap(), b"new-b");

        // 锁 old/b.dll（独占，禁止 copy 读取），使第一次回滚在处理完 a.dll 后于 b.dll 失败
        let lock_b = fs::OpenOptions::new().read(true).share_mode(0).open(rb.join("old/b.dll")).unwrap();
        let first = rollback_pending(&root);
        assert!(first.is_err(), "b.dll 备份被锁时第一次回滚必须报错: {first:?}");
        assert_eq!(fs::read(root.join("a.dll")).unwrap(), b"old-a", "a.dll 第一次已恢复为旧版");
        assert!(rb.join("old/a.dll").is_file(), "H1：a.dll 恢复后备份原件仍须保留（不得 rename 移走）");
        assert!(updates.join(PENDING_FILE).exists(), "失败时待确认标记必须保留");
        drop(lock_b);

        // 第二次重试：必须成功且幂等，a.dll 不被当新增文件删除
        let second = rollback_pending(&root).expect("解锁后二次回滚必须成功");
        assert_eq!(second.as_deref(), Some("1.0.1"));
        assert_eq!(fs::read(root.join("a.dll")).unwrap(), b"old-a", "二次重试绝不能删掉已恢复的 a.dll！");
        assert_eq!(fs::read(root.join("b.dll")).unwrap(), b"old-b");
        assert!(!rb.exists(), "全部恢复成功后才清理备份目录");
        assert_eq!(pending_version(&root), None);
    }

    static ENV_PROXY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn direct_download_ignores_env_proxy_and_dead_proxy_filtered() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let _guard = ENV_PROXY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 1) 假代理端口：一旦收到任何连接就标记命中。
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        proxy_listener.set_nonblocking(true).unwrap();
        let proxy_hit = std::sync::Arc::new(AtomicBool::new(false));
        let hit_clone = proxy_hit.clone();
        let proxy_handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < deadline {
                match proxy_listener.accept() {
                    Ok(_) => { hit_clone.store(true, Ordering::SeqCst); }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });

        // 2) 真实直连回环源（签名清单服务器）。
        let dir = tmp();
        let web = dir.path().join("web");
        fs::create_dir_all(&web).unwrap();
        let id = StaticIdentity::from_secrets([8u8; 32], [18u8; 32]).unwrap();
        let manifest = UpdateManifest::new("1.2.3", "stable", vec![UpdateFile {
            path: "app.exe".into(), size: 3, sha256: Sha256::digest(b"abc").into(),
        }]);
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();
        let (direct_url, direct_srv) = serve_http_dir(web, 2);

        let keys = ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"];
        let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        let proxy_addr = format!("http://127.0.0.1:{proxy_port}");
        unsafe {
            for k in keys { std::env::set_var(k, &proxy_addr); }
        }

        let fetched = fetch_latest_version(&direct_url, &id.ed25519_public);

        // 3) 不可达环境代理（127.0.0.1:1 端口必关闭）不应进入候选源。
        unsafe {
            for k in keys { std::env::set_var(k, "http://127.0.0.1:1"); }
        }
        let sources = candidate_sources("https://github.com/realiven/itm-workben/releases/latest/download");

        unsafe {
            for (k, v) in saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        direct_srv.join().unwrap();
        proxy_handle.join().unwrap();

        assert!(fetched.is_ok(), "直连拉取签名清单应成功: {fetched:?}");
        assert_eq!(fetched.unwrap(), "1.2.3");
        assert!(!proxy_hit.load(Ordering::SeqCst), "直连下载绝不能去连接环境变量里残留的代理端口（根因回归）");
        assert!(
            !sources.iter().any(|s| s.label == "环境代理" && s.proxy.as_deref() == Some("http://127.0.0.1:1")),
            "端口不可达的环境代理必须被预检剔除，不能占坑空等超时: {sources:?}"
        );
        assert!(sources.iter().filter(|s| s.proxy.is_none()).count() >= 5, "直连与镜像源必须保留");
    }

    #[test]
    fn ureq_low_speed_breaker_cuts_trickle_download() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let head = b"HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\nConnection: close\r\n\r\n";
                if stream.write_all(head).is_err() { return; }
                if stream.write_all(&vec![1u8; 65536]).is_err() { return; }
                stream.flush().ok();
                // 模拟慢速滴流：每 100ms 只发 1KB（约 10KB/s，远低于 32KB/s 阈值）
                for _ in 0..200 {
                    if stream.write_all(&[2u8; 1024]).is_err() { break; }
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        let src = UpdateSource { label: "慢速源".into(), url: format!("http://{addr}"), proxy: None };
        let part = tmp().path().join("slow.bin.part");
        let t0 = Instant::now();
        let res = download_file_ureq(&src, "slow.bin", &part, 10_485_760, &|| false, |_| {});
        let elapsed = t0.elapsed();
        server.join().unwrap();
        let err = res.expect_err("慢速滴流必须被低速熔断主动断开");
        assert!(err.contains("速度过慢"), "错误应说明速度过慢: {err}");
        assert!(elapsed >= Duration::from_secs(7) && elapsed < Duration::from_secs(25),
            "应在 8 秒阈值附近及时断开，不应久拖: {elapsed:?}");
        assert!(!part.exists(), "熔断后未完成的 .part 临时文件必须清理");
    }

    #[test]
    fn partial_and_full_package_reuse_across_restart() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let id = StaticIdentity::from_secrets([9u8; 32], [19u8; 32]).unwrap();
        let web = dir.path().join("web");
        fs::create_dir_all(&web).unwrap();
        let bytes_a = vec![b'A'; 4096];
        let bytes_b = vec![b'B'; 8192];
        fs::write(web.join("a.exe"), &bytes_a).unwrap();
        fs::write(web.join("b.dll"), &bytes_b).unwrap();
        let manifest = UpdateManifest::new("9.9.9", "stable", vec![
            UpdateFile { path: "a.exe".into(), size: bytes_a.len() as u64, sha256: Sha256::digest(&bytes_a).into() },
            UpdateFile { path: "b.dll".into(), size: bytes_b.len() as u64, sha256: Sha256::digest(&bytes_b).into() },
        ]);
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();

        // 模拟上次「重开软件前」已下好并校验了 a.exe，放在固定暂存目录 .partial-9.9.9 里。
        let partial = updates_root(&root).join(".partial-9.9.9");
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("a.exe"), &bytes_a).unwrap();

        // 第一次：服务器只准备 3 次响应（manifest + sig + b.dll）；若代码错误地重下 a.exe，
        // 会发出第 4 个连接，server 已退出导致 b.dll 或后续失败，且 server.join 计数校验暴露请求数。
        let (url, srv) = serve_http_dir(web.clone(), 3);
        let out = download_update(&root, &url, &id.ed25519_public, "1.0.0").unwrap().unwrap();
        srv.join().unwrap();
        assert_eq!(out.version, "9.9.9");
        assert_eq!(out.pkg_dir.file_name().unwrap().to_string_lossy(), "online-9.9.9");
        assert_eq!(fs::read(out.pkg_dir.join("a.exe")).unwrap(), bytes_a);
        assert_eq!(fs::read(out.pkg_dir.join("b.dll")).unwrap(), bytes_b);
        assert!(!partial.exists(), "整包原子改名后暂存目录不应残留");

        // 第二次（重开软件再点更新）：online-9.9.9 已完整验签，只应请求 manifest+sig（2 次）核对线上版本，
        // 文件请求 0 次，直接秒过！
        let (url2, srv2) = serve_http_dir(web, 2);
        let out2 = download_update(&root, &url2, &id.ed25519_public, "1.0.0").unwrap().unwrap();
        srv2.join().unwrap();
        assert_eq!(out2.pkg_dir, out.pkg_dir);
    }

    #[test]
    fn ureq_cancel_stops_immediately_and_cleans_part() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let head = b"HTTP/1.1 200 OK\r\nContent-Length: 52428800\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head);
                for _ in 0..500 {
                    if stream.write_all(&[7u8; 65536]).is_err() { break; }
                }
            }
        });
        let src = UpdateSource { label: "测试源".into(), url: format!("http://{addr}"), proxy: None };
        let part = tmp().path().join("cancel.bin.part");
        let count = AtomicUsize::new(0);
        let cancel = || count.fetch_add(1, Ordering::SeqCst) >= 2;
        let t0 = Instant::now();
        let res = download_file_ureq(&src, "cancel.bin", &part, 52_428_800, &cancel, |_| {});
        server.join().unwrap();
        assert!(res.is_err() && res.unwrap_err().contains("已取消"));
        assert!(t0.elapsed() < Duration::from_secs(3), "取消应立即生效");
        assert!(!part.exists(), "取消后临时文件必须删除");
    }

    /// 模拟「下到一半取消 → 重开软件再点更新」：已下好校验通过的文件不重下，未下完的文件重下并完整验签通过。
    #[test]
    fn cancel_midway_then_redownload_reuses_verified_files() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        fn serve_limit(dir: PathBuf, max_conns: usize, big_throttle: bool, stop_flag: Arc<AtomicBool>) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            listener.set_nonblocking(true).unwrap();
            let log = Arc::new(Mutex::new(Vec::<String>::new()));
            let log_c = log.clone();
            let h = std::thread::spawn(move || {
                let mut served = 0usize;
                while served < max_conns && !stop_flag.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    };
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let path = String::from_utf8_lossy(&buf[..n])
                        .lines().next().and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/").trim_start_matches('/').to_string();
                    log_c.lock().unwrap().push(path.clone());
                    served += 1;
                    let body = fs::read(dir.join(&path)).unwrap_or_default();
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    if stream.write_all(head.as_bytes()).is_err() { continue; }
                    if big_throttle && path == "b-big.exe" {
                        for chunk in body.chunks(32768) {
                            if stop_flag.load(Ordering::SeqCst) { break; }
                            if stream.write_all(chunk).is_err() { break; }
                            std::thread::sleep(Duration::from_millis(18));
                        }
                    } else {
                        let _ = stream.write_all(&body);
                    }
                }
            });
            (format!("http://{addr}"), log, h)
        }

        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let id = StaticIdentity::from_secrets([11u8; 32], [21u8; 32]).unwrap();
        let web = dir.path().join("web");
        fs::create_dir_all(&web).unwrap();
        // 伪随机不可压缩字节 4MB，方便清晰看到未下完的大文件。
        let big: Vec<u8> = (0..4_194_304usize).map(|i| ((i.wrapping_mul(2654435761)) >> 13) as u8).collect();
        let small = b"tiny-icon-bytes".to_vec();
        fs::write(web.join("b-big.exe"), &big).unwrap();
        fs::write(web.join("a-small.ico"), &small).unwrap();
        // 顺序 a-small.ico 在前：取消前 a-small.ico 已完整落盘校验。
        let manifest = UpdateManifest::new("9.8.7", "stable", vec![
            UpdateFile { path: "a-small.ico".into(), size: small.len() as u64, sha256: Sha256::digest(&small).into() },
            UpdateFile { path: "b-big.exe".into(), size: big.len() as u64, sha256: Sha256::digest(&big).into() },
        ]);
        let sig = manifest.sign(&id).unwrap();
        fs::write(web.join(MANIFEST_FILE), manifest.encode()).unwrap();
        fs::write(web.join(SIGNATURE_FILE), encode_signature(&sig)).unwrap();

        // 第 1 轮：限速下 b-big.exe，等到小文件 a-small.ico 已完整写入暂存目录后再触发取消。
        // 不用固定 sleep 350ms 猜时序：高负载或多连接探测时简易服务器可能尚未发出小文件，
        // 固定时间会在小文件落盘前过早取消；改为等真实落盘事件（15 秒超时兜底），大文件 4MB 限速仍在传。
        let stop1 = Arc::new(AtomicBool::new(false));
        let (url1, log1, srv1) = serve_limit(web.clone(), 4, true, stop1.clone());
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cf = cancel_flag.clone();
        let partial_small = updates_root(&root).join(".partial-9.8.7").join("a-small.ico");
        let expected_small_len = small.len() as u64;
        let stopper = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < Duration::from_secs(15) {
                if let Ok(meta) = fs::metadata(&partial_small) {
                    if meta.is_file() && meta.len() == expected_small_len {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cf.store(true, Ordering::SeqCst);
        });
        let mut nop = |_: &str, _: u8, _: Option<String>| {};
        let r1 = download_update_with_cancel(&root, &url1, &id.ed25519_public, "1.0.0", &|| cancel_flag.load(Ordering::SeqCst), &mut nop);
        stopper.join().unwrap();
        stop1.store(true, Ordering::SeqCst);
        srv1.join().unwrap();
        println!("第1轮请求列表: {:?}", log1.lock().unwrap());
        let err1 = r1.expect_err("第 1 轮应被用户取消中断");
        assert!(err1.contains("已取消"), "取消错误信息应明确: {err1}");
        assert!(!updates_root(&root).join("online-9.8.7").exists(), "取消后绝不能生成正式 online 目录");
        // a-small.ico 在取消前已完整下好并保留在固定暂存目录中。
        assert_eq!(fs::read(updates_root(&root).join(".partial-9.8.7/a-small.ico")).unwrap(), small);
        assert!(!updates_root(&root).join(".partial-9.8.7/b-big.exe").exists(), "未下完的 b-big.exe 不得作为正式文件残留");

        // 第 2 轮（模拟重开软件再点更新）：不限速正常下载；只请求 manifest+sig+b-big.exe（3 个请求），不重下 a-small.ico。
        let stop2 = Arc::new(AtomicBool::new(false));
        let (url2, log2, srv2) = serve_limit(web, 3, false, stop2.clone());
        let out2 = download_update(&root, &url2, &id.ed25519_public, "1.0.0").unwrap().expect("第 2 轮应下载成功");
        srv2.join().unwrap();
        let paths2 = log2.lock().unwrap().clone();
        assert_eq!(paths2.len(), 3, "第 2 轮只应请求 manifest、sig 和未下完的 b-big.exe，已下好的 a-small.ico 必须复用: {paths2:?}");
        assert!(paths2.contains(&"b-big.exe".to_string()) && !paths2.contains(&"a-small.ico".to_string()), "{paths2:?}");
        assert_eq!(fs::read(out2.pkg_dir.join("a-small.ico")).unwrap(), small);
        assert_eq!(fs::read(out2.pkg_dir.join("b-big.exe")).unwrap(), big);
        assert!(!updates_root(&root).join(".partial-9.8.7").exists(), "成功后暂存目录应原子改名为正式目录");
    }

    #[test]
    fn cancel_during_manifest_fetch_returns_fast_and_closes_socket() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = tmp();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_srv = closed.clone();
        let srv = std::thread::spawn(move || {
            let mut conns = 0;
            while !stop_srv.load(Ordering::SeqCst) && conns < 4 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                conns += 1;
                stream.set_read_timeout(Some(Duration::from_millis(500))).ok();
                stream.set_write_timeout(Some(Duration::from_millis(500))).ok();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).is_err() { continue; }
                let chunk = [b'a'; 64];
                for _ in 0..200 {
                    if stop_srv.load(Ordering::SeqCst) { break; }
                    if stream.write_all(&chunk).is_err() {
                        closed_srv.store(true, Ordering::SeqCst);
                        break;
                    }
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_timer = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            cancel_timer.store(true, Ordering::SeqCst);
        });
        let url = format!("http://127.0.0.1:{port}/");
        let id = StaticIdentity::generate().unwrap();
        let mut progress = |_: &str, _: u8, _: Option<String>| {};
        let t0 = Instant::now();
        let err = download_update_with_cancel(
            root.path(), &url, &id.ed25519_public, "1.0.0",
            &|| cancel.load(Ordering::SeqCst), &mut progress,
        )
        .expect_err("清单拉取阶段取消应立即返回错误");
        let elapsed = t0.elapsed();
        assert!(err.contains("已取消"), "取消错误信息应明确: {err}");
        assert!(elapsed < Duration::from_secs(2), "清单阶段取消应在 2 秒内返回，实际 {elapsed:?}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !closed.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
        stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = srv.join();
        assert!(closed.load(Ordering::SeqCst), "取消后应主动断开下载 TCP 连接");
    }

    fn pseudo_random_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut out = vec![0u8; n];
        for b in &mut out {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x >> 24) as u8;
        }
        out
    }

    fn read_http_head(stream: &mut std::net::TcpStream) -> Option<(String, Option<String>)> {
        // Windows Winsock 下非阻塞 listener 的 accept socket 会继承非阻塞属性：必须先恢复阻塞模式，
        // 否则 read 在后续分段未到达时会立即返回 WouldBlock（且 read_timeout 不生效），把半截请求头误判读完。
        let _ = stream.set_nonblocking(false);
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while buf.len() < 32_768 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) => continue,
                Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let text = String::from_utf8_lossy(&buf);
        // 只把带合法 HTTP 请求行的连接当作真实请求：并行测试的裸 TCP connect/端口复用空连接（0 字节即断开）忽略。
        let first_line = text.lines().next().unwrap_or("");
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        if method.is_empty() || target.is_empty() || parts.next().unwrap_or("").is_empty() {
            return None;
        }
        let path = target.to_string();
        let mut range = None;
        for line in text.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("range") {
                    range = Some(v.trim().to_string());
                }
            }
        }
        Some((path, range))
    }

    fn write_range_response(stream: &mut std::net::TcpStream, body: &[u8], range: Option<&str>) {
        use std::io::Write as _;
        stream.set_write_timeout(Some(Duration::from_secs(15))).ok();
        let mut status = "200 OK";
        let mut extra = String::new();
        let slice: &[u8] = if let Some(spec) = range.and_then(|r| r.strip_prefix("bytes=")) {
            let mut parts = spec.splitn(2, '-');
            let start: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
            let end_opt: Option<u64> = parts
                .next()
                .and_then(|s| if s.is_empty() { None } else { s.parse().ok() });
            if start >= body.len() as u64 {
                let _ = stream.write_all(
                    b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }
            let end = end_opt
                .map(|e| e.min(body.len() as u64 - 1))
                .unwrap_or(body.len() as u64 - 1);
            status = "206 Partial Content";
            extra = format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len());
            &body[start as usize..=end as usize]
        } else {
            body
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{extra}Connection: close\r\n\r\n",
            slice.len()
        );
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let _ = stream.write_all(slice);
        let _ = stream.flush();
    }

    struct TestHttpServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for TestHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn spawn_range_server(body: Vec<u8>) -> (TestHttpServer, Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let reqs: Arc<std::sync::Mutex<Vec<(String, Option<String>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_srv = reqs.clone();
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_srv.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_srv.load(Ordering::SeqCst) {
                            drop(stream);
                            break;
                        }
                        let body_c = body.clone();
                        let reqs_c = reqs_srv.clone();
                        let stop_c = stop_srv.clone();
                        workers.push(std::thread::spawn(move || {
                            let Some((path, range)) = read_http_head(&mut stream) else {
                                return;
                            };
                            reqs_c.lock().unwrap().push((path, range.clone()));
                            if !stop_c.load(Ordering::SeqCst) {
                                write_range_response(&mut stream, &body_c, range.as_deref());
                            }
                        }));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        // 客户端短连接提前 RST 会让 Windows 下一次 accept 返回 ConnectionReset/Aborted，属瞬时事件，服务器须继续受理后续重试。
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        (TestHttpServer { base_url: format!("http://{addr}"), stop, handle: Some(handle) }, reqs)
    }

    #[test]
    fn planned_sources_for_github_puts_api_first_and_loopback_single() {
        // 与修改环境代理变量的测试共用同一把锁，避免并发探测对方布置的假代理监听端口。
        let _guard = ENV_PROXY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let plan = plan_sources("https://github.com/realiven/itm-workben/releases/latest/download");
        assert!(!plan.is_empty());
        assert_eq!(plan[0].flavor, SourceFlavor::GitHubApi, "GitHub 源必须首选官方 API→CDN 通道: {plan:?}");
        assert!(plan[0].proxy.is_none(), "首选 GitHub API 直连源不应默认套代理");

        let lp = plan_sources("http://127.0.0.1:18080/releases");
        assert_eq!(lp.len(), 1, "回环测试源只能规划 1 个源");
        assert_eq!(lp[0].flavor, SourceFlavor::Plain);
        assert!(lp[0].is_loopback());
    }

    #[test]
    fn manifest_format_has_no_unknown_lines_for_old_clients() {
        let m = manifest();
        let enc = m.encode();
        let text = std::str::from_utf8(&enc).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 3 + m.files.len(), "只允许 3 行头 + N 行 file: {lines:?}");
        assert_eq!(lines[0], "ITMUPDATE1");
        assert!(lines[1].starts_with("version "));
        assert!(lines[2].starts_with("channel "));
        for line in &lines[3..] {
            assert!(line.starts_with("file "), "旧版解析器只认 version/channel/file 行: {line}");
            assert_eq!(line.splitn(4, ' ').count(), 4);
        }
        assert_eq!(UpdateManifest::parse(&enc).unwrap(), m);
    }

    #[test]
    fn zip_bundle_name_requires_flat_exe_and_min_size() {
        let big = vec![b'x'; 4 * 1024 * 1024 + 10];
        let flat_manifest = UpdateManifest::new("1.0.26", "stable", vec![
            UpdateFile { path: "itm-workben.exe".into(), size: big.len() as u64, sha256: Sha256::digest(&big).into() },
            UpdateFile { path: "WebView2Loader.dll".into(), size: 100, sha256: [1u8; 32] },
        ]);
        assert_eq!(zip_bundle_name(&flat_manifest).as_deref(), Some("itm-workben-portable-1.0.26.zip"));

        let small_manifest = UpdateManifest::new("1.0.26", "stable", vec![
            UpdateFile { path: "itm-workben.exe".into(), size: 1024, sha256: [1u8; 32] },
        ]);
        assert!(zip_bundle_name(&small_manifest).is_none(), "小于 4MiB 不走 zip 快路径");

        let nested_manifest = UpdateManifest::new("1.0.26", "stable", vec![
            UpdateFile { path: "bin/itm-workben.exe".into(), size: big.len() as u64, sha256: [1u8; 32] },
        ]);
        assert!(zip_bundle_name(&nested_manifest).is_none(), "非平铺文件名不走 zip 快路径");
    }

    #[test]
    fn resumable_download_keeps_part_on_cancel_or_timeout() {
        use std::io::Write as _;
        let data = pseudo_random_bytes(4 * 1024 * 1024, 42);
        let expected_sha: [u8; 32] = Sha256::digest(&data).into();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(AtomicU64::new(0));
        let ranges_seen: Arc<std::sync::Mutex<Vec<Option<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let stop_srv_c = stop_srv.clone();
        let phase_c = phase.clone();
        let ranges_c = ranges_seen.clone();
        let body_srv = data.clone();
        let server_handle = std::thread::spawn(move || {
            while !stop_srv_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_srv_c.load(Ordering::SeqCst) {
                            drop(stream);
                            break;
                        }
                        // 单 accept 线程内联处理：本测试同一时刻最多 1 个客户端请求，不在 accept 循环里 per-conn spawn，
                        // 避免并行压测时 OS 线程创建失败 panic 杀掉监听器导致内核已握手连接被 RST（curl 56/HTTP 000）。
                        stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
                        let Some((_p, range)) = read_http_head(&mut stream) else {
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                            continue;
                        };
                        ranges_c.lock().unwrap().push(range.clone());
                        if phase_c.load(Ordering::SeqCst) == 0 {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body_srv.len()
                            );
                            if stream.write_all(head.as_bytes()).is_err() {
                                continue;
                            }
                            let first = 64 * 1024;
                            if stream.write_all(&body_srv[..first]).is_err() || stream.flush().is_err() {
                                continue;
                            }
                            let mut pos = first;
                            while pos < body_srv.len()
                                && !stop_srv_c.load(Ordering::SeqCst)
                                && phase_c.load(Ordering::SeqCst) == 0
                            {
                                let next = (pos + 16 * 1024).min(body_srv.len());
                                if stream.write_all(&body_srv[pos..next]).is_err() {
                                    break;
                                }
                                let _ = stream.flush();
                                pos = next;
                                std::thread::sleep(Duration::from_millis(25));
                            }
                        } else {
                            write_range_response(&mut stream, &body_srv, range.as_deref());
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        // 客户端短连接提前 RST 会让 Windows 下一次 accept 返回 ConnectionReset/Aborted，属瞬时事件，服务器须继续受理后续重试。
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tmp();
        let part = dir.path().join("resume.bin.part");
        let curl = find_system_curl().expect("本机应有系统 curl");
        let url = format!("http://{addr}/big.bin");

        let stop_client = Arc::new(AtomicBool::new(false));
        let stop_watch = stop_client.clone();
        let part_watch = part.clone();
        let watcher = std::thread::spawn(move || {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(10) {
                let len = fs::metadata(&part_watch).map(|m| m.len()).unwrap_or(0);
                if len >= 64 * 1024 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            stop_watch.store(true, Ordering::SeqCst);
        });
        let stop_c = stop_client.clone();
        let opts1 = CurlStreamOpts {
            expected_size: Some(data.len() as u64),
            can_resume: true,
            max_time_secs: 30,
            speed_limit: 65536,
            speed_time: 8,
        };
        let r1 = curl_download_stream(&curl, &url, None, &[], &part, &opts1, &|| stop_c.load(Ordering::SeqCst), |_| {});
        watcher.join().unwrap();
        assert!(r1.is_err(), "第 1 轮取消应返回 Err");
        assert!(part.is_file(), "取消后 can_resume=true 的 .part 必须保留");
        let part_len = fs::metadata(&part).unwrap().len();
        assert!(part_len >= 64 * 1024 && part_len < data.len() as u64, "断点大小应介于 64KiB 与全长之间: {part_len}");

        phase.store(1, Ordering::SeqCst);
        let opts2 = CurlStreamOpts {
            expected_size: Some(data.len() as u64),
            can_resume: true,
            max_time_secs: 30,
            speed_limit: 65536,
            speed_time: 8,
        };
        let r2 = curl_download_stream(&curl, &url, None, &[], &part, &opts2, &|| false, |_| {});
        assert!(r2.is_ok(), "第 2 轮断点续传应成功: {r2:?}");
        let final_bytes = fs::read(&part).unwrap();
        assert_eq!(final_bytes.len(), data.len());
        assert_eq!(final_bytes, data, "续传后完整字节必须与原始一致（含第 1 轮已下前缀）");
        let final_sha: [u8; 32] = Sha256::digest(&final_bytes).into();
        assert_eq!(final_sha, expected_sha, "续传后 SHA-256 必须一致");

        let seen = ranges_seen.lock().unwrap().clone();
        assert!(seen.len() >= 2, "服务器应收到至少 2 次请求: {seen:?}");
        assert_eq!(seen[0], None, "第 1 轮 part 为空不应发 Range 头");
        let expected_range = format!("bytes={part_len}-");
        assert!(
            seen[1..].iter().any(|r| r.as_deref() == Some(expected_range.as_str())),
            "第 2 轮必须携带 Range: {expected_range}（实际收到 {seen:?}）"
        );

        stop_srv.store(true, Ordering::SeqCst);
        server_handle.join().unwrap();
    }

    #[test]
    fn curl_stream_transient_partial_cut_auto_resumes_with_range() {
        use std::io::Write as _;
        let body = pseudo_random_bytes(2 * 1024 * 1024, 91);
        let cut_at: usize = 256 * 1024;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_c = stop_srv.clone();
        let first_cut_done = Arc::new(AtomicBool::new(false));
        let first_c = first_cut_done.clone();
        let body_c = body.clone();
        let ranges: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ranges_c = ranges.clone();
        let h = std::thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
                        if let Some((_p, range)) = read_http_head(&mut stream) {
                            ranges_c.lock().unwrap().push(range.clone());
                            if !first_c.swap(true, Ordering::SeqCst) && range.is_none() {
                                // 第一刀：声明全长但只写 256KB 就正常关闭 TCP（触发 curl 18 部分文件传输，留下真实断点字节）。
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body_c.len()
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(&body_c[..cut_at]);
                                let _ = stream.flush();
                                let _ = stream.shutdown(std::net::Shutdown::Write);
                            } else {
                                write_range_response(&mut stream, &body_c, range.as_deref());
                                let _ = stream.shutdown(std::net::Shutdown::Write);
                            }
                        } else {
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        // 客户端短连接提前 RST 会让 Windows 下一次 accept 返回 ConnectionReset/Aborted，属瞬时事件，服务器须继续受理后续重试。
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tmp();
        let part = dir.path().join("partial-cut.part");
        let curl = find_system_curl().expect("本机应有系统 curl");
        let url = format!("http://{addr}/file.bin");
        let opts = CurlStreamOpts {
            expected_size: Some(body.len() as u64),
            can_resume: true,
            max_time_secs: 20,
            speed_limit: 32768,
            speed_time: 5,
        };
        let r = curl_download_stream(&curl, &url, None, &[], &part, &opts, &|| false, |_| {});
        stop_srv.store(true, Ordering::SeqCst);
        h.join().unwrap();
        assert!(r.is_ok(), "单次传输中途被切断后，下载器内部应按断点自动重试成功: {r:?}");
        assert_eq!(fs::read(&part).unwrap(), body, "续传后完整字节必须与原始一致");
        let seen = ranges.lock().unwrap().clone();
        assert_eq!(seen.first().cloned().flatten(), None, "首刀不带 Range: {seen:?}");
        assert!(
            seen.iter().any(|r| r.as_deref() == Some(format!("bytes={cut_at}-").as_str())),
            "重试必须从已落盘的 {cut_at} 字节处断点续传（实际 Range 序列: {seen:?}）"
        );
    }


    #[test]
    fn curl_stream_zero_progress_stall_stops_after_bounded_retries() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_c = stop_srv.clone();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_c = count.clone();
        let h = std::thread::spawn(move || {
            while !stop_c.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
                        if read_http_head(&mut stream).is_some() {
                            count_c.fetch_add(1, Ordering::SeqCst);
                            // 每次声明很大 Content-Length 但一个字节都不发就断开：连续零进展，必须在 2 次重试后止损退出。
                            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4194304\r\nConnection: close\r\n\r\n");
                            let _ = stream.flush();
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        // 客户端短连接提前 RST 会让 Windows 下一次 accept 返回 ConnectionReset/Aborted，属瞬时事件，服务器须继续受理后续重试。
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = tmp();
        let part = dir.path().join("stall.part");
        let curl = find_system_curl().expect("本机应有系统 curl");
        let url = format!("http://{addr}/stall.bin");
        let opts = CurlStreamOpts {
            expected_size: Some(4 * 1024 * 1024),
            can_resume: true,
            max_time_secs: 10,
            speed_limit: 32768,
            speed_time: 5,
        };
        let t0 = Instant::now();
        let r = curl_download_stream(&curl, &url, None, &[], &part, &opts, &|| false, |_| {});
        let elapsed = t0.elapsed();
        stop_srv.store(true, Ordering::SeqCst);
        h.join().unwrap();
        assert!(r.is_err(), "连续零进展必须返回 Err 交上层换源: {r:?}");
        let reqs = count.load(Ordering::SeqCst);
        assert_eq!(reqs, 3, "首次尝试 + 最多 2 次零进展重试 = 恰好 3 次请求后停止，实际 {reqs} 次；函数返回={r:?}");
        assert!(elapsed < Duration::from_secs(20), "零进展止损应在几秒内完成，实际 {elapsed:?}");
    }

    #[test]
    fn parallel_chunk_assembly_and_resume_with_range_server() {
        let size: usize = 6 * 1024 * 1024 + 4321;
        let data = pseudo_random_bytes(size, 7);
        let size_u64 = size as u64;
        let ranges = chunk_bounds(size_u64);
        assert_eq!(ranges.len(), 6, "≥5MiB 应切出 5~6 段，6MiB+ 应切满 6 段: {ranges:?}");

        let (srv, reqs) = spawn_range_server(data.clone());
        let url = format!("{}/itm-workben-portable-9.9.9.zip", srv.base_url);
        let dir = tmp();
        let chunks_dir = dir.path().join("chunks");
        let dest = dir.path().join("assembled.bin");
        let curl = find_system_curl().expect("本机应有系统 curl");

        let r1 = download_chunked_range(
            &curl, &url, None, &[], size_u64, &chunks_dir, &dest, &|| false, |_| {},
        );
        assert!(r1.is_ok(), "第 1 轮分段下载失败: {:?}", r1.err());
        assert_eq!(fs::read(&dest).unwrap(), data, "第 1 轮组装字节必须与原始完全一致");

        let k = 2usize;
        let (s_k, e_k) = ranges[k];
        let len_k = e_k - s_k + 1;
        let half = len_k / 2;
        assert!(half > 0);
        let seg_k_path = chunks_dir.join(format!("c{k}"));
        fs::write(&seg_k_path, &data[s_k as usize..(s_k + half) as usize]).unwrap();
        assert_eq!(fs::metadata(&seg_k_path).unwrap().len(), half);
        let _ = fs::remove_file(&dest);
        reqs.lock().unwrap().clear();

        let r2 = download_chunked_range(
            &curl, &url, None, &[], size_u64, &chunks_dir, &dest, &|| false, |_| {},
        );
        assert!(r2.is_ok(), "第 2 轮断点续传组装失败: {:?}", r2.err());
        assert_eq!(fs::read(&dest).unwrap(), data, "续传组装后字节必须与原始完全一致");

        let round2_reqs: Vec<(String, Option<String>)> = reqs
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/itm-workben-portable-9.9.9.zip")
            .cloned()
            .collect();
        assert_eq!(
            round2_reqs.len(),
            1,
            "已完成的其它段不应重新请求，只有 c{k} 应发 1 次断点请求: {round2_reqs:?}"
        );
        let expected_range = format!("bytes={}-{}", s_k + half, e_k);
        assert_eq!(
            round2_reqs[0].1.as_deref(),
            Some(expected_range.as_str()),
            "Range 起点必须精确等于该段已下偏移 start+cur"
        );

        let leftover_seg_tmp: Vec<_> = fs::read_dir(&chunks_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".seg-"))
            .collect();
        assert!(leftover_seg_tmp.is_empty(), "不应残留分段临时文件: {leftover_seg_tmp:?}");
    }

    fn write_zip_entries(path: &Path, entries: &[(&str, &[u8])]) {
        use std::io::Write as _;
        let f = fs::File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        for (name, bytes) in entries {
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zw.start_file(*name, opts).unwrap();
            zw.write_all(bytes).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn zip_bundle_extracts_only_manifest_files_and_verifies_sha() {
        let exe_bytes = pseudo_random_bytes(8192, 11);
        let dll_bytes = b"webview2-loader-dll-bytes".to_vec();
        let ico_bytes = b"icon-bytes".to_vec();
        let readme_bytes = b"read me - extra file".to_vec();
        let evil_bytes = b"you have been pwned".to_vec();

        let m = UpdateManifest::new("1.0.26", "stable", vec![
            UpdateFile { path: "itm-workben.exe".into(), size: exe_bytes.len() as u64, sha256: Sha256::digest(&exe_bytes).into() },
            UpdateFile { path: "WebView2Loader.dll".into(), size: dll_bytes.len() as u64, sha256: Sha256::digest(&dll_bytes).into() },
            UpdateFile { path: "itm-workben.ico".into(), size: ico_bytes.len() as u64, sha256: Sha256::digest(&ico_bytes).into() },
        ]);

        let dir = tmp();
        let zip_path = dir.path().join("good.zip");
        write_zip_entries(&zip_path, &[
            ("itm-workben.exe", &exe_bytes),
            ("WebView2Loader.dll", &dll_bytes),
            ("itm-workben.ico", &ico_bytes),
            ("使用说明.txt", &readme_bytes),
            ("../evil.txt", &evil_bytes),
        ]);

        {
            let f = fs::File::open(&zip_path).unwrap();
            let mut za = zip::ZipArchive::new(f).unwrap();
            let names: Vec<String> = (0..za.len())
                .map(|i| za.by_index(i).unwrap().name().to_string())
                .collect();
            assert!(names.iter().any(|n| n == "../evil.txt"), "夹具 zip 应包含 ../evil.txt: {names:?}");
            assert!(names.iter().any(|n| n == "使用说明.txt"), "夹具 zip 应包含 使用说明.txt: {names:?}");
        }

        let out_dir = dir.path().join("out");
        extract_zip_bundle(&zip_path, &m, &out_dir).expect("正确压缩包应解压成功");
        assert_eq!(fs::read(out_dir.join("itm-workben.exe")).unwrap(), exe_bytes);
        assert_eq!(fs::read(out_dir.join("WebView2Loader.dll")).unwrap(), dll_bytes);
        assert_eq!(fs::read(out_dir.join("itm-workben.ico")).unwrap(), ico_bytes);
        assert!(!out_dir.join("使用说明.txt").exists(), "非清单内额外文件不得提取");
        assert!(!out_dir.join("../evil.txt").exists(), "路径穿越条目不得落盘");
        assert!(!dir.path().join("evil.txt").exists(), "目录外也不得有 evil.txt");
        assert!(!out_dir.join(".unzip-tmp").exists(), "解压临时目录应清理");

        let mut bad_dll = dll_bytes.clone();
        bad_dll[0] ^= 0xFF;
        let bad_zip = dir.path().join("bad.zip");
        write_zip_entries(&bad_zip, &[
            ("itm-workben.exe", &exe_bytes),
            ("WebView2Loader.dll", &bad_dll),
            ("itm-workben.ico", &ico_bytes),
        ]);
        let out_bad = dir.path().join("out_bad");
        fs::create_dir_all(&out_bad).unwrap();
        fs::write(out_bad.join("itm-workben.exe"), b"OLD-KEEP-ME").unwrap();
        let err = extract_zip_bundle(&bad_zip, &m, &out_bad).expect_err("篡改 zip 必须校验失败");
        assert!(err.contains("哈希不符"), "错误应说明哈希不符: {err}");
        assert_eq!(
            fs::read(out_bad.join("itm-workben.exe")).unwrap(),
            b"OLD-KEEP-ME",
            "坏 zip 不得覆盖目标目录里已有的文件"
        );
        assert!(!out_bad.join("WebView2Loader.dll").exists());
        assert!(!out_bad.join("itm-workben.ico").exists(), "未全部核对通过前不得移入任何清单文件");
        assert!(!out_bad.join(".unzip-tmp").exists());
    }

    /// 真实网络下载（手动跑）：走默认 GitHub latest 地址，经官方 API→CDN 与便携 zip 快路径下载最新版。
    #[test]
    #[ignore = "需要真实网络"]
    fn real_github_api_cdn_zip_download_works() {
        let dir = tmp();
        let root = dir.path().join("app");
        fs::create_dir_all(&root).unwrap();
        let base_url = "https://github.com/realiven/itm-workben/releases/latest/download";
        let t0 = Instant::now();
        let downloaded = download_update(&root, base_url, &RELEASE_PUBLIC_KEY, "0.9.0")
            .expect("真实 GitHub 下载应成功")
            .expect("应发现比 0.9.0 新的版本");
        let elapsed = t0.elapsed();
        println!("真实 GitHub API→CDN 下载总耗时: {:.2} 秒（版本 v{}）", elapsed.as_secs_f64(), downloaded.version);

        let m = load_package(&downloaded.pkg_dir, &RELEASE_PUBLIC_KEY)
            .expect("load_package 验签与全部文件哈希必须通过");
        assert_eq!(m.version, downloaded.version);
        let exe = downloaded.pkg_dir.join("itm-workben.exe");
        assert!(exe.is_file(), "itm-workben.exe 必须存在");
        let exe_len = fs::metadata(&exe).unwrap().len();
        assert!(
            (14_000_000..=15_500_000).contains(&exe_len),
            "itm-workben.exe 大小应约 14.65 MB，实际 {exe_len}"
        );
        assert!(!downloaded.pkg_dir.join(".bundle").exists(), "成功后 .bundle 临时目录应已清理");
        assert!(
            !updates_root(&root).join(format!(".partial-{}", downloaded.version)).exists(),
            "成功后 .partial 暂存目录应已原子改名为 online 目录"
        );
        assert!(elapsed < Duration::from_secs(180), "下载耗时异常过久: {elapsed:?}");
    }

    #[test]
    fn planned_sources_default_github_puts_gitee_second() {
        let _guard = ENV_PROXY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_gitee = std::env::var("ITM_GITEE_URL").ok();
        unsafe { std::env::remove_var("ITM_GITEE_URL") };

        let plan = plan_sources("https://github.com/realiven/itm-workben/releases/latest/download");
        let only_gitee = plan_sources("https://gitee.com/realiven/itm-workben");

        if let Some(v) = saved_gitee {
            unsafe { std::env::set_var("ITM_GITEE_URL", v) };
        }

        assert!(plan.len() >= 2);
        assert_eq!(plan[0].flavor, SourceFlavor::GitHubApi, "GitHub API→CDN 仍须第一优先: {plan:?}");
        assert_eq!(plan[1].flavor, SourceFlavor::Gitee, "内置 Gitee 备用仓须紧随 GitHub 之后第二优先: {plan:?}");
        assert_eq!(plan[1].url, "https://gitee.com/realiven/itm-workben");
        assert!(plan[1].proxy.is_none(), "Gitee 直连备用源不应套代理");
        assert_eq!(only_gitee.len(), 1, "显式指向 Gitee 时仍只走 Gitee 单一源");
        assert_eq!(only_gitee[0].flavor, SourceFlavor::Gitee);
    }

    /// 真实网络下载（手动跑）：强制只走 Gitee 通道，从查版本/拉清单验签到便携 zip 下载与全量签名校验端到端验证备用仓。
    #[test]
    #[ignore = "需要真实网络"]
    fn real_gitee_forced_channel_download_works() {
        let dir = tmp();
        let root = dir.path().join("app-gitee");
        fs::create_dir_all(&root).unwrap();
        let base_url = "https://gitee.com/realiven/itm-workben";

        let t_check = Instant::now();
        let latest = fetch_latest_version(base_url, &RELEASE_PUBLIC_KEY)
            .expect("Gitee 强制通道查最新版本并验签应成功");
        println!("Gitee 强制通道查版本耗时 {:.2} 秒，线上 v{}", t_check.elapsed().as_secs_f64(), latest);

        let t0 = Instant::now();
        let mut last_pct = u8::MAX;
        let downloaded = download_update_with_progress(
            &root,
            base_url,
            &RELEASE_PUBLIC_KEY,
            "0.0.1",
            &mut |phase: &str, pct: u8, detail: Option<String>| {
                if pct != last_pct {
                    last_pct = pct;
                    println!("[{phase} {pct}%] {}", detail.unwrap_or_default());
                }
            },
        )
        .expect("Gitee 强制通道完整下载应成功")
        .expect("应发现比 0.0.1 新的版本");
        let elapsed = t0.elapsed();
        println!(
            "Gitee 强制通道端到端下载+验签组装总耗时: {:.2} 秒（版本 v{}）",
            elapsed.as_secs_f64(),
            downloaded.version
        );

        assert_eq!(downloaded.version, latest, "下载到的版本必须与查到的线上版本一致");
        let m = load_package(&downloaded.pkg_dir, &RELEASE_PUBLIC_KEY)
            .expect("Gitee 下载包必须通过 load_package 签名与全部文件哈希校验");
        assert_eq!(m.version, downloaded.version);
        let exe = downloaded.pkg_dir.join("itm-workben.exe");
        assert!(exe.is_file(), "itm-workben.exe 必须存在");
        let exe_len = fs::metadata(&exe).unwrap().len();
        assert!(exe_len > 10_000_000, "itm-workben.exe 大小异常: {exe_len}");
        assert!(!downloaded.pkg_dir.join(".bundle").exists(), "成功后 .bundle 临时目录应已清理");
        assert!(
            !updates_root(&root).join(format!(".partial-{}", downloaded.version)).exists(),
            "成功后 .partial 暂存目录应已原子改名为 online 目录"
        );
        assert!(elapsed < Duration::from_secs(300), "Gitee 下载耗时异常过久: {elapsed:?}");
    }
}
