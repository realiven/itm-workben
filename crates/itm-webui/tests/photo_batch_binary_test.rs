//! 回归测试：磁盘 File 二进制批次上传通道（拖拽/点选共用 `/api/photo-batch/add`）
//! - 二进制通道（main.rs 传 body=Null、raw_body=字节）带中文文件名必须正常暂存并入库落盘；
//! - 二进制通道收到 0 字节必须如实报「字节未送达」，绝不能误报「缺少批次号或照片文件名」；
//! - JSON base64 兼容通道行为保持不变；
//! - 前端嵌入资源已启用 File -> Blob 切片归一（防退回直接 xhr.send(File)）。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static SEQ: AtomicUsize = AtomicUsize::new(1);
static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Ctx {
    base: PathBuf,
    state: Option<AppState>,
    project: String,
    project_key: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Ctx {
    fn new(tag: &str) -> Self {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("photo-bin-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data").join("import")).unwrap();
        unsafe { std::env::set_var("ITM_NO_AUTODISCOVER", "1"); }
        let state = AppState::new(base.join("data"));
        let project = "二进制照片批次测试项目".to_string();
        let mut ctx = Self { base, state: Some(state), project: project.clone(), project_key: String::new(), _serial };
        let created = ctx.post("/api/project/create", json!({ "name": project }));
        assert_eq!(created["ok"], true, "创建测试项目失败: {created}");
        ctx.project_key = created["data"].as_str().unwrap().to_string();
        assert_eq!(ctx.post("/api/building/save", json!({
            "project": project, "name": "1#测试楼", "systems": ["消火栓系统"]
        }))["ok"], true);
        ctx
    }

    fn data_dir(&self) -> PathBuf { self.base.join("data") }

    fn call_full(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value, raw: Vec<u8>) -> Value {
        let mut q = HashMap::new();
        for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
        let req = Request {
            method: method.to_string(), path: path.to_string(), query: q, body, raw_body: raw,
        };
        let resp: Response = self.state.as_ref().unwrap().dispatch(&req).expect("路由存在");
        serde_json::from_slice(&resp.body).unwrap_or(Value::Null)
    }

    fn post(&self, path: &str, body: Value) -> Value { self.call_full("POST", path, &[], body, Vec::new()) }
    fn get(&self, path: &str, query: &[(&str, &str)]) -> Value { self.call_full("GET", path, query, Value::Null, Vec::new()) }

    fn begin_daily(&self, date: &str) -> String {
        let r = self.post("/api/photo-batch/begin", json!({
            "kind": "daily", "project": self.project, "date": date, "prefix": "测试批次"
        }));
        assert_eq!(r["ok"], true, "begin 失败: {r}");
        r["data"]["batch_id"].as_str().unwrap().to_string()
    }

    fn wait_task(&self, task_id: &str) -> Value {
        let start = Instant::now();
        loop {
            let snap = self.get("/api/progress", &[("task", task_id)]);
            let state = snap["state"].as_str().unwrap_or("");
            if state != "running" && state != "idle" && !state.is_empty() {
                return snap;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "任务超时未完成: {snap}");
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        self.state.take();
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn make_jpeg_bytes(rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(32, 48, image::Rgb(rgb));
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Jpeg).unwrap();
    buf.into_inner()
}

#[test]
fn binary_channel_with_query_name_and_bytes_stages_and_persists_chinese_photo() {
    let ctx = Ctx::new("ok");
    let date = "2026-12-31";
    let batch = ctx.begin_daily(date);
    let jpg = make_jpeg_bytes([210, 30, 40]);
    let expected_len = jpg.len() as u64;

    // 与 main.rs 二进制协议一致：body=Null，query 带 batch & 中文 name，raw_body 带字节
    let added = ctx.call_full(
        "POST", "/api/photo-batch/add",
        &[("batch", &batch), ("name", "现场照片甲.jpg")],
        Value::Null, jpg.clone(),
    );
    assert_eq!(added["ok"], true, "二进制暂存应成功: {added}");

    let detail = ctx.get("/api/photo-batch/detail", &[("batch", &batch)]);
    let items = detail["data"]["items"].as_array().expect("items 数组");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["orig_name"].as_str(), Some("现场照片甲.jpg"));

    let started = ctx.post("/api/photo-batch/start", json!({ "batch_id": batch }));
    assert_eq!(started["ok"], true, "start 失败: {started}");
    let task_id = started["data"]["task"].as_str().unwrap();
    let done = ctx.wait_task(task_id);
    let result = &done["result"];
    assert_eq!(result["saved"], json!(1), "入库应新增 1 张: {done}");
    assert_eq!(result["failed"].as_array().map(|a| a.len()).unwrap_or(0), 0, "不应有失败: {done}");

    // 核验磁盘上正式目录确实有落盘照片（数据不丢红线）
    let dir = ctx.data_dir().join("photos").join(&ctx.project_key).join(&date[..7]).join(format!("daily-{date}"));
    let mut found = false;
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') { continue; }
        let p = e.path();
        if p.is_file() {
            let meta = std::fs::metadata(&p).unwrap();
            assert!(meta.len() > 0 && meta.len() != expected_len - 1, "落盘照片非空");
            let bytes = std::fs::read(&p).unwrap();
            image::load_from_memory(&bytes).expect("落盘照片必须可解码");
            found = true;
        }
    }
    assert!(found, "每日巡检本页目录下应找到入库照片: {}", dir.display());
}

