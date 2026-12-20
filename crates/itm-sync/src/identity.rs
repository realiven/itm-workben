//! 设备身份：首次启动生成，DPAPI 加密后存 `sync/identity.bin`。

use crate::dpapi;
use crate::noise::StaticIdentity;
use std::fs;
use std::path::Path;

const MAGIC: &[u8; 7] = b"ITMID1\n";
const PLAIN_LEN: usize = 7 + 32 + 32;

pub struct DeviceIdentity {
    pub keys: StaticIdentity,
}

impl DeviceIdentity {
    pub fn load_or_create(sync_dir: &Path) -> Result<Self, String> {
        let path = sync_dir.join("identity.bin");
        if path.exists() {
            Self::load(&path)
        } else {
            let id = Self::generate()?;
            Self::save(&path, &id)?;
            Ok(id)
        }
    }

    pub fn generate() -> Result<Self, String> {
        Ok(Self {
            keys: StaticIdentity::generate().map_err(|e| e.to_string())?,
        })
    }

    pub fn device_id(&self) -> [u8; 16] {
        self.keys.device_id()
    }

    pub fn device_id_hex(&self) -> String {
        self.device_id()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn load(path: &Path) -> Result<Self, String> {
        let cipher = fs::read(path).map_err(|e| format!("读取身份文件失败：{e}"))?;
        let plain = dpapi::unprotect(&cipher)?;
        if plain.len() != PLAIN_LEN || &plain[..7] != MAGIC {
            return Err("身份文件格式错误".into());
        }
        let mut x_secret = [0u8; 32];
        x_secret.copy_from_slice(&plain[7..39]);
        let mut ed_seed = [0u8; 32];
        ed_seed.copy_from_slice(&plain[39..71]);
        let keys = StaticIdentity::from_secrets(x_secret, ed_seed).map_err(|e| e.to_string())?;
        Ok(Self { keys })
    }

    fn save(path: &Path, identity: &DeviceIdentity) -> Result<(), String> {
        let mut plain = Vec::with_capacity(PLAIN_LEN);
        plain.extend_from_slice(MAGIC);
        plain.extend_from_slice(&identity.keys.x25519_secret);
        plain.extend_from_slice(&identity.keys.ed25519_seed);
        let cipher = dpapi::protect(&plain)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建同步目录失败：{e}"))?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, &cipher).map_err(|e| format!("写身份文件失败：{e}"))?;
        let f = fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("打开身份临时文件失败：{e}"))?;
        f.sync_all().map_err(|e| format!("同步身份文件失败：{e}"))?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| format!("替换身份文件失败：{e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> tempfile::TempDir {
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp");
        std::fs::create_dir_all(&base).unwrap();
        tempfile::Builder::new().prefix(tag).tempdir_in(base).unwrap()
    }

    #[test]
    fn identity_is_stable_across_loads() {
        let dir = tmp("identity-");
        let a = DeviceIdentity::load_or_create(dir.path()).unwrap();
        let b = DeviceIdentity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.device_id(), b.device_id());
        assert_eq!(a.keys.x25519_public, b.keys.x25519_public);
        assert_eq!(a.keys.ed25519_public, b.keys.ed25519_public);
    }

    #[test]
    fn identity_file_does_not_leak_secrets() {
        let dir = tmp("identity-");
        let id = DeviceIdentity::load_or_create(dir.path()).unwrap();
        let bytes = fs::read(dir.path().join("identity.bin")).unwrap();
        let x = id.keys.x25519_secret;
        let seed = id.keys.ed25519_seed;
        assert!(!bytes.windows(32).any(|w| w == x));
        assert!(!bytes.windows(32).any(|w| w == seed));
    }

    #[test]
    fn corrupt_file_is_rejected() {
        let dir = tmp("identity-");
        fs::create_dir_all(dir.path()).unwrap();
        fs::write(dir.path().join("identity.bin"), b"garbage").unwrap();
        assert!(DeviceIdentity::load_or_create(dir.path()).is_err());
    }
}