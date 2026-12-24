//! 阶段 1 适配层验证：用真实数据的副本，验证启动链与核心只读 API 能正确返回数据。
//! 全程只读，不写真实数据目录。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

fn data_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.runtime/webui-test-data")
}

fn get(state: &AppState, path: &str, query: &[(&str, &str)]) -> Value {
    let mut q = HashMap::new();
    for (k, v) in query {
        q.insert(k.to_string(), v.to_string());
    }
    let req = Request {
        method: "GET".into(),
        path: path.into(),
        query: q,
        body: Value::Null, raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 应存在");
    assert_eq!(resp.status, 200, "接口 {path} 返回非 200");
    serde_json::from_slice(&resp.body).unwrap()
}

#[test]
fn startup_chain_returns_real_data() {
    let state = AppState::new(data_dir());

    // 1. 会话
    let v = get(&state, "/api/auth/auto", &[]);
    assert_eq!(v["ok"], true);
    assert!(v["data"]["token"].is_string());

    // 2. 项目列表（真实数据应有 1 个项目：亳州学院）
    let v = get(&state, "/api/projects", &[]);
    assert_eq!(v["ok"], true);
    let projects = v["data"].as_array().unwrap();
    assert!(!projects.is_empty(), "应有至少一个项目");
    let project = projects[0].as_str().unwrap();

    // 3. 项目详情（楼栋、系统、人员库）
    let v = get(&state, "/api/project", &[("name", project)]);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["项目名称"], project);
    let buildings = v["data"]["楼栋"].as_array().unwrap();
    assert_eq!(buildings.len(), 25, "应有 25 栋楼");

    // 4. 标准库
    let v = get(&state, "/api/standard", &[]);
    assert_eq!(v["ok"], true);
    assert!(v["data"].as_object().unwrap().len() >= 13);

    // 5. 词库
    let v = get(&state, "/api/tenant/library", &[]);
    assert_eq!(v["ok"], true);
    assert!(v["data"].as_array().unwrap().len() > 0);

    // 6. 版本
    let v = get(&state, "/api/version", &[]);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["data_version"], itm_store::SCHEMA_VERSION);
}

#[test]
fn read_only_pages_return_data() {
    let state = AppState::new(data_dir());
    let project = get(&state, "/api/projects", &[])["data"][0]
        .as_str()
        .unwrap()
        .to_string();

    // 首页总览：56 条巡检记录应聚合出月份
    let overview = get(&state, "/api/records/overview", &[("project", &project)]);
    assert_eq!(overview["ok"], true);
    assert!(overview["data"].as_object().unwrap().len() > 0, "应有月份数据");

    // 月份列表
    let months = get(&state, "/api/months", &[("project", &project)]);
    assert!(months["data"].as_array().unwrap().len() > 0);

    // 承租基础信息
    let base = get(&state, "/api/tenant/base", &[("project", &project)]);
    assert_eq!(base["ok"], true);
    assert_eq!(base["data"]["承租单位"].as_array().unwrap().len(), 11, "应有 11 户承租单位");

    // 台账：416 行
    let ledger = get(&state, "/api/ledger", &[("project", &project)]);
    assert_eq!(ledger["ok"], true);
    assert_eq!(ledger["data"]["记录"].as_array().unwrap().len(), 416, "应有 416 条台账");
    assert_eq!(ledger["data"]["统计"]["总数"], 416);

    // 同步状态（默认开启后台同步）
    let sync = get(&state, "/api/sync2/status", &[]);
    assert_eq!(sync["ok"], true);
    assert_eq!(sync["data"]["enabled"], true);

    // 数据目录
    let dir = get(&state, "/api/data/dir", &[]);
    assert_eq!(dir["ok"], true);
}
