//! 每日消防巡检后端集成测试：跨源照片汇总、跨来源与无索引去重、补测跨月归属、
//! 手工隐患与台账互通及事实字段编辑、旋转/删除/清空边界、照片包导出（按日/按月/去重/竖图）、项目隔离。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(1);

// itm_view::active_project 是进程级全局静态状态；生产只有一个 AppState 由 request_lock 全局串行，
// 但 cargo test 默认在同一进程内多线程并行跑测试，多个 AppState 会互改 active_project。
// 因此本测试文件用一把静态锁让各用例串行执行（不同测试二进制属于不同进程，互不影响）。
static TEST_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Ctx {
    base: PathBuf,
    state: Option<AppState>,
    project: String,
    project_key: String,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Ctx {
    fn new(tag: &str, project_name: &str) -> Self {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let id = SEQ.fetch_add(1, Ordering::SeqCst);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("daily-{tag}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("data").join("import")).unwrap();
        let data_dir = base.join("data");
        let state = AppState::new(data_dir);
        let mut ctx = Self { base, state: Some(state), project: project_name.to_string(), project_key: String::new(), _serial };
        let created = ctx.post("/api/project/create", json!({ "name": project_name }));
        assert_eq!(created["ok"], true, "创建测试项目失败: {created}");
        ctx.project_key = created["data"].as_str().unwrap().to_string();
        // 再切回该项目（create_project 后 ensure_project 依赖项目名匹配）
        ctx.post("/api/building/save", json!({
            "project": project_name, "name": "1#测试楼", "systems": ["消火栓系统"]
        }));
        let b2 = ctx.post("/api/building/save", json!({
            "project": project_name, "name": "2#测试楼", "systems": ["消火栓系统"]
        }));
        assert_eq!(b2["ok"], true, "添加楼栋失败: {b2}");
        let t = ctx.post("/api/tenant/base/save", json!({
            "project": project_name, "data": { "承租单位": ["餐饮单位甲", "超市单位乙"] }
        }));
        assert_eq!(t["ok"], true, "添加承租单位失败: {t}");
        ctx
    }

    fn data_dir(&self) -> PathBuf {
        self.base.join("data")
    }

    fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> Value {
        let mut q = HashMap::new();
        for (k, v) in query {
            q.insert(k.to_string(), v.to_string());
        }
        let req = Request {
            method: method.to_string(),
            path: path.to_string(),
            query: q,
            body,
            raw_body: Vec::new(),
        };
        let resp: Response = self.state.as_ref().unwrap().dispatch(&req).expect("API 路由存在");
        serde_json::from_slice(&resp.body).unwrap()
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Value {
        self.call("GET", path, query, Value::Null)
    }

    fn post(&self, path: &str, body: Value) -> Value {
        self.call("POST", path, &[], body)
    }

    fn daily_photos(&self, date: &str, source: &str) -> Value {
        self.get("/api/daily/photos", &[
            ("project", self.project.as_str()),
            ("date", date),
            ("source", source),
        ])
    }

    fn upload_daily(&self, date: &str, filename: &str, b64: &str) -> Value {
        self.post("/api/daily/photo/upload", json!({
            "project": self.project, "date": date,
            "files": [{ "name": filename, "data": b64 }],
        }))
    }

    /// 上传照片到指定楼栋的实测目录（走现有上传接口）。
    fn upload_fire_photo(&self, month: &str, building: &str, filename: &str, b64: &str) -> Value {
        self.post("/api/photo/upload", json!({
            "project": self.project, "month": month, "building": building,
            "files": [{ "name": filename, "data": b64 }],
        }))
    }

    fn upload_tenant_photo(&self, month: &str, tenant: &str, filename: &str, b64: &str) -> Value {
        self.post("/api/tenant/photo/upload", json!({
            "project": self.project, "month": month, "tenant": tenant,
            "files": [{ "name": filename, "data": b64 }],
        }))
    }

    fn save_fire_record(&self, month: &str, building: &str, date: &str, extra: &[&str], desc: &str) -> Value {
        self.post("/api/record/save", json!({
            "project": self.project, "month": month, "building": building, "create_only": false,
            "record": {
                "日期": date, "补测日期": extra, "照片": [], "处理情况": "",
                "系统": [{ "名称": "消火栓系统", "状态": if desc.is_empty() { "正常" } else { "部分异常" },
                           "异常": if desc.is_empty() { json!([]) } else { json!([{ "类型": desc, "描述": desc, "id": "" }]) } }]
            }
        }))
    }

    fn save_tenant_visit(&self, month: &str, tenant: &str, date: &str, problems: &[&str]) -> Value {
        self.post("/api/tenant/records/save", json!({
            "project": self.project, "month": month, "date": date,
            "records": {
                tenant: {
                    "日期": date, "状态": if problems.is_empty() { "正常" } else { "异常" },
                    "问题项": problems, "整改建议": "按期整改", "整改建议来源": "manual"
                }
            }
        }))
    }

    fn add_manual_hazard(&self, found: &str, building: &str, desc: &str) -> Value {
        self.post("/api/ledger/save", json!({
            "project": self.project,
            "record": { "发现日期": found, "楼宇名称": building, "问题描述": desc, "备注": "", "销号日期": "", "维修人员": "" }
        }))
    }

    /// 项目在某月份目录下的非每日直传 owner 目录（楼栋/单位 UUID 目录）。
    fn owner_dirs(&self, month: &str) -> Vec<PathBuf> {
        let pid_dir = self.data_dir().join("photos").join(&self.project_key).join(month);
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(pid_dir) {
            for e in rd.flatten() {
                if !e.path().is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if !name.starts_with("daily-") && !name.starts_with('.') {
                    out.push(e.path());
                }
            }
        }
        out
    }

    fn local_daily_dir(&self, date: &str) -> PathBuf {
        self.data_dir()
            .join("photos")
            .join(&self.project_key)
            .join(&date[..7])
            .join(format!("daily-{date}"))
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        // 先释放 SQLite / 同步句柄（Windows 文件锁），再删除临时目录。
        self.state = None;
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = ((c[0] as u32) << 16)
            | ((*c.get(1).unwrap_or(&0) as u32) << 8)
            | (*c.get(2).unwrap_or(&0) as u32);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// 生成确定性像素图：width=50, height=70（竖图，上传后不自动改比例；手动旋转后变 70x50）。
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

fn png_b64(seed: u8) -> String {
    b64(&encode_pixels(seed, image::ImageFormat::Png))
}

fn bmp_b64(seed: u8) -> String {
    b64(&encode_pixels(seed, image::ImageFormat::Bmp))
}

fn ledger_rows(ctx: &Ctx) -> Vec<Value> {
    let r = ctx.get("/api/ledger", &[("project", ctx.project.as_str())]);
    assert_eq!(r["ok"], true, "{r}");
    r["data"]["记录"].as_array().unwrap().clone()
}

fn manual_ledger_rows(ctx: &Ctx) -> Vec<Value> {
    ledger_rows(ctx).into_iter().filter(|r| r["来源"] == json!("手工")).collect()
}

#[test]
fn daily_photos_aggregate_and_dedup_across_sources_and_missing_index() {
    let ctx = Ctx::new("agg", "每日聚合测试项目");
    let date = "2026-12-26";

    // 1. 当天实测和月检各传一张照片（注意：这里只传照片到楼栋/单位目录，同时保存记录日期让它们归入当天）。
    assert_eq!(ctx.upload_fire_photo("2026-12", "1#测试楼", "实测A.jpg", &png_b64(10))["ok"], true);
    assert_eq!(ctx.save_fire_record("2026-12", "1#测试楼", date, &[], "消火栓箱门变形")["ok"], true);
    assert_eq!(ctx.upload_tenant_photo("2026-12", "餐饮单位甲", "月检B.jpg", &png_b64(20))["ok"], true);
    assert_eq!(ctx.save_tenant_visit("2026-12", "餐饮单位甲", date, &["后厨灭火器过期"])["ok"], true);

    // 2. 往每日巡检上传已在实测目录里的图 A（换文件名）与已在月检目录里的图 B（PNG 换成无损 BMP 同像素）→ 全部判重跳过，不写副本。
    let dup_a = ctx.upload_daily(date, "改名重传A.png", &png_b64(10));
    assert_eq!(dup_a["ok"], true, "{dup_a}");
    assert_eq!(dup_a["data"]["saved"], json!(0));
    assert_eq!(dup_a["data"]["duplicates"], json!(1));
    assert!(dup_a["data"]["duplicate_names"][0].as_str().unwrap().contains("今日实测记录（1#测试楼）"),
        "重复提示应说明已在哪个来源: {dup_a}");

    let dup_b = ctx.upload_daily(date, "换格式B.bmp", &bmp_b64(20));
    assert_eq!(dup_b["data"]["saved"], json!(0), "同像素换无损格式也应判重: {dup_b}");
    assert_eq!(dup_b["data"]["duplicates"], json!(1));
    assert!(dup_b["data"]["duplicate_names"][0].as_str().unwrap().contains("承租月检"), "{dup_b}");

    // 本页目录此时应当完全不存在或没有图片（没写入重复副本）。
    let local_dir = ctx.local_daily_dir(date);
    let local_imgs = std::fs::read_dir(&local_dir).map(|rd| {
        rd.flatten().filter(|e| e.path().extension().map(|x| x == "jpg").unwrap_or(false)).count()
    }).unwrap_or(0);
    assert_eq!(local_imgs, 0, "重复上传的照片绝不落进本页目录");

    // 3. 本页直传一张全新图 C（横图会被自动转竖，这里用 50x70 竖图）→ 保存成功；紧接着同批/再次传同一张 → 跳过。
    let add_c = ctx.upload_daily(date, "本页新图C.png", &png_b64(30));
    assert_eq!(add_c["data"]["saved"], json!(1), "新图应落盘: {add_c}");
    let again_c = ctx.upload_daily(date, "本页新图C_再来一次.png", &png_b64(30));
    assert_eq!(again_c["data"]["saved"], json!(0));
    assert_eq!(again_c["data"]["duplicates"], json!(1));

    // 4. 汇总视图：all=3（A实测、B月检、C本页），local=1，fire=1，tenant=1。
    let all = ctx.daily_photos(date, "all");
    assert_eq!(all["ok"], true, "{all}");
    assert_eq!(all["data"]["items"].as_array().unwrap().len(), 3, "{all}");
    assert_eq!(all["data"]["counts"]["all"], json!(3));
    assert_eq!(all["data"]["counts"]["local"], json!(1));
    assert_eq!(all["data"]["counts"]["fire"], json!(1));
    assert_eq!(all["data"]["counts"]["tenant"], json!(1));
    // 本页上传的照片 rel 位于 daily-YYYY-MM-DD 目录。
    let local_item = all["data"]["items"].as_array().unwrap().iter()
        .find(|it| it["sources"].as_array().unwrap().iter().any(|s| s["kind"] == json!("local")))
        .unwrap();
    assert!(local_item["rel"].as_str().unwrap().contains(&format!("/daily-{date}/")));

    // 5. 人为把月检的图 B 拷进本页目录但不写索引（模拟备份恢复/同步带来的重复副本）：
    //    a) 汇总仍合并为 3 张卡（同哈希合并，sources 标齐两处）；
    //    b) 用图 B 再上传仍判重（证明本页无索引磁盘文件也参与去重兜底）；
    //    c) 删掉月检目录的 .photo-index.json，图 B 依然因无索引兜底被识别、上传仍判重。
    let local_files: Vec<PathBuf> = std::fs::read_dir(&local_dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().map(|x| x == "jpg").unwrap_or(false)).collect();
    assert_eq!(local_files.len(), 1);
    let other_dirs = ctx.owner_dirs("2026-12");
    assert_eq!(other_dirs.len(), 2);
    // 找到月检单位目录（里面有 2 张以下文件？上传时各自目录只有 1 张，按 .photo-index.json 里 hash 区分太繁，直接找不是 local_dir 且文件名不是 local_files[0] 的目录）。
    let tenant_dir = other_dirs.iter().find(|d| {
        std::fs::read_dir(d).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("月检B"))
    }).expect("找到月检B所在目录").clone();
    std::fs::copy(tenant_dir.join("月检B.jpg"), local_dir.join("手工拷入B副本.jpg")).unwrap();
    // 删掉月检目录索引，模拟索引缺失。
    let _ = std::fs::remove_file(tenant_dir.join(".photo-index.json"));

    let merged = ctx.daily_photos(date, "all");
    assert_eq!(merged["data"]["items"].as_array().unwrap().len(), 3, "同内容跨目录只能显示一张卡: {merged}");
    assert_eq!(merged["data"]["counts"]["local"], json!(2), "含本页来源的卡有 C 和 B 两张");
    assert_eq!(merged["data"]["counts"]["tenant"], json!(1));

    let dup_b_noidx = ctx.upload_daily(date, "无索引环境再传B.png", &png_b64(20));
    assert_eq!(dup_b_noidx["data"]["saved"], json!(0), "索引缺失也必须跨源判重: {dup_b_noidx}");
    assert_eq!(dup_b_noidx["data"]["duplicates"], json!(1));

    // 来源筛选接口返回条数与 counts 严格一致。
    for kind in ["local", "fire", "tenant"] {
        let r = ctx.daily_photos(date, kind);
        let n = r["data"]["items"].as_array().unwrap().len() as u64;
        assert_eq!(n, r["data"]["counts"][kind].as_u64().unwrap(), "来源 {kind} 筛选条数与计数一致");
        for it in r["data"]["items"].as_array().unwrap() {
            assert!(it["sources"].as_array().unwrap().iter().any(|s| s["kind"] == json!(kind)));
        }
    }
}

#[test]
fn daily_extra_dates_cross_month_belongs_to_real_test_date() {
    let ctx = Ctx::new("extra", "补测日期测试项目");
    // 实测记录主月份 2026-11、主日期 2026-11-28，补测日期含 2026-12-03。
    assert_eq!(ctx.upload_fire_photo("2026-11", "1#测试楼", "补测照片.png", &png_b64(40))["ok"], true);
    let s = ctx.save_fire_record("2026-11", "1#测试楼", "2026-11-28", &["2026-12-03"], "喷淋末端压力不足");
    assert_eq!(s["ok"], true, "{s}");

    // 补测当天（跨月，2026-12-03）的每日巡检必须包含这张照片，且 rel 指向真实目录 2026-11。
    let on_extra = ctx.daily_photos("2026-12-03", "all");
    assert_eq!(on_extra["data"]["items"].as_array().unwrap().len(), 1, "补测日必须归入照片: {on_extra}");
    assert!(on_extra["data"]["items"][0]["rel"].as_str().unwrap().contains("/2026-11/"),
        "URL 必须指向源记录真实月份目录 2026-11: {on_extra}");

    // 主日期当天也应包含；其他日期（12-04）不包含。
    let on_main = ctx.daily_photos("2026-11-28", "all");
    assert_eq!(on_main["data"]["items"].as_array().unwrap().len(), 1);
    let on_other = ctx.daily_photos("2026-12-04", "all");
    assert_eq!(on_other["data"]["items"].as_array().unwrap().len(), 0);

    // 日期速览中应包含 2026-12-03 这一补测日。
    let days = on_extra["data"]["days"].as_array().unwrap();
    assert!(days.iter().any(|d| d["date"] == json!("2026-12-03")), "月份速览应含补测日期: {days:?}");
}

#[test]
fn daily_manual_hazards_shared_editable_and_isolated_from_sources() {
    let ctx = Ctx::new("hazard", "手工隐患互通测试项目");
    let date = "2026-12-26";

    // 录实测隐患与月检隐患（它们进隐患台账，来源分别为「楼栋实测」「承租单位」）。
    ctx.save_fire_record("2026-12", "1#测试楼", date, &[], "消火栓箱玻璃碎裂");
    ctx.save_tenant_visit("2026-12", "餐饮单位甲", date, &["安全出口堆放杂物"]);

    // 在「隐患台账」手动录一条（非月检非实测）→ 应进入每日巡检的隐患口径。
    let m1 = ctx.add_manual_hazard("2026-12-25", "1#测试楼", "走廊应急照明灯不亮");
    assert_eq!(m1["ok"], true, "{m1}");
    // 在「每日巡检」录一条（同一接口动作）→ 隐患台账立即可见。
    let m2 = ctx.add_manual_hazard(date, "餐饮单位甲", "灭火器压力指针在红区");
    assert_eq!(m2["ok"], true, "{m2}");

    let all_rows = ledger_rows(&ctx);
    let manual = manual_ledger_rows(&ctx);
    assert_eq!(manual.len(), 2, "非月检非实测的隐患应恰好是这两条手工隐患: {manual:?}");
    assert!(all_rows.iter().any(|r| r["来源"] == json!("楼栋实测") && r["问题描述"] == json!("消火栓箱玻璃碎裂")));
    assert!(all_rows.iter().any(|r| r["来源"] == json!("承租单位") && r["问题描述"] == json!("安全出口堆放杂物")));

    // 编辑手工行：改问题描述、楼宇名称、发现日期（跨月改到 2026-11），销号三字段保留；id(source_key) 不变。
    let target = manual.iter().find(|r| r["问题描述"] == json!("走廊应急照明灯不亮")).unwrap();
    let sk = target["id"].as_str().unwrap().to_string();
    // 先给它写销号三字段，确认后续改事实字段不会丢三字段。
    let pre = ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": { "id": sk, "发现日期": target["发现日期"], "楼宇名称": target["楼宇名称"],
                    "问题描述": target["问题描述"], "销号日期": "2026-12-26", "维修人员": "张三", "备注": "已换灯管" }
    }));
    assert_eq!(pre["ok"], true, "{pre}");

    let edit = ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": {
            "id": sk, "发现日期": "2026-11-20", "月份": "2026-12", "楼宇名称": "2#测试楼",
            "问题描述": "修正后的问题描述", "销号日期": "2026-12-26", "维修人员": "张三", "备注": "已换灯管"
        }
    }));
    assert_eq!(edit["ok"], true, "编辑手工行应成功: {edit}");

    // 手工重读（模拟重开软件或重载）后核对字段都真正落库且关联不丢。
    let rows_after = ledger_rows(&ctx);
    let edited = rows_after.iter().find(|r| r["id"] == json!(sk)).expect("source_key 不变");
    assert_eq!(edited["发现日期"], json!("2026-11-20"));
    assert_eq!(edited["月份"], json!("2026-11"), "月份应跟随新发现日期而非残留旧月份");
    assert_eq!(edited["楼宇名称"], json!("2#测试楼"));
    assert_eq!(edited["问题描述"], json!("修正后的问题描述"));
    assert_eq!(edited["销号日期"], json!("2026-12-26"), "已填销号日期不丢");
    assert_eq!(edited["维修人员"], json!("张三"));
    assert_eq!(edited["备注"], json!("已换灯管"));
    assert_eq!(edited["来源"], json!("手工"));

    // 非法编辑被拒绝且原数据不动：销号早于发现日期、空描述。
    let bad1 = ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": { "id": sk, "发现日期": "2026-12-27", "楼宇名称": "2#测试楼", "问题描述": "试图修改", "销号日期": "2026-12-26" }
    }));
    assert_eq!(bad1["ok"], false, "销号早于新发现日期必须拒绝: {bad1}");
    let bad2 = ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": { "id": sk, "发现日期": "2026-11-20", "楼宇名称": "2#测试楼", "问题描述": "  ", "销号日期": "" }
    }));
    assert_eq!(bad2["ok"], false, "空描述必须拒绝: {bad2}");
    assert_eq!(ledger_rows(&ctx).iter().find(|r| r["id"] == json!(sk)).unwrap()["问题描述"], json!("修正后的问题描述"));

    // 来源行（实测/月检）仍不允许改问题描述事实字段。
    let fire_row = ledger_rows(&ctx).into_iter().find(|r| r["来源"] == json!("楼栋实测")).unwrap();
    let fire_sk = fire_row["id"].as_str().unwrap().to_string();
    ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": { "id": fire_sk, "发现日期": "2026-11-20", "楼宇名称": "2#测试楼", "问题描述": "篡改实测原文", "备注": "仅备注" }
    }));
    let fire_after = ledger_rows(&ctx).into_iter().find(|r| r["id"] == json!(fire_sk)).unwrap();
    assert_eq!(fire_after["问题描述"], json!("消火栓箱玻璃碎裂"), "实测来源行原文不能被台账接口篡改");
    assert_eq!(fire_after["备注"], json!("仅备注"));
    assert_eq!(fire_after["发现日期"], json!(date));

    // 删除手工行与批量销号两边同步生效。
    let other_sk = manual.iter().find(|r| r["问题描述"] == json!("灭火器压力指针在红区")).unwrap()["id"].as_str().unwrap().to_string();
    let batch = ctx.post("/api/ledger/batch", json!({
        "project": ctx.project, "ids": [other_sk], "patch": { "销号日期": "2026-12-26", "维修人员": "李四" }
    }));
    assert_eq!(batch["ok"], true, "{batch}");
    assert!(ledger_rows(&ctx).iter().any(|r| r["id"] == json!(other_sk) && r["销号日期"] == json!("2026-12-26")));
    let del = ctx.post("/api/ledger/delete", json!({ "project": ctx.project, "ids": [sk] }));
    assert_eq!(del["ok"], true, "{del}");
    assert!(!ledger_rows(&ctx).iter().any(|r| r["id"] == json!(sk)), "手工隐患删除后两边同步消失");
}

