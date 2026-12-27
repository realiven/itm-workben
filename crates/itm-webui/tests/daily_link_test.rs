//! 从每日巡检选照片关联到实测 / 承租月检：后端集成测试。
//! 覆盖：哈希不变合并不裂卡、linked 标记按目标目录隔离、跨目录删除互不误伤、
//! expect_hash 防误删、撤销本次关联、重复关联去重、路径/参数安全、任务重试补齐失败项。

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
        Self::new_project(tag, "每日巡检关联测试项目")
    }

    fn new_project(tag: &str, project_name: &str) -> Self {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("daily-link-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data").join("import")).unwrap();
        let state = AppState::new(base.join("data"));
        let mut ctx = Self { base, state: Some(state), project: project_name.to_string(), project_key: String::new(), _serial };
        let created = ctx.post("/api/project/create", json!({ "name": project_name }));
        assert_eq!(created["ok"], true, "创建测试项目失败: {created}");
        ctx.project_key = created["data"].as_str().unwrap().to_string();
        assert_eq!(ctx.post("/api/building/save", json!({
            "project": project_name, "name": "1#测试楼", "systems": ["消火栓系统"]
        }))["ok"], true);
        assert_eq!(ctx.post("/api/building/save", json!({
            "project": project_name, "name": "2#测试楼", "systems": ["消火栓系统"]
        }))["ok"], true);
        assert_eq!(ctx.post("/api/tenant/base/save", json!({
            "project": project_name, "data": { "承租单位": ["餐饮单位甲", "超市单位乙"] }
        }))["ok"], true);
        ctx
    }

    fn data_dir(&self) -> PathBuf { self.base.join("data") }

    fn call_resp(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> (u16, Value) {
        let mut q = HashMap::new();
        for (k, v) in query { q.insert(k.to_string(), v.to_string()); }
        let req = Request {
            method: method.to_string(), path: path.to_string(), query: q, body, raw_body: Vec::new(),
        };
        let resp: Response = self.state.as_ref().unwrap().dispatch(&req).expect("API 路由存在");
        let val = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        (resp.status, val)
    }

    fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
        self.call_resp(method, path, query, body).1
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Value { self.call("GET", path, query, Value::Null) }
    fn post(&self, path: &str, body: Value) -> Value { self.call("POST", path, &[], body) }

    fn local_daily_dir(&self, date: &str) -> PathBuf {
        self.data_dir().join("photos").join(&self.project_key).join(&date[..7]).join(format!("daily-{date}"))
    }

    fn daily_items(&self, date: &str, link_kind: &str, link_name: &str, month: &str) -> Value {
        self.get("/api/daily/photos", &[
            ("project", self.project.as_str()),
            ("date", date),
            ("source", "all"),
            ("link_kind", link_kind),
            ("link_month", month),
            ("building", if link_kind == "fire" { link_name } else { "" }),
            ("tenant", if link_kind == "tenant" { link_name } else { "" }),
        ])
    }

    fn upload_daily(&self, date: &str, filename: &str, seed: u8) -> Value {
        self.post("/api/daily/photo/upload", json!({
            "project": self.project, "date": date,
            "files": [{ "name": filename, "data": b64(&encode_pixels(seed, image::ImageFormat::Png)) }],
        }))
    }

    fn save_fire_record(&self, month: &str, building: &str, date: &str) -> Value {
        self.post("/api/record/save", json!({
            "project": self.project, "month": month, "building": building, "create_only": false,
            "record": {
                "日期": date, "补测日期": [], "照片": [], "处理情况": "",
                "系统": [{ "名称": "消火栓系统", "状态": "正常", "异常": [] }]
            }
        }))
    }

    fn save_tenant_visit(&self, month: &str, tenant: &str, date: &str) -> Value {
        self.post("/api/tenant/records/save", json!({
            "project": self.project, "month": month, "date": date,
            "records": {
                tenant: { "日期": date, "状态": "正常", "问题项": [], "整改建议": "", "整改建议来源": "manual" }
            }
        }))
    }

    fn start_link(&self, target_kind: &str, month: &str, target_name: &str, items: Value) -> String {
        let body = json!({
            "project": self.project, "target_kind": target_kind, "month": month,
            "building": if target_kind == "fire" { target_name } else { "" },
            "tenant": if target_kind == "tenant" { target_name } else { "" },
            "date": format!("{month}-27"), "items": items,
        });
        let r = self.post("/api/daily/link", body);
        assert_eq!(r["ok"], true, "发起关联失败: {r}");
        r["data"]["task"].as_str().unwrap().to_string()
    }

    fn wait_task(&self, task_id: &str) -> Value {
        let start = Instant::now();
        loop {
            let snap = self.get("/api/progress", &[("task", task_id)]);
            let state = snap["state"].as_str().unwrap_or("");
            if state != "running" && state != "idle" && !state.is_empty() {
                return snap;
            }
            assert!(start.elapsed() < Duration::from_secs(30), "任务超时未完成: {task_id} last={snap}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn link_and_wait(&self, target_kind: &str, month: &str, target_name: &str, items: Value) -> Value {
        let tid = self.start_link(target_kind, month, target_name, items);
        self.wait_task(&tid)
    }

    fn find_all_owner_dirs_with_file(&self, month: &str, filename: &str) -> Vec<PathBuf> {
        let parent = self.data_dir().join("photos").join(&self.project_key).join(month);
        let mut out = Vec::new();
        for entry in std::fs::read_dir(parent).ok().into_iter().flatten().flatten() {
            let p = entry.path();
            if !p.is_dir() { continue; }
            let nm = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if nm.starts_with("daily-") || nm.starts_with('.') { continue; }
            if p.join(filename).is_file() { out.push(p); }
        }
        out
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        self.state = None;
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = ((c[0] as u32) << 16) | ((*c.get(1).unwrap_or(&0) as u32) << 8) | (*c.get(2).unwrap_or(&0) as u32);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn encode_pixels(seed: u8, fmt: image::ImageFormat) -> Vec<u8> {
    let mut img = image::RgbImage::new(50, 70);
    for (x, y, px) in img.enumerate_pixels_mut() {
        *px = image::Rgb([
            seed.wrapping_add((x * 5) as u8),
            seed.wrapping_mul(3).wrapping_add((y * 7) as u8),
            ((x * y) as u8).wrapping_add(seed),
        ]);
    }
    let mut cur = std::io::Cursor::new(Vec::new());
    img.write_to(&mut cur, fmt).unwrap();
    cur.into_inner()
}

/// 从某天每日巡检接口结果里挑未关联卡片，构造关联 items（用 local 来源优先的 rel + hash）。
fn pick_unlinked_items(daily_resp: &Value, count: usize) -> Vec<Value> {
    daily_resp["data"]["items"].as_array().unwrap()
        .iter()
        .filter(|it| it["linked"] == false)
        .take(count)
        .map(|it| {
            let sources = it["sources"].as_array().unwrap();
            let local = sources.iter().find(|s| s["kind"] == "local").unwrap_or(&sources[0]);
            json!({ "rel": local["rel"], "hash": it["hash"] })
        })
        .collect()
}

#[test]
fn link_fire_keeps_hash_merges_daily_card_and_marks_linked_per_target() {
    let ctx = Ctx::new("fire-basic");
    let date = "2026-12-27";
    for (i, name) in ["巡检-01.png", "巡检-02.png", "巡检-03.png"].iter().enumerate() {
        let r = ctx.upload_daily(date, name, 10 + i as u8);
        assert_eq!(r["ok"], true, "{r}");
    }

    let before = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    assert_eq!(before["data"]["items"].as_array().unwrap().len(), 3);
    assert!(before["data"]["items"].as_array().unwrap().iter().all(|it| it["linked"] == false));
    assert!(!before["data"]["targetRel"].as_str().unwrap().is_empty());

    let selected = pick_unlinked_items(&before, 2);
    assert_eq!(selected.len(), 2);
    let snap = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(selected.clone()));
    assert_eq!(snap["state"], "done", "关联任务应成功: {snap}");
    assert_eq!(snap["kind"], "photo_link");
    assert_eq!(snap["context"]["target_kind"], "fire");
    assert_eq!(snap["context"]["building"], "1#测试楼");
    assert_eq!(snap["result"]["saved"], 2);
    assert_eq!(snap["result"]["failed"].as_array().unwrap().len(), 0);

    // 目标楼栋本月照片接口可见 2 张（实测 Word 报告/照片包/同步全部读这一目录）
    let fire_photos = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("building", "1#测试楼"),
    ]);
    assert_eq!(fire_photos["data"].as_array().unwrap().len(), 2);

    // 关键：还没点「保存实测记录」时，选择器里 linked 也必须已经是 true（按目标目录哈希集合判定）
    let pre_save = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    assert_eq!(pre_save["data"]["items"].as_array().unwrap().iter().filter(|it| it["linked"] == true).count(), 2);

    // 保存 1#测试楼当日实测记录后：每日巡检按内容哈希合并为同一张卡（仍 3 张不裂卡），并标上双来源
    assert_eq!(ctx.save_fire_record("2026-12", "1#测试楼", date)["ok"], true);
    let after = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    let items = after["data"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "关联后每日巡检不得裂成 5 张卡");
    let linked_cnt = items.iter().filter(|it| it["linked"] == true).count();
    assert_eq!(linked_cnt, 2, "保存记录后 linked 仍应为 2: {after}");
    for it in items {
        let srcs = it["sources"].as_array().unwrap();
        if it["linked"] == true {
            assert_eq!(srcs.len(), 2, "保存记录后已关联照片应有本页与实测两个来源: {it}");
            assert!(srcs.iter().any(|s| s["kind"] == "fire" && s["target"] == "1#测试楼"));
            let local_rel = srcs.iter().find(|s| s["kind"] == "local").unwrap()["rel"].as_str().unwrap();
            let fire_rel = srcs.iter().find(|s| s["kind"] == "fire").unwrap()["rel"].as_str().unwrap();
            let root = ctx.data_dir().join("photos");
            assert_eq!(std::fs::read(root.join(local_rel)).unwrap(), std::fs::read(root.join(fire_rel)).unwrap());
        } else {
            assert_eq!(srcs.len(), 1);
        }
    }

    // linked 按目标目录隔离：查 2#测试楼时全部未关联
    let other_bld = ctx.daily_items(date, "fire", "2#测试楼", "2026-12");
    assert!(other_bld["data"]["items"].as_array().unwrap().iter().all(|it| it["linked"] == false));

    // 重复关联同一批照片：自动去重跳过，不新增文件
    let snap2 = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(selected));
    assert_eq!(snap2["result"]["saved"], 0);
    assert_eq!(snap2["result"]["duplicates"], 2);
    let fire_photos2 = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("building", "1#测试楼"),
    ]);
    assert_eq!(fire_photos2["data"].as_array().unwrap().len(), 2);
}

