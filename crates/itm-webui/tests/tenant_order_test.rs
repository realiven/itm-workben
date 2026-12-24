//! 承租单位自定义顺序回归测试：上移/下移/新增追加不能被后端 sort 回字典序。

use itm_webui::adapter::AppState;
use itm_webui::bridge::{Request, Response};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn data_dir(tag: &str) -> PathBuf {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("tenant-order-{tag}-{}-{ts}", std::process::id()))
}

fn call(state: &AppState, method: &str, path: &str, body: Value) -> Value {
    let req = Request {
        method: method.into(),
        path: path.into(),
        query: HashMap::new(),
        body,
        raw_body: Vec::new(),
    };
    let resp: Response = state.dispatch(&req).expect("API 存在");
    serde_json::from_slice(&resp.body).unwrap()
}

fn names(v: &Value) -> Vec<String> {
    v["data"]["承租单位"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

fn save_units(state: &AppState, project: &str, list: &[&str]) -> Vec<String> {
    let r = call(state, "POST", "/api/tenant/base/save", json!({
        "project": project, "data": { "承租单位": list }
    }));
    assert_eq!(r["ok"], true, "保存承租单位失败: {r}");
    names(&r)
}

#[test]
fn tenant_base_save_preserves_custom_order_and_moves() {
    let root = data_dir("order");
    {
        let state = AppState::new(root.clone());
        let c = call(&state, "POST", "/api/project/create", json!({ "name": "顺序测试项目" }));
        assert_eq!(c["ok"], true, "创建项目失败: {c}");
        let project = "顺序测试项目";

        // 1) 非字典序初始名单：原样保存并返回，绝不能被 sort() 改成字典序。
        let got = save_units(&state, project, &["蜜雪冰城", "快递站", "平价超市"]);
        assert_eq!(got, vec!["蜜雪冰城", "快递站", "平价超市"], "初始自定义顺序被后端重排了");
        let base = call(&state, "GET", "/api/tenant/base", json!({ "project": project }));
        assert_eq!(names(&base), vec!["蜜雪冰城", "快递站", "平价超市"], "读取名册顺序与保存不一致");

        // 2) 模拟点「下移」把第 1 项往下挪一位：位置必须真实改变，且月检查页同源接口同步一致。
        let moved = save_units(&state, project, &["快递站", "蜜雪冰城", "平价超市"]);
        assert_eq!(moved, vec!["快递站", "蜜雪冰城", "平价超市"], "下移后位置未生效");
        let base2 = call(&state, "GET", "/api/tenant/base", json!({ "project": project }));
        assert_eq!(names(&base2), moved, "月检查页使用的 /api/tenant/base 顺序未跟随上移下移");

        // 3) 新增单位追加在末尾，不能被插进字典序中间。
        let added = save_units(&state, project, &["快递站", "蜜雪冰城", "平价超市", "1号商铺"]);
        assert_eq!(added, vec!["快递站", "蜜雪冰城", "平价超市", "1号商铺"], "新增单位未追加到末尾");

        // 4) 保序去重 + 去首尾空格：保留第一次出现的位置，不排序。
        let dedup = save_units(&state, project, &["快递站", "蜜雪冰城", " 快递站 ", "平价超市", "1号商铺"]);
        assert_eq!(dedup, vec!["快递站", "蜜雪冰城", "平价超市", "1号商铺"], "去重不应改变原有顺序");
    }

    // 5) 重启进程（重新打开数据库）后自定义顺序仍然保持。
    let state2 = AppState::new(root.clone());
    let base = call(&state2, "GET", "/api/tenant/base", json!({ "project": "顺序测试项目" }));
    assert_eq!(names(&base), vec!["快递站", "蜜雪冰城", "平价超市", "1号商铺"], "重启后自定义顺序丢失");

    drop(state2);
    let _ = std::fs::remove_dir_all(&root);
}
