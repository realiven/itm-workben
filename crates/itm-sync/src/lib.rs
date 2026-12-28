//! 联齐消防工作台同步层。
//!
//! 组成：设备身份、Noise XX 握手、帧级 AEAD、操作日志复制、内容寻址对象传输。

pub mod blob;
pub mod discover;
pub mod dpapi;
pub mod frame;
pub mod identity;
pub mod noise;
pub mod photosync;
pub mod protocol;
pub mod replica;
pub mod transport;
pub mod update;
pub mod x25519;

/// 跨 `itm-sync`（同步落盘索引）与 `itm-webui`（上传/删除/旋转索引）共享的进程级 `.photo-index.json` 写锁。
/// 只用于保护「读-改-写索引」临界区，不保护大文件网络传输；锁顺序必须在 `ds`/`request_lock` 之后。
pub static PHOTO_INDEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());