#[test]
fn link_tenant_protects_linked_in_daily_and_source_delete_is_isolated() {
    let ctx = Ctx::new("tenant-isolate");
    let date = "2026-12-26";
    ctx.upload_daily(date, "a.png", 51);
    ctx.upload_daily(date, "b.png", 52);

    let before = ctx.daily_items(date, "tenant", "餐饮单位甲", "2026-12");
    let sel = pick_unlinked_items(&before, 2);
    let snap = ctx.link_and_wait("tenant", "2026-12", "餐饮单位甲", json!(sel));
    assert_eq!(snap["result"]["saved"], 2, "{snap}");

    let tphotos = ctx.get("/api/tenant/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("tenant", "餐饮单位甲"),
    ]);
    let names: Vec<String> = tphotos["data"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    assert_eq!(names.len(), 2);
    assert_eq!(ctx.find_all_owner_dirs_with_file("2026-12", &names[0]).len(), 1, "同一月份下该文件只应在一个单位目录出现");

    // 未保存承租记录时 linked 也已生效；保存当日承租记录后纳入当天来源并启用只读保护
    let pre_save = ctx.daily_items(date, "tenant", "餐饮单位甲", "2026-12");
    assert_eq!(pre_save["data"]["items"].as_array().unwrap().iter().filter(|it| it["linked"] == true).count(), 2);
    assert_eq!(ctx.save_tenant_visit("2026-12", "餐饮单位甲", date)["ok"], true);

    // 已关联照片在每日巡检本页按 hash 删除会被保护性拒绝（防止破坏报告原图）
    let after = ctx.daily_items(date, "tenant", "餐饮单位甲", "2026-12");
    let item0 = &after["data"]["items"].as_array().unwrap()[0];
    let h0 = item0["hash"].as_str().unwrap();
    let del_refused = ctx.post("/api/daily/photo/delete", json!({
        "project": ctx.project, "date": date, "hash": h0,
    }));
    assert_eq!(del_refused["ok"], false, "已关联实测/月检的照片在每日巡检本页不允许按 hash 删");

    // 在承租页删除其中一张关联照片 → 只删承租目录那份，每日巡检本页目录原件完好，恢复为纯本页可管理
    let del_t = ctx.post("/api/tenant/photo/delete", json!({
        "project": ctx.project, "month": "2026-12", "tenant": "餐饮单位甲", "filename": names[0],
    }));
    assert_eq!(del_t["ok"], true, "{del_t}");

    let local_dir = ctx.local_daily_dir(date);
    assert_eq!(std::fs::read_dir(&local_dir).unwrap().filter(|e| {
        let p = e.as_ref().unwrap().path();
        p.extension().map(|x| x == "jpg").unwrap_or(false)
    }).count(), 2, "承租目录删关联照片绝不能动每日巡检本页原件");

    let restored = ctx.get("/api/daily/photos", &[
        ("project", ctx.project.as_str()), ("date", date), ("source", "all"),
    ]);
    assert_eq!(restored["data"]["items"].as_array().unwrap().len(), 2, "每日巡检仍汇总 2 张");
    assert_eq!(restored["data"]["counts"]["tenant"], 1, "只剩 1 张还关联承租月检");

    // expect_hash 保护：哈希不符时拒绝删除（防撤销旧任务误删后来重传的新图）
    let wrong = ctx.post("/api/tenant/photo/delete", json!({
        "project": ctx.project, "month": "2026-12", "tenant": "餐饮单位甲",
        "filename": names[1], "expect_hash": "0".repeat(64),
    }));
    assert_eq!(wrong["ok"], false);
    assert!(wrong["error"].as_str().unwrap_or("").contains("内容已变化"), "{wrong}");

    // 用每日巡检里刚读到的真实哈希传入 expect_hash 撤销（模拟成功 toast 的「撤销本次关联」）
    let cur_items = ctx.daily_items(date, "tenant", "餐饮单位甲", "2026-12");
    let item1 = cur_items["data"]["items"].as_array().unwrap().iter()
        .find(|it| it["linked"] == true).unwrap().clone();
    let hash1 = item1["hash"].as_str().unwrap().to_string();
    let right = ctx.post("/api/tenant/photo/delete", json!({
        "project": ctx.project, "month": "2026-12", "tenant": "餐饮单位甲",
        "filename": names[1], "expect_hash": hash1,
    }));
    assert_eq!(right["ok"], true, "{right}");
}

