//! 测试专用临时目录。
//!
//! 单元测试以前用 `std::env::temp_dir()`，会在 Windows 临时目录里留下一堆
//! `wb_*` / `itm-*` 目录。现在统一放到项目的 `target/test-tmp/`：
//! - 本来就在 `.gitignore` 的 target 下，不会进仓库；
//! - `cargo clean` 一并清掉；
//! - 和正式运行目录完全分开，不影响用户数据。

#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, SystemTime};

pub fn temp_dir(tag: &str) -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("test-tmp");
    let _ = fs::create_dir_all(&base);
    prune_once(&base);

    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!("{tag}-{}-{stamp}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

/// 第一次创建时清掉 3 天前的旧测试目录，避免常年跑测试把磁盘堆满。
fn prune_once(base: &std::path::Path) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let Ok(rd) = fs::read_dir(base) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let old = fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .map(|d| d >= Duration::from_secs(3 * 24 * 60 * 60))
                .unwrap_or(false);
            if old && p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            }
        }
    });
}