#[test]
fn binary_channel_empty_body_reports_byte_delivery_not_missing_filename() {
    let ctx = Ctx::new("empty");
    let batch = ctx.begin_daily("2026-12-31");

    // 复刻旧 bug 触发时的后端入参：body=Null、raw_body 为空、query 的 batch 与 name 其实都在
    let r = ctx.call_full(
        "POST", "/api/photo-batch/add",
        &[("batch", &batch), ("name", "现场照片甲.jpg")],
        Value::Null, Vec::new(),
    );
    assert_eq!(r["ok"], false, "空字节必须拒绝: {r}");
    let err = r["error"].as_str().unwrap_or("");
    assert!(err.contains("字节未送达") && err.contains("0 字节"), "空字节须报字节未送达，实际: {err}");
    assert!(!err.contains("缺少批次号或照片文件名"), "不得再把空字节误导成缺少文件名: {err}");

    // 不指定 body 键（JSON null 字段值）但走 JSON 对象分支时，仍按原契约校验缺少文件名
    let j = ctx.call_full(
        "POST", "/api/photo-batch/add",
        &[],
        json!({ "batch_id": batch, "data": "AAAA" }), Vec::new(),
    );
    assert_eq!(j["ok"], false);
    assert_eq!(j["error"].as_str(), Some("缺少批次号或照片文件名"));

    let _ = ctx.post("/api/photo-batch/discard", json!({ "batch_id": batch }));
}

#[test]
fn json_base64_branch_still_stages_bytes_normally() {
    let ctx = Ctx::new("json");
    let batch = ctx.begin_daily("2026-12-31");
    let jpg = make_jpeg_bytes([20, 90, 220]);
    let b64 = base64_encode_for_test(&jpg);
    let r = ctx.call_full(
        "POST", "/api/photo-batch/add",
        &[],
        json!({ "batch_id": batch, "name": "表单照片.jpg", "data": b64 }), Vec::new(),
    );
    assert_eq!(r["ok"], true, "JSON base64 兼容通道仍应可用: {r}");
    assert_eq!(r["data"]["staged"], json!(1));
    let _ = ctx.post("/api/photo-batch/discard", json!({ "batch_id": batch }));
}

#[test]
fn embedded_frontend_normalizes_file_to_blob_before_xhr_send() {
    let runners = include_str!("../assets/ui-task-runners.js");
    assert!(runners.contains("function normalizeBinaryBody("), "runners 必须定义 File->Blob 归一函数");
    assert!(runners.contains("xhr.send(bodyToSend)"), "xhrPostBinary 必须发送归一后的 bodyToSend 而非直接 File");
    assert!(runners.contains("postBinary('/api/photo-batch/add' + q, t.file"), "照片批次上传走统一 postBinary 管道");
    let app = include_str!("../assets/app.js");
    assert!(app.contains("window.normalizeBinaryBody(file, 'application/zip')"), "备份 zip 恢复上传同样须归一 File 为 Blob");
}

fn base64_encode_for_test(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}