#[test]
fn link_rejects_path_traversal_hash_mismatch_and_bad_params() {
    let ctx = Ctx::new("security");
    let date = "2026-12-25";
    ctx.upload_daily(date, "ok.png", 77);
    let before = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    let good = pick_unlinked_items(&before, 1);

    // 非 POST 写入被 405 拒绝
    let (status, _) = ctx.call_resp("PUT", "/api/daily/link", &[], json!({}));
    assert_eq!(status, 405);

    // 参数校验
    assert_eq!(ctx.post("/api/daily/link", json!({
        "project": ctx.project, "target_kind": "fire", "month": "2026-12", "building": "1#测试楼", "items": []
    }))["ok"], false);
    assert_eq!(ctx.post("/api/daily/link", json!({
        "project": ctx.project, "target_kind": "ledger", "month": "2026-12", "items": good
    }))["ok"], false);
    assert_eq!(ctx.post("/api/daily/link", json!({
        "project": ctx.project, "target_kind": "fire", "month": "bad", "building": "1#测试楼", "items": good
    }))["ok"], false);
    assert_eq!(ctx.post("/api/daily/link", json!({
        "project": ctx.project, "target_kind": "fire", "month": "2026-12", "building": "不存在楼", "items": good
    }))["ok"], false);

    // 超过单批上限拦截
    let too_many: Vec<Value> = (0..2001).map(|i| json!({ "rel": format!("x/{i}.jpg"), "hash": "" })).collect();
    assert_eq!(ctx.post("/api/daily/link", json!({
        "project": ctx.project, "target_kind": "fire", "month": "2026-12", "building": "1#测试楼", "items": too_many
    }))["ok"], false);

    // 混合恶意/异常条目：路径穿越、哈希不符、不存在的源文件进入 failed，正常那张成功
    let mut bad_items = good.clone();
    bad_items.push(json!({ "rel": "../../itm.db", "hash": "" }));
    bad_items.push(json!({ "rel": format!("{}/daily-{date}/../../../evil.jpg", ctx.project_key), "hash": "" }));
    let real_rel = good[0]["rel"].as_str().unwrap().to_string();
    bad_items.push(json!({ "rel": real_rel, "hash": "a".repeat(64) }));
    bad_items.push(json!({ "rel": format!("{}/2026-12/daily-{date}/ghost.jpg", ctx.project_key), "hash": "" }));

    let snap = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(bad_items));
    assert_eq!(snap["result"]["saved"], 1, "合法那张应成功，其余单独失败: {snap}");
    assert_eq!(snap["result"]["failed"].as_array().unwrap().len(), 4, "4 个坏条目应全部失败: {snap}");
    assert_eq!(snap["result"]["failed_items"].as_array().unwrap().len(), 4);

    // 确认 photos 根外没有任何被写入的 evil 文件，数据库文件未被破坏
    assert!(!ctx.data_dir().join("evil.jpg").exists());
    assert!(!ctx.base.join("evil.jpg").exists());
    assert!(ctx.data_dir().join("itm.db").is_file());
}

