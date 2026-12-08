//! 本地账号与会话。
//!
//! 设计（都是大白话）：
//! - 账号密码存在本机 `data/accounts.json`，不联网、不上传。
//! - 不开放自助注册，账号由维护人员直接维护；默认管理员 admin / admin。
//! - 登录成功后发一个随机令牌，浏览器存起来，之后每次请求都带它。
//! - 普通会话随程序退出清空；勾选「记住密码」时另发持久令牌，
//!   存在本机 `data/login_sessions.json`，下次启动可自动登录。
//! - 持久令牌是随机串，不是明文密码；退出登录/改密码会立即吊销。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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

pub fn verify(root: &Path, username: &str, password: &str) -> Result<Account, String> {
    let list = load_raw(root)?;
    let want = hash_password(password);
    list.iter()
        .find(|a| a.username == username.trim() && a.hash == want)
        .cloned()
        .ok_or_else(|| "用户名或密码不正确".to_string())
}

pub fn change_password(root: &Path, username: &str, old: &str, new: &str) -> Result<(), String> {
    if new.chars().count() < 6 {
        return Err("新密码至少 6 位".into());
    }
    let mut list = load_raw(root)?;
    let idx = list
        .iter()
        .position(|a| a.username == username)
        .ok_or("账号不存在")?;
    if list[idx].hash != hash_password(old) {
        return Err("原密码不正确".into());
    }
    list[idx].hash = hash_password(new);
    save_raw(root, &list)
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

/// 登录会话。
///
/// 普通会话只活在内存里，程序退出即失效；勾选「记住密码」时使用
/// `create_persistent` 生成持久令牌，写入 `data/login_sessions.json`，
/// 下次启动仍能自动登录。密码本身仍只存哈希，持久令牌是随机串，
/// 不是用户密码，也不是可直接还原密码的凭据。
#[derive(Default)]
pub struct Sessions {
    map: Mutex<BTreeMap<String, String>>, // token -> username
    remembered: Mutex<BTreeSet<String>>,  // 需要跨重启保留的 token
    root: Option<PathBuf>,
}

impl Sessions {
    fn store_path(root: &Path) -> PathBuf {
        root.join("data").join("login_sessions.json")
    }

    /// 启动时装载持久令牌。文件损坏/不存在时回退为空，不影响程序启动。
    pub fn load(root: &Path) -> Self {
        let mut map = BTreeMap::new();
        let mut remembered = BTreeSet::new();
        if let Ok(text) = std::fs::read_to_string(Self::store_path(root)) {
            if let Ok(saved) = serde_json::from_str::<BTreeMap<String, String>>(&text) {
                for (token, username) in saved {
                    if !token.is_empty() && !username.is_empty() {
                        remembered.insert(token.clone());
                        map.insert(token, username);
                    }
                }
            }
        }
        Self {
            map: Mutex::new(map),
            remembered: Mutex::new(remembered),
            root: Some(root.to_path_buf()),
        }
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

    /// 生成跨重启有效的令牌。同一个账号只保留最新一个持久令牌，
    /// 避免每次勾选登录都累积一堆永久有效的旧令牌。
    pub fn create_persistent(&self, username: &str) -> Result<String, String> {
        let token = new_token();
        {
            let mut m = self
                .map
                .lock()
                .map_err(|_| "登录会话锁异常，请重试".to_string())?;
            let mut r = self
                .remembered
                .lock()
                .map_err(|_| "登录会话锁异常，请重试".to_string())?;
            // 只替换该账号旧的“持久”令牌，不动普通会话。
            // 否则用户在一个标签页勾选记住密码，会把其它已登录标签页踢下线。
            let old: Vec<String> = r
                .iter()
                .filter(|t| m.get(*t).map(|u| u.as_str()) == Some(username))
                .cloned()
                .collect();
            for t in &old {
                m.remove(t);
                r.remove(t);
            }
            Self::evict_if_full(&mut m);
            m.insert(token.clone(), username.to_string());
            r.insert(token.clone());
        }
        self.persist()?;
        Ok(token)
    }

    /// 登录时未勾选「记住密码」：清掉该账号以前的持久令牌，
    /// 防止旧令牌继续有效；普通会话不受影响。
    pub fn forget_remembered(&self, username: &str) {
        let mut changed = false;
        if let (Ok(mut m), Ok(mut r)) = (self.map.lock(), self.remembered.lock()) {
            let old: Vec<String> = r
                .iter()
                .filter(|t| m.get(*t).map(|u| u.as_str()) == Some(username))
                .cloned()
                .collect();
            for t in &old {
                m.remove(t);
                r.remove(t);
                changed = true;
            }
        }
        if changed {
            let _ = self.persist();
        }
    }

    pub fn user_of(&self, token: &str) -> Option<String> {
        self.map.lock().ok()?.get(token).cloned()
    }

    pub fn drop_token(&self, token: &str) {
        if let Ok(mut m) = self.map.lock() {
            m.remove(token);
        }
        if let Ok(mut r) = self.remembered.lock() {
            r.remove(token);
        }
        let _ = self.persist();
    }

    /// 把当前所有持久令牌写回磁盘。调用时不要持有 map/remembered 锁。
    fn persist(&self) -> Result<(), String> {
        let Some(root) = self.root.as_ref() else {
            return Ok(());
        };
        let map = self
            .map
            .lock()
            .map_err(|_| "登录会话锁异常，请重试".to_string())?;
        let remembered = self
            .remembered
            .lock()
            .map_err(|_| "登录会话锁异常，请重试".to_string())?;
        let mut out = BTreeMap::new();
        for token in remembered.iter() {
            if let Some(user) = map.get(token) {
                out.insert(token.clone(), user.clone());
            }
        }
        drop(remembered);
        drop(map);
        let value = serde_json::to_value(out).map_err(|e| e.to_string())?;
        crate::store::AppState::write_json_atomic(&Self::store_path(root), &value)
            .map_err(|e| format!("保存记住密码状态失败：{e}"))
    }

    #[cfg(test)]
    fn remembered_count(&self) -> usize {
        self.remembered.lock().map(|r| r.len()).unwrap_or(0)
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
    fn change_password_rejects_short_and_wrong_old() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wb_auth_{}_{stamp}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        ensure_default_admin(&root).unwrap();

        // 新密码太短
        assert!(change_password(&root, DEFAULT_ADMIN, DEFAULT_ADMIN_PWD, "12345").is_err());
        // 原密码错
        assert!(change_password(&root, DEFAULT_ADMIN, "wrong-old", "newpass123").is_err());
        // 正常改密后旧密码失效、新密码可用
        assert!(change_password(&root, DEFAULT_ADMIN, DEFAULT_ADMIN_PWD, "newpass123").is_ok());
        assert!(verify(&root, DEFAULT_ADMIN, DEFAULT_ADMIN_PWD).is_err());
        assert!(verify(&root, DEFAULT_ADMIN, "newpass123").is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remembered_session_survives_reload_and_logout_clears_it() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wb_remember_{}_{stamp}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let token = {
            let sessions = Sessions::load(&root);
            sessions.create_persistent(DEFAULT_ADMIN).unwrap()
        };
        // 模拟程序重启：重新从磁盘装载
        let reloaded = Sessions::load(&root);
        assert_eq!(reloaded.user_of(&token).as_deref(), Some(DEFAULT_ADMIN));
        assert_eq!(reloaded.remembered_count(), 1);

        // 勾选记住密码不应踢掉普通会话（其它已登录标签页）
        let plain = reloaded.create(DEFAULT_ADMIN);
        assert_eq!(reloaded.user_of(&plain).as_deref(), Some(DEFAULT_ADMIN));

        // 重新登录并勾选记住密码时，旧持久令牌应被替换
        let new_token = reloaded.create_persistent(DEFAULT_ADMIN).unwrap();
        assert_ne!(token, new_token);
        assert_eq!(reloaded.remembered_count(), 1);
        assert_eq!(reloaded.user_of(&plain).as_deref(), Some(DEFAULT_ADMIN));

        // 退出登录后，磁盘上的持久令牌也必须消失
        reloaded.drop_token(&new_token);
        let after = Sessions::load(&root);
        assert!(after.user_of(&new_token).is_none());
        assert_eq!(after.remembered_count(), 0);

        let _ = std::fs::remove_dir_all(&root);
    }
}