#[test]
fn daily_manual_edit_overrides_import_baseline_without_duplicate_row() {
    let ctx = Ctx::new("baseov", "基线手工覆盖测试项目");
    // 直接往当前项目的导入基线文件写一条手工行（project 用项目 key），触发一次写操作后自动 reload。
    let import_dir = ctx.data_dir().join("import");
    let line = json!({
        "source_key": "manual:base-manual-001", "kind": "manual", "project": ctx.project_key,
        "building": "1#测试楼", "month": "2026-12", "system": "",
        "desc": "基线原始描述", "found_date": "2026-12-10"
    });
    std::fs::write(import_dir.join("ledger_manual.ndjson"), format!("{line}\n")).unwrap();
    ctx.add_manual_hazard("2026-12-11", "2#测试楼", "触发重载的临时手工行");

    let before = manual_ledger_rows(&ctx);
    let base_row = before.iter().find(|r| r["id"] == json!("manual:base-manual-001")).expect("基线手工行应加载");
    assert_eq!(base_row["问题描述"], json!("基线原始描述"));

    // 对这条基线来源的手工行做事实字段编辑（会写一条同 id 的 LedgerManual 到本机 SQLite）。
    let edit = ctx.post("/api/ledger/save", json!({
        "project": ctx.project,
        "record": {
            "id": "manual:base-manual-001", "发现日期": "2026-12-12", "楼宇名称": "2#测试楼",
            "问题描述": "基线行被本机修改后", "备注": "备注保留测试", "销号日期": "", "维修人员": ""
        }
    }));
    assert_eq!(edit["ok"], true, "编辑基线手工行失败: {edit}");

    let after = manual_ledger_rows(&ctx);
    let hits: Vec<&Value> = after.iter().filter(|r| r["id"] == json!("manual:base-manual-001")).collect();
    assert_eq!(hits.len(), 1, "基线行与本机覆盖行绝不能变成重复的两行: {hits:?}");
    assert_eq!(hits[0]["问题描述"], json!("基线行被本机修改后"));
    assert_eq!(hits[0]["楼宇名称"], json!("2#测试楼"));
    assert_eq!(hits[0]["发现日期"], json!("2026-12-12"));
    assert_eq!(hits[0]["备注"], json!("备注保留测试"));
}

