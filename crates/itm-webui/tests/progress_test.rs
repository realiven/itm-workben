//! 进度上报验证：每个耗时操作在跑的过程中都能查到真实进度，结束后能拿到结果或可读失败原因。
//!
//! 这些测试同时守住一条设计不变量：进度查询接口不排队等全局请求锁
//! （否则耗时操作占着锁时，界面上的进度条永远不动）。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn data_dir(tag: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("progress-{}-{}", tag, std::process::id()));
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-write-test");
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["import", "photos", "blobs", "sync"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::fs::copy(src.join("itm.db"), root.join("itm.db")).unwrap();
    for e in std::fs::read_dir(src.join("import")).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), root.join("import").join(e.file_name())).unwrap();
    }
    root
}

fn call(state: &AppState, method: &str, path_with_query: &str, body: Value) -> Value {
    // 测试里的 "路径?k=v" 要拆成 path + query，dispatch 只认 query map。
    let (path, query_str) = path_with_query.split_once('?').unwrap_or((path_with_query, ""));
    let mut query = HashMap::new();
    for pair in query_str.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(k.to_string(), v.to_string());
    }
    let req = Request {
        method: method.into(),
        path: path.to_string(),
        query,
        body,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).unwrap_or_else(|| panic!("API 应存在：{path}"));
    serde_json::from_slice(&resp.body).unwrap()
}

