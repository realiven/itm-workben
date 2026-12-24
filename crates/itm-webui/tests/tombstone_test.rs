//! 照片墓碑验证：删除照片后 store 里有墓碑（防止同步复活）。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp").join(format!("tombstone-{}", std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    {
        for sub in ["import", "photos", "blobs", "sync"] { std::fs::create_dir_all(root.join(sub)).unwrap(); }
        std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
        for e in std::fs::read_dir(src.join("import")).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
        }
    }
    root
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request { method: method.into(), path: path.into(), query: HashMap::new(), body, raw_body: Vec::new() };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn deleting_photo_writes_tombstone() {
    let root = data_dir();
    let state = AppState::new(root.clone());
    let project = call(&state, "GET", "/api/projects", Value::Null)["data"][0].as_str().unwrap().to_string();
    let pobj = call(&state, "GET", "/api/project", json!({"name": project}));
    let building = pobj["data"]["楼栋"][0]["名称"].as_str().unwrap().to_string();

    // 上传一张测试图（1x1 png 的 base64）
    let png_b64 = valid_png_b64();
    let up = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": "2026-12", "building": building,
        "files": [{"name": "tombstone-test.png", "data": png_b64}]
    }));
    assert_eq!(up["ok"], true, "上传失败: {up}");
    assert_eq!(up["data"]["saved"], 1, "应保存 1 张，完整响应: {up}");
    // 上传统一转标准 JPEG 落盘，删除时使用后端返回的真实文件名。
    let actual_name = up["data"]["names"][0].as_str().unwrap().to_string();

    // 删除
    let del = call(&state, "POST", "/api/photo/delete", json!({
        "project": project, "month": "2026-12", "building": building,
        "filename": actual_name
    }));
    assert_eq!(del["ok"], true);

    // 查 store 墓碑表：应含该照片的墓碑
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    let tombstones = store.photo_tombstones().unwrap();
    assert!(!tombstones.is_empty(), "删除照片后应有墓碑，否则同步会复活");
}

fn valid_png_b64() -> String {
    let mut img = image::RgbImage::new(16, 16);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = image::Rgb([200, (x * 12) as u8, (y * 12) as u8]);
    }
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
    let bytes = cur.into_inner();
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = ((c[0] as u32) << 16) | ((c.get(1).copied().unwrap_or(0) as u32) << 8) | (c.get(2).copied().unwrap_or(0) as u32);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}
