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
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// 安全地把回滚备份 `backup` 放回 `target`：
/// 1) `target` 已存在时先 rename 到同目录 `<文件名>.pre-rollback` 旁路名（Windows 允许 rename 正在运行的 exe，但不允许 remove）；
/// 2) 再把 `backup` rename 到 `target`；成功后删除旁路文件；
/// 3) 第二步失败时把旁路文件 rename 回 `target` 恢复原文件，备份仍留在 `rollback_dir`。
fn restore_backup_file(backup: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    if !target.exists() {
        return fs::rename(backup, target)
            .map_err(|e| format!("恢复旧文件失败 {}：{e}", target.display()));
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
    fs::rename(target, &sideline)
        .map_err(|e| format!("移开现有文件失败 {}：{e}", target.display()))?;
    match fs::rename(backup, target) {
        Ok(()) => {
            clear_readonly_and_remove(&sideline);
            Ok(())
        }
        Err(e) => {
            let _ = fs::rename(&sideline, target);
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
            // 更新新增的文件，回滚时删除；删除失败不阻断其余恢复。
            let _ = fs::remove_file(&target);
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

/// 候选更新源：直连 → 环境/系统代理（自动识别）→ 公共镜像。
/// 不扫描、不写死任何本机代理端口：代理只来自环境变量或系统代理设置。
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
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout_read(Duration::from_secs(read_secs))
        .timeout_write(Duration::from_secs(read_secs));
    if let Some(p) = proxy {
        let proxy = ureq::Proxy::new(p).map_err(|e| format!("代理地址无效 {p}：{e}"))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

struct FetchedManifest {
    manifest: UpdateManifest,
    signature: [u8; 64],
    /// 下载到的清单原始字节（签名覆盖的就是它，落盘时必须原样保存）。
    manifest_bytes: Vec<u8>,
}

/// 从单个更新源拉取清单与签名并验签。
fn fetch_manifest_from(source: &UpdateSource, public: &[u8; 32]) -> Result<FetchedManifest, String> {
    let agent = build_agent(source.proxy.as_deref(), 15)?;
    let base = normalize_base(&source.url);
    let manifest_bytes = http_get_bytes(&agent, &format!("{base}/{MANIFEST_FILE}"), 1024 * 1024)?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    validate_version(&manifest.version)?;
    let sig_bytes = http_get_bytes(&agent, &format!("{base}/{SIGNATURE_FILE}"), 4096)?;
    let sig_text = std::str::from_utf8(&sig_bytes).map_err(|_| "更新签名不是 UTF-8".to_string())?;
    let sig = parse_signature(sig_text)?;
    // 签名针对清单文件的原始字节（发布脚本签的就是文件字节），不重新排序。
    verify_bytes(&manifest_bytes, &sig, public)?;
    Ok(FetchedManifest {
        manifest,
        signature: sig,
        manifest_bytes,
    })
}

/// 只查询线上最新版本号（拉签名清单并验签，不下载更新包）。
/// 依次尝试所有候选更新源（直连 / 代理 / 镜像），返回第一个验签通过的版本号。
pub fn fetch_latest_version(base_url: &str, public: &[u8; 32]) -> Result<String, String> {
    validate_update_url(base_url)?;
    let sources = candidate_sources(base_url);
    let mut errors = Vec::new();
    for src in &sources {
        match fetch_manifest_from(src, public) {
            Ok(fetched) => return Ok(fetched.manifest.version),
            Err(e) => errors.push(format!("{}：{e}", src.label)),
        }
    }
    Err(format!("无法获取线上版本（{}）", errors.join("；")))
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

fn http_get_bytes(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let resp = agent.get(url).call().map_err(|e| http_error(url, e))?;
    if let Some(len) = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > limit {
            return Err(format!("下载内容超过大小上限：{url}"));
        }
    }
    let mut buf = Vec::new();
    resp.into_reader()
        .take(limit + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取下载内容失败：{e}"))?;
    if buf.len() as u64 > limit {
        return Err(format!("下载内容超过大小上限：{url}"));
    }
    Ok(buf)
}

/// 从单个更新源下载一个文件到 `target`，边下边回报字节数；大小不符自动删除临时文件。
fn download_file_from_source<F: FnMut(u64)>(
    source: &UpdateSource,
    rel_path: &str,
    target: &Path,
    size: u64,
    on_chunk: &mut F,
) -> Result<(), String> {
    if size > 1024 * 1024 * 1024 {
        return Err(format!("更新文件过大：{rel_path}"));
    }
    let agent = build_agent(source.proxy.as_deref(), 30)?;
    let base = normalize_base(&source.url);
    let url = format!("{base}/{}", rel_path.trim_start_matches('/'));
    let resp = agent.get(&url).call().map_err(|e| http_error(&url, e))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let tmp = target.with_extension("tmp");
    {
        use std::io::Write;
        let mut reader = resp.into_reader().take(size + 1);
        let mut file = fs::File::create(&tmp).map_err(|e| format!("创建下载文件失败：{e}"))?;
        let mut buf = [0u8; 64 * 1024];
        let mut copied = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("下载更新文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("写入更新文件失败：{e}"))?;
            copied += n as u64;
            on_chunk(n as u64);
            if copied > size {
                let _ = fs::remove_file(&tmp);
                return Err(format!("更新文件大小不符：{rel_path}（期望 {size}）"));
            }
        }
        file.sync_all().map_err(|e| format!("同步下载文件失败：{e}"))?;
        if copied != size {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "更新文件大小不符：{rel_path}（期望 {size}，实际 {copied}）"
            ));
        }
    }
    fs::rename(&tmp, target).map_err(|e| format!("保存下载文件失败：{e}"))
}

/// 从 `base_url`（目录 URL）下载 `manifest.txt` 与 `manifest.sig`，验证签名；
/// 若版本比 `current_version` 新，则流式下载全部文件并校验大小与 SHA-256，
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
/// 网络层自动在直连、系统代理、本机代理端口与公共镜像之间切换；
/// 清单必须验签、每个文件必须匹配签名清单里的 SHA-256 才会落盘。
pub fn download_update_with_progress<F>(
    root: &Path,
    base_url: &str,
    public: &[u8; 32],
    current_version: &str,
    progress: &mut F,
) -> Result<Option<DownloadedUpdate>, String>
where
    F: FnMut(&str, u8, Option<String>),
{
    validate_update_url(base_url)?;
    let sources = candidate_sources(base_url);
    progress("正在查询线上版本", 4, Some("正在请求发布清单".into()));
    let mut fetched: Option<(usize, FetchedManifest)> = None;
    let mut errors = Vec::new();
    for (idx, src) in sources.iter().enumerate() {
        match fetch_manifest_from(src, public) {
            Ok(f) => {
                fetched = Some((idx, f));
                break;
            }
            Err(e) => errors.push(format!("{}：{e}", src.label)),
        }
    }
    let Some((primary_idx, fetched)) = fetched else {
        return Err(format!("无法获取线上版本（{}）", errors.join("；")));
    };
    let manifest = fetched.manifest;
    let sig = fetched.signature;
    let manifest_bytes = fetched.manifest_bytes;
    progress(
        "已获取线上版本",
        10,
        Some(format!("当前 v{current_version}，线上 v{}", manifest.version)),
    );
    if !version_newer(&manifest.version, current_version) {
        progress(
            "已是最新版本",
            100,
            Some(format!("✓ 当前已是最新版本 v{current_version}")),
        );
        return Ok(None);
    }

    let updates_dir = updates_root(root);
    fs::create_dir_all(&updates_dir).map_err(|e| format!("创建 updates 目录失败：{e}"))?;
    let stage_dir = updates_dir.join(format!(".download-{}-{}", manifest.version, now_nanos()));
    let final_dir = updates_dir.join(format!("{ONLINE_DIR_PREFIX}{}", manifest.version));
    let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    let mut done_bytes = 0u64;
    let result = (|| -> Result<(), String> {
        fs::create_dir_all(&stage_dir).map_err(|e| format!("创建下载临时目录失败：{e}"))?;
        for file in &manifest.files {
            check_safe_path(&file.path)?;
            let target = stage_dir.join(&file.path);
            // 先试拿到清单的源，失败再依次换其它源（文件哈希以签名清单为准，换源安全）。
            let order: Vec<usize> = std::iter::once(primary_idx)
                .chain((0..sources.len()).filter(|i| *i != primary_idx))
                .collect();
            let base_done = done_bytes;
            let mut last_err = String::new();
            let mut ok = false;
            for idx in order {
                let src = &sources[idx];
                done_bytes = base_done;
                let mut on_chunk = |delta: u64| {
                    done_bytes += delta;
                    let pct = if total_bytes > 0 {
                        (10 + (done_bytes.min(total_bytes) * 70 / total_bytes)) as u8
                    } else {
                        80
                    };
                    progress(
                        &format!(
                            "正在下载更新包（{} / {}）",
                            fmt_bytes(done_bytes.min(total_bytes)),
                            fmt_bytes(total_bytes)
                        ),
                        pct.min(80),
                        None,
                    );
                };
                match download_file_from_source(src, &file.path, &target, file.size, &mut on_chunk) {
                    Ok(()) => {
                        // 长度对不代表内容对：权威哈希校验必须放在换源循环内。
                        // 某个源返回长度一致但内容损坏的文件时，删掉它再换下一个镜像。
                        match sha256_file(&target) {
                            Ok(actual) if actual == file.sha256 => {
                                ok = true;
                                break;
                            }
                            Ok(actual) => {
                                last_err = format!("{}：文件内容哈希不符（实际 {}）", src.label, hex(&actual));
                                let _ = fs::remove_file(&target);
                            }
                            Err(e) => {
                                last_err = format!("{}：读取文件校验失败：{e}", src.label);
                                let _ = fs::remove_file(&target);
                            }
                        }
                    }
                    Err(e) => {
                        last_err = format!("{}：{e}", src.label);
                        let _ = fs::remove_file(&target);
                    }
                }
            }
            if !ok {
                return Err(format!("下载更新文件失败 {}（{last_err}）", file.path));
            }
        }
        write_atomic(&stage_dir.join(MANIFEST_FILE), &manifest_bytes)?;
        write_atomic(
            &stage_dir.join(SIGNATURE_FILE),
            format!("{}\n", encode_signature(&sig)).as_bytes(),
        )?;
        if final_dir.exists() {
            fs::remove_dir_all(&final_dir).map_err(|e| format!("清理旧下载目录失败：{e}"))?;
        }
        fs::rename(&stage_dir, &final_dir).map_err(|e| format!("保存更新包目录失败：{e}"))?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(e);
    }
    progress(
        "下载完成",
        88,
        Some(format!("✓ 新版本 v{} 已下载并校验", manifest.version)),
    );
    Ok(Some(DownloadedUpdate {
        version: manifest.version,
        pkg_dir: final_dir,
    }))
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

        // 对回滚备份文件加「不共享删除」锁（std File::open 默认共享删除，需显式去掉 FILE_SHARE_DELETE），
        // 使 target→旁路 rename 成功、backup→target rename 失败，验证能自动把旁路恢复原文件且不丢备份。
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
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
}