#[test]
fn link_task_retry_fills_failed_items_and_skips_already_linked() {
    let ctx = Ctx::new("retry");
    let date = "2026-12-24";
    ctx.upload_daily(date, "exists.png", 88);

    let before = ctx.daily_items(date, "fire", "2#测试楼", "2026-12");
    let mut items = pick_unlinked_items(&before, 1);
    // 构造一张稍后才上传的「尚未落盘到该路径」的源文件条目
    let missing_rel = format!("{}/2026-12/daily-{date}/later.jpg", ctx.project_key);
    let missing_hash_placeholder = "";
    items.push(json!({ "rel": missing_rel, "hash": missing_hash_placeholder }));

    // 先把 missing 对应的原图字节写到本页目录？不行，要模拟它第一次确实不存在：
    // 首次关联：exists.png 成功 1 张，later.jpg 失败 1 张 → partial（state=done 但 failed 非空）
    let first = ctx.link_and_wait("fire", "2026-12", "2#测试楼", json!(items));
    assert_eq!(first["state"], "done", "部分失败在任务结构里为 partial(done): {first}");
    assert_eq!(first["result"]["saved"], 1);
    assert_eq!(first["result"]["failed"].as_array().unwrap().len(), 1);
    let first_tid = first["task"].as_str().unwrap().to_string();

    // 现在把后来要补的那张照片放进每日巡检目录（模拟用户把漏传的补进每日巡检），拿它的实际哈希与位置
    let up = ctx.upload_daily(date, "later.png", 99);
    assert_eq!(up["ok"], true, "{up}");
    let actual_later_hash = up["data"]["saved_items"][0]["hash"].as_str().unwrap().to_string();
    let actual_later_rel = format!("{}/2026-12/daily-{date}/later.jpg", ctx.project_key);
    assert!(ctx.local_daily_dir(date).join("later.jpg").is_file());
    // 为了让一键重试的原始 retry_payload 能命中 later.jpg 且内容匹配，把刚落盘文件字节同步成原名一致的 later.jpg
    //（上传后 .jpg 就是 later.jpg，检查其哈希是否等于 actual_later_hash）
    let disk_bytes = std::fs::read(ctx.local_daily_dir(date).join("later.jpg")).unwrap();
    let blobs = itm_sync::blob::BlobStore::new(&ctx.data_dir().join("blobs")).unwrap();
    assert_eq!(blobs.put_bytes(&disk_bytes).unwrap().hash, actual_later_hash);
    let _ = missing_rel;

    // 重试使用服务端 retry_payload 里的原始 body（其中 later.jpg 的 hash 是空串，因此字节落盘后即可直接关联成功！）
    let rr = ctx.post("/api/tasks/retry", json!({ "task": first_tid }));
    assert_eq!(rr["ok"], true, "重试应成功发起: {rr}");
    let new_tid = rr["data"]["task"].as_str().unwrap().to_string();
    assert_ne!(new_tid, first_tid);
    let second = ctx.wait_task(&new_tid);
    assert_eq!(second["state"], "done", "{second}");
    assert_eq!(second["result"]["saved"], 1, "只新增上次失败的那张");
    assert_eq!(second["result"]["duplicates"], 1, "第一次已成功的那张自动去重跳过");
    assert_eq!(second["result"]["failed"].as_array().unwrap().len(), 0);
    assert!(actual_later_rel.ends_with("later.jpg"));

    // 2#测试楼目录现在恰好有 2 张照片
    let photos = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("building", "2#测试楼"),
    ]);
    assert_eq!(photos["data"].as_array().unwrap().len(), 2);

    // 关联入口本身的状态确实支持取消接口调用（空跑/完成调用幂等不报错）
    let cancel_res = ctx.post("/api/progress/cancel", json!({ "task": new_tid }));
    assert_eq!(cancel_res["ok"], true);
}

