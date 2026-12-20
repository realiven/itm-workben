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
    if path.split(['/', '\\']).any(|part| part == "..") {
        return Err(format!("更新包路径包含上级目录：{path}"));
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
pub fn load_package(pkg_dir: &Path, public: &[u8; 32]) -> Result<UpdateManifest, String> {
    let manifest_bytes = fs::read(pkg_dir.join(MANIFEST_FILE))
        .map_err(|_| format!("更新包缺少 {}", MANIFEST_FILE))?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    validate_version(&manifest.version)?;
    let sig_text = fs::read_to_string(pkg_dir.join(SIGNATURE_FILE))
        .map_err(|_| format!("更新包缺少 {}", SIGNATURE_FILE))?;
    let sig = parse_signature(&sig_text)?;
    manifest.verify(&sig, public)?;
    verify_files(&manifest, pkg_dir)?;
    Ok(manifest)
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
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            if target.exists() {
                let _ = fs::remove_file(&target);
            }
            fs::rename(&backup, &target).map_err(|e| format!("恢复旧文件失败 {}：{e}", file.path))?;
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
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            if target.exists() {
                // 正在运行的 exe 删不掉，只能尽力；失败会在下面 rename 时如实报错。
                let _ = fs::remove_file(&target);
            }
            fs::rename(&backup, &target)
                .map_err(|e| format!("恢复旧文件失败 {}：{e}", file.path))?;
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
) {
    for (path, had_old) in processed.iter().rev() {
        let target = root.join(path);
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        if *had_old {
            let backup = rollback_dir.join("old").join(path);
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::rename(&backup, &target);
        }
    }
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
    let updates_dir = root.join("updates");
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
                rollback_commit(root, &rollback_dir, &processed);
                swap_error = Some(e);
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
            if had_old {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::remove_file(&target);
                let _ = fs::rename(&backup, &target);
            }
            rollback_commit(root, &rollback_dir, &processed);
            swap_error = Some(e);
            break;
        }
        processed.push((file.path.clone(), had_old));
    }
    if let Some(e) = swap_error {
        let _ = fs::remove_dir_all(&stage_dir);
        let _ = fs::remove_dir_all(&rollback_dir);
        let _ = fs::remove_file(updates_dir.join(INSTALLING_FILE));
        return Err(e);
    }

    let _ = fs::remove_dir_all(&stage_dir);
    let pending = marker_text(&manifest.version, &rollback_id);
    if let Err(e) = write_atomic(&updates_dir.join(PENDING_FILE), pending.as_bytes()) {
        // 写不了确认标记时立刻回滚，避免留下无人负责的半更新。
        let _ = restore_from_rollback(root, &rollback_dir);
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
    let updates_dir = root.join("updates");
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
    let updates_dir = root.join("updates");
    let Some((version, rollback_id)) = read_pending(&updates_dir) else {
        return Ok(None);
    };
    if !rollback_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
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
    read_pending(&root.join("updates"))
}

/// 新版本完成界面启动后调用：写确认（删除待确认标记与回滚备份）。
/// 确认之前回滚备份一直保留，看门狗进程可在新版本异常退出时还原旧文件。
pub fn confirm_update(root: &Path, current_version: &str) -> Result<Option<String>, String> {
    let updates_dir = root.join("updates");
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
    read_pending(&root.join("updates")).map(|(version, _)| version)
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
    let updates_dir = root.join("updates");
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
    if read_marker(&root.join("updates"), INSTALLING_FILE).is_some() {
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
    let updates_dir = root.join("updates");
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

fn version_parts(v: &str) -> Vec<u64> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u64>().unwrap_or(0))
        .collect()
}

