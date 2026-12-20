//! 照片内容寻址：内容按 SHA-256 存 blobs/，目录内用文件名索引映射到哈希。
//!
//! 效果：
//! - 同一张照片（内容相同）在多个位置只存一份，同步以内容哈希为身份。
//! - 用户改名/移动照片文件后，通过索引里的哈希仍能找到内容并参与同步，
//!   不因文件名变化而丢失内容寻址能力。
//! - 前端零改动：`/thumb/.../<文件名>` 依旧可访问，读取时按索引转到 blob。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const INDEX_NAME: &str = ".photo-index.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PhotoIndex {
    /// 文件名 -> 内容哈希（SHA-256 hex）。
    pub files: BTreeMap<String, String>,
}

impl PhotoIndex {
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(INDEX_NAME))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join(INDEX_NAME);
        let tmp = dir.join(format!("{INDEX_NAME}.tmp"));
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// 把一张照片写入内容寻址库，并在目录里放文件名文件 + 索引。
/// 返回内容哈希。
pub fn store_photo(blobs: &itm_sync::blob::BlobStore, dir: &Path, filename: &str, bytes: &[u8]) -> Result<String, String> {
    let meta = blobs.put_bytes(bytes)?;
    let _ = std::fs::create_dir_all(dir);
    // 文件名文件保留（前端与旧数据兼容）；内容真正存在 blob 里。
    std::fs::write(dir.join(filename), bytes).map_err(|e| e.to_string())?;
    let mut idx = PhotoIndex::load(dir);
    idx.files.insert(filename.to_string(), meta.hash.clone());
    idx.save(dir)?;
    Ok(meta.hash)
}

/// 读取照片：优先按索引从 blob 取（内容寻址），取不到再回退直接读文件（兼容旧数据/无索引目录）。
pub fn read_photo(blobs: &itm_sync::blob::BlobStore, dir: &Path, filename: &str) -> Option<Vec<u8>> {
    let idx = PhotoIndex::load(dir);
    if let Some(hash) = idx.files.get(filename) {
        if let Ok(bytes) = blobs.read_all(hash) {
            return Some(bytes);
        }
    }
    std::fs::read(dir.join(filename)).ok()
}

/// 删除照片：移除文件名文件与索引项；blob 保留（由引用计数 GC 处理，避免误删共享内容）。
pub fn delete_photo(dir: &Path, filename: &str) -> Result<(), String> {
    let _ = std::fs::remove_file(dir.join(filename));
    let mut idx = PhotoIndex::load(dir);
    idx.files.remove(filename);
    idx.save(dir)
}

/// 该目录里所有受内容寻址管理的照片（文件名 -> 哈希）。
pub fn hashes_in(dir: &Path) -> BTreeMap<String, String> {
    PhotoIndex::load(dir).files
}

/// 清理空索引（目录照片全删后）。
pub fn remove_index_if_empty(dir: &Path) {
    let idx = PhotoIndex::load(dir);
    if idx.files.is_empty() {
        let _ = std::fs::remove_file(dir.join(INDEX_NAME));
    }
}