#[test]
fn link_undo_flow_with_expect_hash_matches_frontend_undo_button() {
    let ctx = Ctx::new("undo");
    let date = "2026-12-23";
    ctx.upload_daily(date, "u1.png", 31);
    ctx.upload_daily(date, "u2.png", 32);
    let before = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    let items = pick_unlinked_items(&before, 2);
    let snap = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(items));
    assert_eq!(snap["result"]["saved"], 2);

    // 模拟前端「撤销本次关联」：对 saved_items 逐个带 expect_hash 删除
    let saved_items = snap["result"]["saved_items"].as_array().unwrap().clone();
    assert_eq!(saved_items.len(), 2);
    for it in &saved_items {
        let r = ctx.post("/api/photo/delete", json!({
            "project": ctx.project, "month": "2026-12", "building": "1#测试楼",
            "filename": it["name"], "expect_hash": it["hash"],
        }));
        assert_eq!(r["ok"], true, "撤销失败: {r}");
    }
    let after_photos = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("building", "1#测试楼"),
    ]);
    assert_eq!(after_photos["data"].as_array().unwrap().len(), 0, "撤销后目标楼栋照片恢复为空");

    // 每日巡检本页原照片两张完好无损，重新可自由旋转/删除
    let after_daily = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    assert_eq!(after_daily["data"]["items"].as_array().unwrap().len(), 2);
    assert!(after_daily["data"]["items"].as_array().unwrap().iter().all(|it| it["linked"] == false));
    let h = after_daily["data"]["items"][0]["hash"].as_str().unwrap();
    let rot = ctx.post("/api/daily/photo/rotate", json!({
        "project": ctx.project, "date": date, "hash": h, "direction": "left",
    }));
    assert_eq!(rot["ok"], true, "撤销关联后每日巡检原照片应恢复可旋转: {rot}");
}