pub fn version_newer(candidate: &str, current: &str) -> bool {
    let mut a = version_parts(candidate);
    let mut b = version_parts(current);
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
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

fn http_download_file(
    agent: &ureq::Agent,
    url: &str,
    target: &Path,
    size: u64,
) -> Result<(), String> {
    if size > 1024 * 1024 * 1024 {
        return Err(format!("更新文件过大：{}", url));
    }
    let resp = agent.get(url).call().map_err(|e| http_error(url, e))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let tmp = target.with_extension("tmp");
    {
        use std::io::Write;
        let mut file = fs::File::create(&tmp).map_err(|e| format!("创建下载文件失败：{e}"))?;
        let copied = std::io::copy(&mut resp.into_reader().take(size + 1), &mut file)
            .map_err(|e| format!("下载更新文件失败：{e}"))?;
        file.sync_all().map_err(|e| format!("同步下载文件失败：{e}"))?;
        if copied != size {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "更新文件大小不符：{}（期望 {size}，实际 {copied}）",
                target.display()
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
    validate_update_url(base_url)?;
    let base = base_url.trim().trim_end_matches('/').to_string();
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(30))
        .timeout_write(std::time::Duration::from_secs(30))
        .build();
    let manifest_bytes = http_get_bytes(&agent, &format!("{base}/{MANIFEST_FILE}"), 1024 * 1024)?;
    let manifest = UpdateManifest::parse(&manifest_bytes)?;
    validate_version(&manifest.version)?;
    let sig_bytes = http_get_bytes(&agent, &format!("{base}/{SIGNATURE_FILE}"), 4096)?;
    let sig_text = std::str::from_utf8(&sig_bytes).map_err(|_| "更新签名不是 UTF-8".to_string())?;
    let sig = parse_signature(sig_text)?;
    manifest.verify(&sig, public)?;
    if !version_newer(&manifest.version, current_version) {
        return Ok(None);
    }

    let updates_dir = root.join("updates");
    fs::create_dir_all(&updates_dir).map_err(|e| format!("创建 updates 目录失败：{e}"))?;
    let stage_dir = updates_dir.join(format!(".download-{}-{}", manifest.version, now_nanos()));
    let final_dir = updates_dir.join(format!("online-{}", manifest.version));
    let result = (|| -> Result<(), String> {
        fs::create_dir_all(&stage_dir).map_err(|e| format!("创建下载临时目录失败：{e}"))?;
        for file in &manifest.files {
            check_safe_path(&file.path)?;
            let url = format!("{base}/{}", file.path.trim_start_matches('/'));
            let target = stage_dir.join(&file.path);
            http_download_file(&agent, &url, &target, file.size)?;
            let actual = sha256_file(&target)?;
            if actual != file.sha256 {
                return Err(format!("更新文件哈希不符：{}", file.path));
            }
        }
        write_atomic(&stage_dir.join(MANIFEST_FILE), &manifest.encode())?;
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
        assert!(!root.join("updates").join(ROLLBACK_DIR).join(&report.rollback_id).exists());

        // 再装一次，模拟新版本未启动成功时自动回滚。
        let report2 = install_update(&root, &dir.path().join("pkg-src"), &public).unwrap();
        assert_eq!(pending_version(&root), Some("1.0.1".to_string()));
        let msg = startup_check(&root, "1.0.0").unwrap().unwrap();
        assert!(msg.contains("回滚"));
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe");
        // 回滚恢复的是第二次安装前的文件（上一轮安装结果）。
        assert_eq!(fs::read(root.join("assets/new.txt")).unwrap(), b"added");
        assert_eq!(pending_version(&root), None);
        assert!(!root.join("updates").join(ROLLBACK_DIR).join(&report2.rollback_id).exists());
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
        let updates = root.join("updates");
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
        let updates = root.join("updates");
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
        let updates = root.join("updates");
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
        assert!(!root.join("updates").join("online-1.0.2").exists());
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
        let rollback_dir = root.join("updates").join(ROLLBACK_DIR).join(&report.rollback_id);
        assert!(rollback_dir.exists(), "确认前必须保留回滚备份");
        let msg = confirm_update(&root, "1.0.1").unwrap().unwrap();
        assert!(msg.contains("1.0.1"));
        assert!(pending_info(&root).is_none(), "确认后清除待确认标记");
        assert!(!rollback_dir.exists(), "确认后才删除回滚备份");
        // 已确认后看门狗再检查也不会回滚。
        assert_eq!(rollback_pending(&root).unwrap(), None);
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-exe");
    }}