#[test]
fn daily_photo_rotate_delete_and_clear_never_touch_source_unintentionally() {
    // 2026-12-26 用户新拍板口径（覆盖 v1.0.21 旧跨源联动删/转口径）：
    // 每日巡检页只能操作「未关联实测/月检、只属于本页上传」的照片；关联了实测/月检的照片去来源页操作。
    let ctx = Ctx::new("photoops", "照片旋转删除测试项目");
    let date = "2026-12-26";

    // 本页传图 X、Y；实测目录另放独有图 M；把本页 X 复制一份到实测目录形成跨源合并卡 X。
    assert_eq!(ctx.upload_daily(date, "X.png", &png_b64(50))["ok"], true);
    assert_eq!(ctx.upload_daily(date, "Y.png", &png_b64(60))["ok"], true);
    assert_eq!(ctx.upload_fire_photo("2026-12", "1#测试楼", "M.png", &png_b64(70))["ok"], true);
    ctx.save_fire_record("2026-12", "1#测试楼", date, &[], "");

    let local_dir = ctx.local_daily_dir(date);
    let local_x = std::fs::read_dir(&local_dir).unwrap().flatten()
        .map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("X")).unwrap();
    let local_y = std::fs::read_dir(&local_dir).unwrap().flatten()
        .map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("Y")).unwrap();
    let fire_dirs = ctx.owner_dirs("2026-12");
    assert_eq!(fire_dirs.len(), 1);
    let fire_dir = fire_dirs[0].clone();
    let fire_x = fire_dir.join("X-copy-from-sync.jpg");
    std::fs::copy(&local_x, &fire_x).unwrap();

    let find_hash_for = |ctx: &Ctx, prefix: &str| -> String {
        let all = ctx.daily_photos(date, "all");
        all["data"]["items"].as_array().unwrap().iter()
            .find(|it| it["name"].as_str().unwrap_or("").starts_with(prefix))
            .unwrap_or_else(|| panic!("找不到 {prefix} 照片卡"))["hash"].as_str().unwrap().to_string()
    };

    let all = ctx.daily_photos(date, "all");
    assert_eq!(all["data"]["items"].as_array().unwrap().len(), 3, "合并卡 X/Y/M 共 3 张: {all}");
    let item_x = all["data"]["items"].as_array().unwrap().iter()
        .find(|it| it["sources"].as_array().unwrap().len() == 2).expect("图 X 有两个来源").clone();
    let hash_x = item_x["hash"].as_str().unwrap().to_string();
    let fire_x_bytes_before = std::fs::read(&fire_x).unwrap();
    let local_x_bytes_before = std::fs::read(&local_x).unwrap();

    // 1) 跨源关联的 X 按 hash 旋转/删除必须被拒绝，本页和实测两处原文件均一字节不动。
    let rot_x = ctx.post("/api/daily/photo/rotate", json!({
        "project": ctx.project, "date": date, "hash": hash_x, "direction": "left"
    }));
    assert_eq!(rot_x["ok"], false, "关联实测的照片拒绝在本页旋转: {rot_x}");
    let del_x_linked = ctx.post("/api/daily/photo/delete", json!({
        "project": ctx.project, "date": date, "hash": hash_x
    }));
    assert_eq!(del_x_linked["ok"], false, "关联实测的照片拒绝在本页删除: {del_x_linked}");
    assert_eq!(std::fs::read(&fire_x).unwrap(), fire_x_bytes_before, "实测目录中的 X 未被改动");
    assert_eq!(std::fs::read(&local_x).unwrap(), local_x_bytes_before, "本页目录中已关联实测的 X 未被改动");

    // 2) 纯实测来源的照片 M：同样拒绝在本页旋转/删除。
    let hash_m = find_hash_for(&ctx, "M");
    let rot_m = ctx.post("/api/daily/photo/rotate", json!({
        "project": ctx.project, "date": date, "hash": hash_m, "direction": "right"
    }));
    assert_eq!(rot_m["ok"], false, "实测独有照片 M 拒绝在本页旋转: {rot_m}");
    let del_m = ctx.post("/api/daily/photo/delete", json!({
        "project": ctx.project, "date": date, "hash": hash_m
    }));
    assert_eq!(del_m["ok"], false, "实测独有照片 M 拒绝在本页删除: {del_m}");

    // 3) 纯本页未关联的照片 Y：允许在本页旋转（只转本页 Y 一个文件），允许删除（只删本页 Y）。
    let hash_y = find_hash_for(&ctx, "Y");
    let rot_y = ctx.post("/api/daily/photo/rotate", json!({
        "project": ctx.project, "date": date, "hash": hash_y, "direction": "left"
    }));
    assert_eq!(rot_y["ok"], true, "纯本页照片 Y 应可旋转: {rot_y}");
    assert_eq!(rot_y["data"]["rotated"], json!(1), "只旋转本页目录中的 1 个文件: {rot_y}");
    let rotated_y_bytes = std::fs::read(&local_y).unwrap();
    let img_y = image::load_from_memory(&rotated_y_bytes).unwrap();
    assert!(img_y.width() == 70 && img_y.height() == 50, "本页 Y 像素已旋转为 70x50");
    assert_eq!(std::fs::read(&fire_x).unwrap(), fire_x_bytes_before, "旋转本页 Y 不影响实测文件");

    let hash_y_rot = find_hash_for(&ctx, "Y");
    assert_ne!(hash_y_rot, hash_y);
    let del_y = ctx.post("/api/daily/photo/delete", json!({
        "project": ctx.project, "date": date, "hash": hash_y_rot
    }));
    assert_eq!(del_y["ok"], true, "纯本页旋转后的 Y 可删除: {del_y}");
    assert_eq!(del_y["data"]["deleted"], json!(1));
    assert!(!local_y.exists(), "本页 Y 文件已删除");

    // 4) 撤销上传（按 filename 精确删本页）：本页传 Z，调 filename 删除只动本页文件。
    assert_eq!(ctx.upload_daily(date, "Z.png", &png_b64(80))["data"]["saved"], json!(1));
    let del_undo = ctx.post("/api/daily/photo/delete", json!({
        "project": ctx.project, "date": date, "filename": "Z.jpg"
    }));
    assert_eq!(del_undo["ok"], true, "按文件名撤销删除应成功: {del_undo}");

    // 5) 清空本页上传：只清本页目录里剩下的 X，实测目录里的 M 和 X 拷贝都必须原封不动保留且照常显示！
    assert_eq!(ctx.daily_photos(date, "all")["data"]["localFiles"], json!(1));
    let clear = ctx.post("/api/daily/photo/clear", json!({
        "project": ctx.project, "date": date, "task": "daily-clear-test"
    }));
    assert_eq!(clear["ok"], true, "{clear}");
    assert_eq!(clear["data"]["deleted"], json!(1), "本页目录只剩 1 张可清: {clear}");
    assert_eq!(ctx.daily_photos(date, "all")["data"]["localFiles"], json!(0));
    assert_eq!(std::fs::read(&fire_x).unwrap(), fire_x_bytes_before, "实测目录中的 X 绝不被清空本页删除");
    let after_clear = ctx.daily_photos(date, "all");
    assert_eq!(after_clear["data"]["items"].as_array().unwrap().len(), 2, "清空后实测的 M 和 X 仍作为实测来源显示: {after_clear}");
    assert!(after_clear["data"]["items"].as_array().unwrap().iter().all(|it| {
        it["sources"].as_array().unwrap().iter().all(|s| s["kind"] == json!("fire"))
    }), "清空后所有显示卡片均只来自实测记录，不带本页来源");
}

