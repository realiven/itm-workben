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