#[test]
fn relink_after_target_delete_revives_tombstone_and_restores_photo() {
    let ctx = Ctx::new("relink-tombstone");
    let date = "2026-12-22";
    ctx.upload_daily(date, "p.png", 41);
    let before = ctx.daily_items(date, "fire", "1#测试楼", "2026-12");
    let target_rel_dir = before["data"]["targetRel"].as_str().unwrap().to_string();
    let items = pick_unlinked_items(&before, 1);

    let snap1 = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(items.clone()));
    assert_eq!(snap1["result"]["saved"], 1);
    let fname = snap1["result"]["names"][0].as_str().unwrap().to_string();
    let hash = snap1["result"]["saved_items"][0]["hash"].as_str().unwrap().to_string();
    let target_rel = format!("{target_rel_dir}/{fname}");

    // 在目标楼栋删掉关联照片 → 写入 (path, hash) 删除墓碑
    let del = ctx.post("/api/photo/delete", json!({
        "project": ctx.project, "month": "2026-12", "building": "1#测试楼", "filename": fname,
    }));
    assert_eq!(del["ok"], true);
    {
        let store = itm_store::Store::open(&ctx.data_dir().join("itm.db")).unwrap();
        assert_eq!(store.has_photo_tombstone(&target_rel, &hash).unwrap(), true, "删除后应有带路径的墓碑: {target_rel}");
        assert_eq!(store.has_photo_tombstone("", &hash).unwrap(), false, "不得误写全局哈希墓碑（否则每日巡检原件会被同步杀掉）");
    }

    // 再次从每日巡检关联同一照片 → 文件恢复 + 目标位置墓碑撤销（deleted=false）
    let snap2 = ctx.link_and_wait("fire", "2026-12", "1#测试楼", json!(items));
    assert_eq!(snap2["result"]["saved"], 1, "重关联不应被目标目录历史墓碑拦截: {snap2}");
    {
        let store = itm_store::Store::open(&ctx.data_dir().join("itm.db")).unwrap();
        assert_eq!(store.has_photo_tombstone(&target_rel, &hash).unwrap(), false, "重关联后墓碑必须已撤销，防同步再删");
        assert_eq!(store.has_photo_tombstone("", &hash).unwrap(), false, "原件全局墓碑同样不能存在");
    }
    let photos = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2026-12"), ("building", "1#测试楼"),
    ]);
    assert_eq!(photos["data"].as_array().unwrap().len(), 1);
}