#[test]
fn daily_hazard_batch_add_locks_date_dedup_and_returns_only_today() {
    let ctx = Ctx::new("batchhaz", "每日批量隐患测试项目");
    let day = "2026-12-16";
    let other_day = "2026-12-15";

    // 其他日期通过单条接口录 1 条手工隐患（模拟在隐患台账页录入）。
    assert_eq!(ctx.add_manual_hazard(other_day, "1#测试楼", "昨天录的其他日隐患")["ok"], true);
    // 当天通过台账单条接口手录 1 条（证明非本页登记但属手工且当天的也会在本日列表显示）。
    assert_eq!(ctx.add_manual_hazard(day, "2#测试楼", "台账页手录的当天隐患")["ok"], true);

    // 批量登记：3 条中 2 条有效 1 条同批重复；items 里故意塞假 found_date 也不生效，强制用顶层 date。
    let r1 = ctx.post("/api/ledger/manual/batch-add", json!({
        "project": ctx.project, "date": day,
        "items": [
            { "building": "1#测试楼", "desc": "消火栓箱被杂物遮挡", "remark": "已告知", "found_date": "2026-01-01" },
            { "building": "3#测试楼", "desc": "疏散通道堆放纸箱", "remark": "" },
            { "building": "1#测试楼", "desc": "消火栓箱被杂物遮挡", "remark": "重复项" }
        ]
    }));
    assert_eq!(r1["ok"], true, "{r1}");
    assert_eq!(r1["data"]["saved"], json!(2));
    assert_eq!(r1["data"]["skipped"], json!(1));
    let rows1 = r1["data"]["hazards"].as_array().unwrap();
    assert_eq!(rows1.len(), 3, "返回当天共 3 条（含台账页手录那条）: {rows1:?}");
    assert!(rows1.iter().all(|r| r["发现日期"] == json!(day) && r["来源"] == json!("手工")));

    // 第二次提交：1 条与已有完全相同（跨批次服务端去重跳过），1 条全新写入。
    let r2 = ctx.post("/api/ledger/manual/batch-add", json!({
        "project": ctx.project, "date": day,
        "items": [
            { "building": "1#测试楼", "desc": "消火栓箱被杂物遮挡", "remark": "换备注也不重复入库" },
            { "building": "4#测试楼", "desc": "灭火器压力不足", "remark": "" }
        ]
    }));
    assert_eq!(r2["ok"], true, "{r2}");
    assert_eq!(r2["data"]["saved"], json!(1));
    assert_eq!(r2["data"]["skipped"], json!(1));

    // 非法日期拒绝且不入库。
    let bad = ctx.post("/api/ledger/manual/batch-add", json!({
        "project": ctx.project, "date": "2026-02-30",
        "items": [{ "building": "1#测试楼", "desc": "不应入库" }]
    }));
    assert_eq!(bad["ok"], false, "非法日期整批拒绝");

    // 聚合接口一次给全：当天 hazards 只含本日手工隐患（不含昨天那条），days 每日 hazards 计数正确。
    let all = ctx.daily_photos(day, "all");
    assert_eq!(all["ok"], true, "{all}");
    let hz = all["data"]["hazards"].as_array().unwrap();
    assert_eq!(hz.len(), 4, "当天共 1 条台账手录 + 3 条批量新增 = 4 条: {hz:?}");
    assert!(hz.iter().all(|r| r["发现日期"] == json!(day) && r["来源"] == json!("手工")));
    assert!(!hz.iter().any(|r| r["问题描述"] == json!("昨天录的其他日隐患")));
    let days = all["data"]["days"].as_array().unwrap();
    let d16 = days.iter().find(|d| d["date"] == json!(day)).unwrap();
    let d15 = days.iter().find(|d| d["date"] == json!(other_day)).unwrap();
    assert_eq!(d16["hazards"], json!(4));
    assert_eq!(d15["hazards"], json!(1));
    assert_eq!(all["data"]["元数据"]["楼栋"].as_array().unwrap().is_empty(), false, "附带的元数据可供楼栋下拉候选使用");
}