fn progress(state: &AppState, task: &str) -> Value {
    let req = Request {
        method: "GET".into(),
        path: "/api/progress".into(),
        query: HashMap::from([("task".to_string(), task.to_string())]),
        body: Value::Null,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("进度接口存在");
    serde_json::from_slice(&resp.body).unwrap()
}

fn project_of(state: &AppState) -> String {
    call(state, "GET", "/api/projects", Value::Null)["data"][0]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn unknown_task_reports_idle() {
    let state = AppState::new(data_dir("idle"));
    let p = progress(&state, "not-a-real-task");
    assert_eq!(p["state"], "idle");
    assert_eq!(p["running"], false);
    assert!(p["details"].as_array().unwrap().is_empty());
}

/// 一键录入：结束后任务必须是 done 且带结果，不能停在运行态。
#[test]
fn batch_normal_records_reports_done_with_result() {
    let state = AppState::new(data_dir("normal"));
    let project = project_of(&state);
    let month = call(&state, "GET", &format!("/api/months?project={project}"), Value::Null)["data"][0]
        .as_str()
        .unwrap()
        .to_string();
    let buildings: Vec<String> = {
        let v = call(&state, "GET", &format!("/api/project?name={project}"), Value::Null);
        v["data"]["楼栋"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["名称"].as_str().unwrap().to_string())
            .collect()
    };
    let task = "normal-task-1";
    let r = call(
        &state,
        "POST",
        "/api/record/normal/batch",
        json!({ "project": project, "month": month, "date": "2026-12-01", "buildings": buildings, "task": task }),
    );
    assert_eq!(r["ok"], true, "{r}");
    let p = progress(&state, task);
    assert_eq!(p["state"], "done", "{p}");
    assert_eq!(p["percent"], 100);
    assert!(!p["details"].as_array().unwrap().is_empty(), "应有阶段明细");
    assert!(p["result"].is_object(), "应带回结果：{p}");
}

/// 批量删除：进度到 100%，明细说明删了多少条。
#[test]
fn ledger_delete_reports_progress() {
    let state = AppState::new(data_dir("ledger-del"));
    let project = project_of(&state);
    let ledger = call(&state, "GET", &format!("/api/ledger?project={project}"), Value::Null);
    let rows = ledger["data"]["记录"].as_array().unwrap();
    if rows.is_empty() {
        return;
    }
    // 只删手工行（来自检查记录的条目不允许删）
    let ids: Vec<String> = rows
        .iter()
        .filter(|r| r["来源"].as_str().map(|s| s == "手工").unwrap_or(false))
        .take(3)
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    if ids.is_empty() {
        return;
    }
    let task = "del-task-1";
    let r = call(
        &state,
        "POST",
        "/api/ledger/delete",
        json!({ "project": project, "ids": ids, "task": task }),
    );
    assert_eq!(r["ok"], true, "{r}");
    let p = progress(&state, task);
    assert_eq!(p["state"], "done", "{p}");
    assert_eq!(p["percent"], 100);
    assert!(
        p["phase"].as_str().unwrap_or("").contains("已删除"),
        "阶段应说明删除结果：{p}"
    );
}

/// 照片包导出：进度必须走完并带回文件名。
#[test]
fn photo_zip_export_reports_progress() {
    let state = AppState::new(data_dir("zip"));
    let project = project_of(&state);
    let months = call(&state, "GET", &format!("/api/months?project={project}"), Value::Null);
    let month = match months["data"].as_array().and_then(|a| a.first()) {
        Some(m) => m.as_str().unwrap().to_string(),
        None => return,
    };
    let task = "zip-task-1";
    let r = call(
        &state,
        "POST",
        "/api/export/photos",
        json!({ "project": project, "month": month, "kind": "all", "task": task }),
    );
    let p = progress(&state, task);
    // 没照片时导出会失败，但任务也必须落在终态并说明原因（不能静默）。
    if r["ok"].as_bool() == Some(true) {
        assert_eq!(p["state"], "done", "{p}");
        assert_eq!(p["percent"], 100);
        assert!(p["result"]["filename"].as_str().unwrap_or("").ends_with(".zip"));
    } else {
        assert_eq!(p["state"], "failed", "{p}");
        assert!(p["error"].as_str().unwrap_or("").len() > 0);
    }
}

/// 关键不变量：耗时操作占着全局请求锁时，进度查询仍能立刻返回。
/// 这是「进度条永远不动」的根因防护——进度查询必须先于锁处理。
#[test]
fn progress_query_does_not_wait_for_request_lock() {
    let state = Arc::new(AppState::new(data_dir("lockfree")));
    let project = project_of(&state);

    // 先登记一个任务，模拟"正在跑的长任务"。
    let task = "lock-task-1";
    call(
        &state,
        "POST",
        "/api/record/normal/batch",
        json!({ "project": project, "month": "2026-12", "date": "2026-12-01", "buildings": [], "task": task }),
    );

    // 在一个线程里长时间占住请求锁（直接打一个重活接口：备份打包）。
    let holder = state.clone();
    let project2 = project.clone();
    let hog = std::thread::spawn(move || {
        call(
            &holder,
            "POST",
            "/api/backup/save-to",
            json!({ "dir": "", "name": "lock-test.zip", "task": "lock-task-2", "project": project2 }),
        )
    });

    // 反复查进度：每次都必须很快返回（不能等到备份结束）。
    let start = Instant::now();
    let mut ok_reads = 0;
    while start.elapsed() < Duration::from_millis(1500) {
        let t0 = Instant::now();
        let p = progress(&state, task);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(300),
            "进度查询被阻塞了 {elapsed:?}，说明它排在请求锁后面"
        );
        assert_ne!(p["state"], "idle");
        ok_reads += 1;
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ok_reads >= 5, "应能反复读到进度");
    let _ = hog.join();
}

/// 合并楼栋：进度终态 + 结果带搬运条数。
#[test]
fn merge_reports_progress() {
    let state = AppState::new(data_dir("merge"));
    let project = project_of(&state);
    let v = call(&state, "GET", &format!("/api/project?name={project}"), Value::Null);
    let buildings: Vec<String> = v["data"]["楼栋"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["名称"].as_str().unwrap().to_string())
        .collect();
    if buildings.len() < 2 {
        return;
    }
    let task = "merge-task-1";
    let r = call(
        &state,
        "POST",
        "/api/merge",
        json!({ "project": project, "src": buildings[0], "dst": buildings[1], "months": [], "task": task }),
    );
    let p = progress(&state, task);
    if r["ok"].as_bool() == Some(true) {
        assert_eq!(p["state"], "done", "{p}");
        assert_eq!(p["percent"], 100);
        assert!(p["result"]["moved"].is_number(), "{p}");
    } else {
        assert_eq!(p["state"], "failed", "{p}");
    }
}

/// 承租单位批量保存：逐户进度，结束后 done。
#[test]
fn tenant_records_save_reports_progress() {
    let state = AppState::new(data_dir("tenant"));
    let project = project_of(&state);
    let months = call(&state, "GET", &format!("/api/tenant/months?project={project}"), Value::Null);
    let month = match months["data"].as_array().and_then(|a| a.first()) {
        Some(m) => m.as_str().unwrap().to_string(),
        None => return,
    };
    let base = call(
        &state,
        "GET",
        &format!("/api/tenant/base?project={project}"),
        Value::Null,
    );
    // /api/tenant/base 返回 {承租单位:[...], 忽略单位:{...}} 结构。
    let names: Vec<String> = base["data"]["承租单位"]
        .as_array()
        .unwrap()
        .iter()
        .take(3)
        .map(|n| n.as_str().unwrap().to_string())
        .collect();
    if names.is_empty() {
        return;
    }
    let mut records = serde_json::Map::new();
    for n in &names {
        records.insert(
            n.clone(),
            json!({ "日期": "2026-12-10", "状态": "正常", "问题项": [], "整改建议": "" }),
        );
    }
    let task = "tenant-task-1";
    let r = call(
        &state,
        "POST",
        "/api/tenant/records/save",
        json!({ "project": project, "month": month, "records": records, "task": task }),
    );
    assert_eq!(r["ok"], true, "{r}");
    let p = progress(&state, task);
    assert_eq!(p["state"], "done", "{p}");
    // 逐户明细：每家一条「✓ xxx 已保存」，而不是只给一个笼统的百分比。
    let per_tenant = p["details"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d.as_str().unwrap_or("").contains("已保存"))
        .count();
    assert_eq!(per_tenant, names.len(), "应逐户报进度：{p}");
}