//! Windows DPAPI 薄封装：用当前用户凭据加密身份密钥。
//!
//! 设计要求「密钥进系统凭据库」：落盘的是 CryptProtectData 的密文，
//! 复制到另一台机器或另一个用户下都无法解密。

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
};

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    }
}

unsafe fn take_blob(out: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let slice = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let v = slice.to_vec();
    if !out.pbData.is_null() {
        unsafe {
            let _ = LocalFree(HLOCAL(out.pbData as *mut core::ffi::c_void));
        }
    }
    v
}

pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(plain);
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            windows::core::w!("itm-sync-identity-v1"),
            None,
            None,
            None,
            0,
            &mut output,
        )
        .map_err(|e| format!("DPAPI 加密失败：{e}"))?;
        Ok(take_blob(&output))
    }
}

pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob(cipher);
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&input, None, None, None, None, 0, &mut output)
            .map_err(|e| format!("DPAPI 解密失败：{e}"))?;
        Ok(take_blob(&output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let plain = b"\x01\x02\x03 secret material";
        let cipher = protect(plain).unwrap();
        assert_ne!(cipher.as_slice(), plain.as_slice());
        assert_eq!(unprotect(&cipher).unwrap(), plain);
    }

    #[test]
    fn wrong_blob_fails() {
        assert!(unprotect(b"not a dpapi blob").is_err());
    }
}