fn read_zip_entries(zip_path: &Path) -> Vec<(String, Vec<u8>)> {
    let f = std::fs::File::open(zip_path).expect("打开导出 zip");
    let mut z = zip::ZipArchive::new(f).expect("解析 zip");
    let mut out = Vec::new();
    for i in 0..z.len() {
        let mut e = z.by_index(i).unwrap();
        if e.is_dir() {
            continue;
        }
        let name = e.name().to_string();
        let mut buf = Vec::new();
        e.read_to_end(&mut buf).unwrap();
        out.push((name, buf));
    }
    out
}

#[test]
fn daily_export_photo_zip_by_day_month_dedup_and_backup_kind() {
    let ctx = Ctx::new("export", "照片包导出测试项目");
    let d1 = "2026-12-25";
    let d2 = "2026-12-26";

    // d1：实测照片 E1、月检照片 T1；d2：本页上传 D2A（同时把 D2A 人为复制一份到月检目录测包内哈希去重）、实测 E2（仅在 d1? 不行，实测按月唯一目录）。
    // 注意实测按 (楼栋, 月份) 唯一，date 只有一条 r.date；给 d1 用楼栋 1#、d2 用楼栋 2#，互不干扰！
    ctx.upload_fire_photo("2026-12", "1#测试楼", "E1.png", &png_b64(101));
    ctx.save_fire_record("2026-12", "1#测试楼", d1, &[], "");
    ctx.upload_tenant_photo("2026-12", "餐饮单位甲", "T1.png", &png_b64(102));
    ctx.save_tenant_visit("2026-12", "餐饮单位甲", d1, &[]);

    ctx.upload_daily(d2, "D2A.png", &png_b64(103));
    ctx.upload_fire_photo("2026-12", "2#测试楼", "E2.png", &png_b64(104));
    ctx.save_fire_record("2026-12", "2#测试楼", d2, &[], "");
    // 人为把 d2 的本页图复制到当天实测楼栋目录（模拟跨端重复），测试包内同日按哈希去重只打 1 份。
    let local_dir2 = ctx.local_daily_dir(d2);
    let local_d2a = std::fs::read_dir(&local_dir2).unwrap().flatten()
        .map(|e| e.path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("D2A")).unwrap();
    let b2_dir = ctx.owner_dirs("2026-12").into_iter()
        .find(|d| std::fs::read_dir(d).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("E2"))).unwrap();
    std::fs::copy(&local_d2a, b2_dir.join("D2A-dup.jpg")).unwrap();

    // 1. 只导所选日期 d2（全部来源）：期望 2 张照片（D2A 去重后 1 份 + E2 一张），目录为 d2/每日巡检照片 与 d2/实测记录照片，全竖图。
    let exp_day = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "date": d2, "kind": "all", "daily_scope": "day", "task": "exp-d2-all"
    }));
    assert_eq!(exp_day["ok"], true, "按日导出失败: {exp_day}");
    assert_eq!(exp_day["data"]["photos"], json!(2), "同日跨源重复哈希只打一份: {exp_day}");
    let fname1 = exp_day["data"]["filename"].as_str().unwrap().to_string();
    assert!(fname1.contains(d2), "导出文件名应含日期: {fname1}");
    let out_dir = ctx.base.join("outputs");
    let entries1 = read_zip_entries(&out_dir.join(&fname1));
    assert_eq!(entries1.len(), 2);
    let mut has_local_dir = false;
    for (name, bytes) in &entries1 {
        assert!(name.starts_with(&format!("{d2}/")), "包内条目应在所选日期目录下: {name}");
        if name.starts_with(&format!("{d2}/每日巡检照片/")) { has_local_dir = true; }
        let im = image::load_from_memory(bytes).unwrap();
        assert!(im.height() >= im.width(), "导出照片必须全部为竖图");
    }
    assert!(has_local_dir, "本页上传的照片应打包在「每日巡检照片」目录下");
    // 无半成品 .tmp 残留。
    assert!(!std::fs::read_dir(&out_dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".tmp")));

    // 2. 导 d2 且「仅本页上传」：期望 1 张（就是本页的 D2A）。
    let exp_local = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "date": d2, "kind": "daily", "daily_scope": "day", "task": "exp-d2-local"
    }));
    assert_eq!(exp_local["ok"], true, "{exp_local}");
    assert_eq!(exp_local["data"]["photos"], json!(1));

    // 3. 导整月「全部巡检照片」：两天各 2 张 → 共 4 张，含两个日期目录；d1 含实测 E1 与月检 T1。
    let exp_month = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "date": d2, "kind": "all", "daily_scope": "month", "task": "exp-month-all"
    }));
    assert_eq!(exp_month["ok"], true, "{exp_month}");
    assert_eq!(exp_month["data"]["photos"], json!(4), "两天共 4 张去重照片: {exp_month}");
    let entries_m = read_zip_entries(&out_dir.join(exp_month["data"]["filename"].as_str().unwrap()));
    assert_eq!(entries_m.len(), 4);
    assert!(entries_m.iter().any(|(n, _)| n.starts_with(&format!("{d1}/实测记录照片/"))));
    assert!(entries_m.iter().any(|(n, _)| n.starts_with(&format!("{d1}/租赁单位检查照片/"))));
    assert!(entries_m.iter().any(|(n, _)| n.starts_with(&format!("{d2}/每日巡检照片/"))));

    // 4. 备份与恢复页原有用法（不带 daily_scope）：kind=daily 与 kind=all 都能带上每日巡检直传照片。
    let bk_daily = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "kind": "daily", "task": "exp-bk-daily"
    }));
    assert_eq!(bk_daily["ok"], true, "备份页 kind=daily 应成功: {bk_daily}");
    let e_bk_d = read_zip_entries(&out_dir.join(bk_daily["data"]["filename"].as_str().unwrap()));
    assert!(!e_bk_d.is_empty());
    assert!(e_bk_d.iter().all(|(n, _)| n.starts_with(&format!("2026-12/每日巡检照片/{d2}/")) || n.contains("/每日巡检照片/")), "kind=daily 只打包每日直传: {e_bk_d:?}");

    let bk_all = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "kind": "all", "task": "exp-bk-all"
    }));
    assert_eq!(bk_all["ok"], true, "备份页 kind=all 应成功: {bk_all}");
    let e_bk_a = read_zip_entries(&out_dir.join(bk_all["data"]["filename"].as_str().unwrap()));
    assert!(e_bk_a.iter().any(|(n, _)| n.contains("/每日巡检照片/")), "备份页「全部照片」必须包含本页直传照片");
    assert!(e_bk_a.iter().any(|(n, _)| n.contains("/实测记录照片/")));

    // 5. 无照片日期导出：明确失败且不多生 zip。
    let before_cnt = std::fs::read_dir(&out_dir).unwrap().count();
    let empty_exp = ctx.post("/api/export/photos", json!({
        "project": ctx.project, "month": "2026-12", "date": "2026-12-01", "kind": "all", "daily_scope": "day", "task": "exp-empty"
    }));
    assert_eq!(empty_exp["ok"], false, "空日期导出应报错: {empty_exp}");
    assert_eq!(std::fs::read_dir(&out_dir).unwrap().count(), before_cnt, "失败时不得留下空 zip 或临时文件");
}

