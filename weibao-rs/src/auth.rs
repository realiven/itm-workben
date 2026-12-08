//! 本地账号与会话。
//!
//! 设计（都是大白话）：
//! - 账号密码存在本机 `data/accounts.json`，不联网、不上传。
//! - 程序只监听 127.0.0.1，本机打开即自动登录（`/api/auth/auto`），
//!   不再要求输入账号密码；账号文件只用来确定会话用户名。
//! - 会话令牌只活在内存里，程序退出即失效；页面刷新会重新自动领一个。
//! - 登录、退出、改密接口随登录页一起移除，不再对外暴露密码校验。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DEFAULT_ADMIN: &str = "admin";
pub const DEFAULT_ADMIN_PWD: &str = "admin";

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    /// 仅存哈希，不存明文密码
    pub hash: String,
    /// 最高权限（可管理所有项目）
    pub admin: bool,
    pub created: String,
}

fn accounts_path(root: &Path) -> PathBuf {
    root.join("data").join("accounts.json")
}

/// 简易哈希：加盐重复 FNV/SplitMix，够本地口令防明文，不做密码学强度承诺。
pub fn hash_password(pwd: &str) -> String {
    let mut h: u64 = 0xcbf29ce4842223a5u64 ^ 0x9e3779b97f4a7c15;
    for (i, b) in pwd.as_bytes().iter().enumerate() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
        h ^= (i as u64).wrapping_mul(0x9e3779b97f4a7c15);
        h = h.rotate_left(13);
    }
    // 多轮拉伸，拖慢暴力尝试
    for _ in 0..20_000 {
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51afd7ed558ccd);
        h ^= h >> 29;
    }
    format!("{h:016x}")
}

pub fn now_text() -> String {
    crate::api_now_stamp()
}

fn load_raw(root: &Path) -> Result<Vec<Account>, String> {
    let p = accounts_path(root);
    match std::fs::read_to_string(&p) {
        Ok(t) => {
            serde_json::from_str(&t).map_err(|e| format!("账号文件损坏（{}）：{e}", p.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("读取账号文件失败：{e}")),
    }
}

fn save_raw(root: &Path, list: &[Account]) -> Result<(), String> {
    let value = serde_json::to_value(list).map_err(|e| e.to_string())?;
    crate::store::AppState::write_json_atomic(&accounts_path(root), &value)
        .map_err(|e| format!("写入账号文件失败：{e}"))
}

/// 确保默认管理员存在（首次启动或账号文件为空时自动建立）。
pub fn ensure_default_admin(root: &Path) -> Result<(), String> {
    let mut list = load_raw(root)?;
    if !list.iter().any(|a| a.username == DEFAULT_ADMIN) {
        list.insert(
            0,
            Account {
                username: DEFAULT_ADMIN.to_string(),
                hash: hash_password(DEFAULT_ADMIN_PWD),
                admin: true,
                created: now_text(),
            },
        );
        save_raw(root, &list)?;
    }
    Ok(())
}

pub fn accounts(root: &Path) -> Result<Vec<Account>, String> {
    load_raw(root)
}

fn new_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{}:{}", std::process::id(), nanos).as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}{:016x}", std::process::id() as u64)
}

/// 本机会话表。令牌只存内存，程序退出即清空。
#[derive(Default)]
pub struct Sessions {
    map: Mutex<BTreeMap<String, String>>, // token -> username
}

impl Sessions {
    /// 兼容旧调用点：不再从磁盘恢复持久令牌，登录会话一律从空开始。
    pub fn load(_root: &Path) -> Self {
        Self::default()
    }

    /// 会话表最多保留的令牌数。正常使用远达不到；
    /// 本机自动登录每次页面加载可能补一个令牌，设上限防止长期运行无限增长。
    const MAX_SESSIONS: usize = 2000;

    fn evict_if_full(m: &mut BTreeMap<String, String>) {
        while m.len() >= Self::MAX_SESSIONS {
            let Some(first) = m.keys().next().cloned() else {
                break;
            };
            m.remove(&first);
        }
    }

    pub fn create(&self, username: &str) -> String {
        let token = new_token();
        if let Ok(mut m) = self.map.lock() {
            Self::evict_if_full(&mut m);
            m.insert(token.clone(), username.to_string());
        }
        token
    }

    pub fn user_of(&self, token: &str) -> Option<String> {
        self.map.lock().ok()?.get(token).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_is_stable_and_not_plain() {
        let a = hash_password("admin");
        let b = hash_password("admin");
        assert_eq!(a, b);
        assert_ne!(a, "admin");
        assert_ne!(a, hash_password("admin2"));
    }

    #[test]
    fn sessions_create_and_lookup() {
        let sessions = Sessions::default();
        let token = sessions.create(DEFAULT_ADMIN);
        assert_eq!(sessions.user_of(&token).as_deref(), Some(DEFAULT_ADMIN));
        assert!(sessions.user_of("no-such-token").is_none());
    }
}
