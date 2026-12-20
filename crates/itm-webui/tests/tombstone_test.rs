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
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";
    let up = call(&state, "POST", "/api/photo/upload", json!({
        "project": project, "month": "2026-12", "building": building,
        "files": [{"name": "tombstone-test.png", "data": png_b64}]
    }));
    assert_eq!(up["ok"], true, "上传失败: {up}");
    assert_eq!(up["data"]["saved"], 1, "应保存 1 张");

    // 删除
    let del = call(&state, "POST", "/api/photo/delete", json!({
        "project": project, "month": "2026-12", "building": building,
        "filename": "tombstone-test.png"
    }));
    assert_eq!(del["ok"], true);

    // 查 store 墓碑表：应含该照片的墓碑
    let identity = itm_sync::identity::DeviceIdentity::load_or_create(&root.join("sync")).unwrap();
    let mut store = itm_store::Store::open(&root.join("itm.db")).unwrap();
    store.enable_sync(Box::new(identity.keys.clone())).unwrap();
    let tombstones = store.photo_tombstones().unwrap();
    assert!(!tombstones.is_empty(), "删除照片后应有墓碑，否则同步会复活");
}