#[test]
fn daily_project_isolation_and_parameter_validation() {
    let ctx_a = Ctx::new("projA", "项目甲隔离测试");
    // 同一个 AppState 上再建第二个项目 B（不新建独立 Ctx，才能验证同一进程项目切换隔离）。
    let created_b = ctx_a.post("/api/project/create", json!({ "name": "项目乙隔离测试" }));
    assert_eq!(created_b["ok"], true);
    assert_eq!(ctx_a.post("/api/building/save", json!({
        "project": "项目乙隔离测试", "name": "乙1楼", "systems": ["消火栓系统"]
    }))["ok"], true);
    let date = "2026-12-26";
    assert_eq!(ctx_a.upload_daily(date, "A项目照片.png", &png_b64(201))["data"]["saved"], json!(1));
    assert_eq!(ctx_a.add_manual_hazard(date, "1#测试楼", "A项目隐患")["ok"], true);

    // 切到项目 B 查照片：没有 A 的照片。
    let b_photos = ctx_a.get("/api/daily/photos", &[
        ("project", "项目乙隔离测试"), ("date", date), ("source", "all")
    ]);
    assert_eq!(b_photos["ok"], true, "{b_photos}");
    assert_eq!(b_photos["data"]["items"].as_array().unwrap().len(), 0, "项目 B 绝不能看到项目 A 的每日巡检照片");
    let b_manual = ctx_a.get("/api/ledger", &[("project", "项目乙隔离测试")]);
    assert!(!b_manual["data"]["记录"].as_array().unwrap().iter().any(|r| r["问题描述"] == json!("A项目隐患")));

    // 传不存在的项目名：上传、删除都必须拒绝，且不得误写进当前项目。
    let bad_proj_up = ctx_a.post("/api/daily/photo/upload", json!({
        "project": "根本不存在项目XYZ", "date": date, "files": [{ "name": "x.png", "data": png_b64(202) }]
    }));
    assert_eq!(bad_proj_up["ok"], false, "不存在的项目名上传必须拒绝: {bad_proj_up}");
    let bad_proj_del = ctx_a.post("/api/daily/photo/delete", json!({
        "project": "根本不存在项目XYZ", "date": date, "hash": "0".repeat(64)
    }));
    assert_eq!(bad_proj_del["ok"], false, "{bad_proj_del}");

    // 非法日期与路径穿越一律拒绝。
    for bad_date in ["2026-13-01", "2026-02-30", "../escape", "2026-12"] {
        assert_eq!(ctx_a.upload_daily(bad_date, "bad.png", &png_b64(203))["ok"], false, "非法日期必须拒绝: {bad_date}");
        assert_eq!(ctx_a.daily_photos(bad_date, "all")["ok"], false, "查询非法日期必须拒绝: {bad_date}");
    }
    // 非法文件名拒绝。
    let bad_name = ctx_a.post("/api/daily/photo/delete", json!({
        "project": ctx_a.project, "date": date, "filename": "../../escape.jpg"
    }));
    assert_eq!(bad_name["ok"], false, "{bad_name}");

    // 切回项目 A 仍能完整看到 A 的照片和隐患。
    let back = ctx_a.daily_photos(date, "all");
    assert_eq!(back["ok"], true);
    assert_eq!(back["data"]["items"].as_array().unwrap().len(), 1);
}