#[test]
fn link_cross_month_lands_in_selected_target_month_not_source_date_month() {
    let ctx = Ctx::new("cross-month");
    let src_date = "2026-12-31";
    ctx.upload_daily(src_date, "end.png", 61);
    ctx.upload_daily("2026-12-30", "other.png", 62);

    // 在 12-31 的每日巡检里挑照片，关联到「2027-01」月份的楼栋目录（跨月目标落点）
    let q = ctx.get("/api/daily/photos", &[
        ("project", ctx.project.as_str()), ("date", src_date), ("source", "all"),
        ("link_kind", "fire"), ("link_month", "2027-01"), ("building", "1#测试楼"),
    ]);
    let items = pick_unlinked_items(&q, 1);
    let snap = ctx.link_and_wait("fire", "2027-01", "1#测试楼", json!(items));
    assert_eq!(snap["result"]["saved"], 1, "{snap}");

    let jan_photos = ctx.get("/api/photos", &[
        ("project", ctx.project.as_str()), ("month", "2027-01"), ("building", "1#测试楼"),
    ]);
    assert_eq!(jan_photos["data"].as_array().unwrap().len(), 1, "必须落在 2027-01 楼栋目录");

    // 2026-12 的 1#测试楼未受影响
    let dec_q = ctx.daily_items(src_date, "fire", "1#测试楼", "2026-12");
    assert!(dec_q["data"]["items"].as_array().unwrap().iter().all(|it| it["linked"] == false));
    // 而按 2027-01 目标月查 2026-12-31 这天的照片，linked 为 true
    assert_eq!(q["data"]["items"].as_array().unwrap().len(), 1);
    let after_q = ctx.get("/api/daily/photos", &[
        ("project", ctx.project.as_str()), ("date", src_date), ("source", "all"),
        ("link_kind", "fire"), ("link_month", "2027-01"), ("building", "1#测试楼"),
    ]);
    assert_eq!(after_q["data"]["items"].as_array().unwrap().iter().filter(|it| it["linked"] == true).count(), 1);
}
