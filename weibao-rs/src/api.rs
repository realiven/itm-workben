//! JSON API 路由

use crate::store::{ApiResult, AppState};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use tiny_http::Method;

/// 前端生成的导出任务 id：只允许短字母数字/下划线/短横线，避免被当任意 map key。
fn export_task_id(body_json: &Option<Value>) -> Option<&str> {
    body_json
        .as_ref()
        .and_then(|b| b.get("task"))
        .and_then(|v| v.as_str())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

pub fn dispatch(
    path: &str,
    query: &str,
    method: &Method,
    body: &[u8],
    token: Option<&str>,
    st: &AppState,
) -> (u16, String) {
    let started = std::time::Instant::now();
    let q = parse_query(query);
    let body_json: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(body).ok()
    };

    let result = match path {
        // ---------- 项目 ----------
        "/api/projects" => ApiResult::data(json!(st.list_projects())),

        "/api/project" => match q.get("name") {
            Some(name) => match st.load_project(name) {
                Ok(p) => ApiResult::data(p),
                Err(e) => ApiResult::err(e),
            },
            None => ApiResult::err("缺少 name"),
        },

        "/api/project/save" => match body_json
            .as_ref()
            .and_then(|b| b.get("name"))
            .and_then(|v| v.as_str())
        {
            Some(name) => match body_json.as_ref().and_then(|b| b.get("data")) {
                Some(data) if data.is_object() => {
                    if !st.isolated && crate::store::is_test_project_name(name) {
                        return fail("测试专用项目名不允许写入正式数据");
                    }
                    if let Some(pn) = data.get("项目名称").and_then(|v| v.as_str()) {
                        if clean_controls(pn, false).trim().chars().count() > 80 {
                            return fail("项目名称最多 80 字");
                        }
                    }
                    let _guard = st.lock_writes();
                    let old = st.load_project(name).ok();
                    let mut out = data.clone();
                    let old_names = building_names(old.as_ref());
                    let new_names = building_names(Some(&out));
                    // 忽略名单只由「忽略/恢复」接口维护。保存基础信息时以磁盘上的
                    // 最新名单为准，避免基础信息页拿着旧快照把刚做的忽略覆盖掉。
                    if let Some(disk) = old
                        .as_ref()
                        .and_then(|p| p.get(crate::store::IGNORE_BUILDINGS))
                    {
                        out[crate::store::IGNORE_BUILDINGS] = disk.clone();
                    }
                    crate::store::retain_ignored(
                        &mut out,
                        crate::store::IGNORE_BUILDINGS,
                        &new_names,
                    );
                    // 新加的楼栋在已经过去的月份里本来就不存在：自动加入那些月份的
                    // 忽略名单，当月及以后仍照常要求录入。
                    let added: Vec<String> = new_names
                        .iter()
                        .filter(|n| !old_names.contains(n))
                        .cloned()
                        .collect();
                    let mut auto_ignored = 0usize;
                    if !added.is_empty() {
                        for m in past_months(st, name, false) {
                            // 该月已经录过这栋楼的，不自动忽略：它本来就在统计里。
                            let recs = st.load_record(name, &m).unwrap_or_default();
                            let missing: Vec<String> = added
                                .iter()
                                .filter(|n| !recs.contains_key(n.as_str()))
                                .cloned()
                                .collect();
                            auto_ignored += crate::store::add_ignored_names(
                                &mut out,
                                crate::store::IGNORE_BUILDINGS,
                                &m,
                                &missing,
                            );
                        }
                    }
                    match st.save_project(name, &out) {
                        Ok(_) => {
                            log_op(
                                st,
                                &format!(
                                    "保存项目基础信息：{name}（新增楼栋 {} 栋，自动忽略历史月份 {auto_ignored} 项）",
                                    added.len()
                                ),
                            );
                            ApiResult::ok()
                        }
                        Err(e) => ApiResult::err(format!("保存失败：{e}")),
                    }
                }
                Some(_) => ApiResult::err("项目数据格式不正确（应为对象）"),
                None => ApiResult::err("缺少 data"),
            },
            None => ApiResult::err("缺少 name"),
        },

        // 台账里输入了名单外的新整改人：只把名字追加到项目「人员库」，
        // 不整份覆盖项目，避免和基础信息页正在编辑的其他字段互相打架。
        "/api/project/staff/add" => {
            let project = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let name = body_json
                .as_ref()
                .and_then(|b| b.get("name"))
                .and_then(|v| v.as_str())
                .map(|s| clean_controls(s, false).trim().to_string())
                .unwrap_or_default();
            if project.is_empty() {
                return fail("缺少 project");
            }
            if name.is_empty() {
                return fail("姓名不能为空");
            }
            if name.chars().count() > 40 {
                return fail("姓名最多 40 字");
            }
            let mut proj = match st.load_project(&project) {
                Ok(v) => v,
                Err(e) => return fail(e),
            };
            let mut staff: Vec<String> = proj
                .get("人员库")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let existed = staff.iter().any(|x| x == &name);
            if !existed {
                staff.push(name.clone());
                proj["人员库"] = json!(staff.clone());
                let _guard = st.lock_writes();
                if let Err(e) = st.save_project(&project, &proj) {
                    return fail(format!("保存整改人名单失败：{e}"));
                }
                log_op(st, &format!("新增整改人：{name}（项目：{project}）"));
            }
            ApiResult::data(json!(staff))
        }

        "/api/project/create" => match body_json
            .as_ref()
            .and_then(|b| b.get("name"))
            .and_then(|v| v.as_str())
        {
            Some(name) => {
                let name_clean = clean_controls(name, false);
                let name = name_clean.trim();
                if name.is_empty() {
                    ApiResult::err("名称不能为空")
                } else if name.chars().count() > 80 {
                    ApiResult::err("项目名称最多 80 字")
                } else if !st.isolated && crate::store::is_test_project_name(name) {
                    // 正式实例拒绝测试专用项目名；测试只能打在隔离实例上。
                    ApiResult::err("测试专用项目名不允许写入正式数据")
                } else if st.project_path(name).exists() {
                    // 文件存在但可能损坏时，也不能走“创建”把它覆盖掉。
                    ApiResult::err("该项目已存在")
                } else {
                    let data = json!({
                        "项目名称": name, "维保单位": "", "维保人员": "",
                        "技术负责人": "", "楼栋": []
                    });
                    let _guard = st.lock_writes();
                    match st.save_project(name, &data) {
                        Ok(_) => {
                            log_op(st, &format!("新建项目：{name}"));
                            ApiResult::data(json!(AppState::safe(name)))
                        }
                        Err(e) => ApiResult::err(format!("创建失败：{e}")),
                    }
                }
            }
            None => ApiResult::err("缺少 name"),
        },

        "/api/project/rename" => {
            let old = body_json
                .as_ref()
                .and_then(|b| b.get("old"))
                .and_then(|v| v.as_str());
            let new = body_json
                .as_ref()
                .and_then(|b| b.get("new"))
                .and_then(|v| v.as_str());
            match (old, new) {
                (Some(o), Some(n)) => {
                    if !st.isolated
                        && (crate::store::is_test_project_name(o)
                            || crate::store::is_test_project_name(n))
                    {
                        return fail("测试专用项目名不允许写入正式数据");
                    }
                    let _guard = st.lock_writes();
                    match st.rename_project(o, n) {
                        Ok(_) => {
                            log_op(st, &format!("重命名项目：{o} → {n}"));
                            ApiResult::data(json!(AppState::safe(n.trim())))
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/project/delete" => match body_json
            .as_ref()
            .and_then(|b| b.get("name"))
            .and_then(|v| v.as_str())
        {
            Some(name) => {
                let _guard = st.lock_writes();
                let _export_guard = st.lock_exports();
                match st.delete_project(name) {
                    Ok(msg) => {
                        log_op(st, &format!("删除项目（移入回收站）：{name}"));
                        ApiResult::data(json!(msg))
                    }
                    Err(e) => ApiResult::err(e),
                }
            }
            None => ApiResult::err("缺少 name"),
        },

        // 按月忽略楼栋 / 承租单位：只影响该月的统计和报告导出，不动任何记录。
        "/api/ignore/set" => {
            let project = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let month = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let kind = body_json
                .as_ref()
                .and_then(|b| b.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let name = body_json
                .as_ref()
                .and_then(|b| b.get("name"))
                .and_then(|v| v.as_str())
                .map(|s| clean_controls(s, false).trim().to_string())
                .unwrap_or_default();
            let ignored = body_json
                .as_ref()
                .and_then(|b| b.get("ignored"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if project.is_empty() {
                return fail("缺少 project");
            }
            if !crate::docgen::valid_month(&month) {
                return fail("月份格式不正确（应为 YYYY-MM）");
            }
            if name.is_empty() {
                return fail("名称不能为空");
            }
            if name.chars().count() > 80 {
                return fail("名称最多 80 字");
            }
            if kind != "building" && kind != "tenant" {
                return fail("类型不正确（应为 building 或 tenant）");
            }
            let _guard = st.lock_writes();
            let list = if kind == "building" {
                let mut proj = match st.load_project(&project) {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                let exists = building_names(Some(&proj)).iter().any(|n| n == &name);
                if !exists {
                    return fail("楼栋不存在（可能已从基础信息中删除）");
                }
                let list = match crate::store::set_ignored(
                    &mut proj,
                    crate::store::IGNORE_BUILDINGS,
                    &month,
                    &name,
                    ignored,
                ) {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                if let Err(e) = st.save_project(&project, &proj) {
                    return fail(format!("保存忽略名单失败：{e}"));
                }
                list
            } else {
                let mut base = match st.load_tenant_base(&project) {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                let exists = base
                    .get("承租单位")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .any(|x| x.as_str().map(str::trim) == Some(name.as_str()))
                    })
                    .unwrap_or(false);
                if !exists {
                    return fail("承租单位不存在（可能已从基础信息中删除）");
                }
                let list = match crate::store::set_ignored(
                    &mut base,
                    crate::store::IGNORE_TENANTS,
                    &month,
                    &name,
                    ignored,
                ) {
                    Ok(v) => v,
                    Err(e) => return fail(e),
                };
                if let Err(e) = st.save_tenant_base(&project, &base) {
                    return fail(format!("保存忽略名单失败：{e}"));
                }
                list
            };
            log_op(
                st,
                &format!(
                    "{}：{project} / {month} / {kind} / {name}",
                    if ignored {
                        "忽略统计项"
                    } else {
                        "恢复统计项"
                    }
                ),
            );
            ApiResult::data(json!({ "ignored": list }))
        }

        // ---------- 每月记录 ----------
        "/api/months" => match q.get("project") {
            // 只暴露合法的 YYYY-MM：历史误写入的非法月份一旦被前端选中就无法导出。
            Some(p) => ApiResult::data(json!(st
                .record_months(p)
                .into_iter()
                .filter(|m| crate::docgen::valid_month(m))
                .collect::<Vec<_>>())),
            None => ApiResult::err("缺少 project"),
        },

        // 首页看板用的汇总：一次请求拿到所有月份的「每栋楼异常数/照片数/按系统分布」。
        // 以前首页是逐月串行请求 /api/records，月份一多首屏就明显变慢。
        "/api/records/overview" => match q.get("project") {
            Some(p) => {
                let mut out = serde_json::Map::new();
                for m in st
                    .record_months(p)
                    .into_iter()
                    .filter(|m| crate::docgen::valid_month(m))
                {
                    let Ok(recs) = st.load_record(p, &m) else {
                        continue;
                    };
                    let mut month_map = serde_json::Map::new();
                    for (bname, rec) in recs {
                        let mut systems = serde_json::Map::new();
                        let mut abn = 0usize;
                        for s in rec
                            .get("系统")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let cnt = s
                                .get("异常")
                                .and_then(|v| v.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter(|x| {
                                            let t = x
                                                .get("类型")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            let d = x
                                                .get("描述")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            !(t.trim().is_empty() && d.trim().is_empty())
                                        })
                                        .count()
                                })
                                .unwrap_or(0);
                            if cnt > 0 {
                                let name = s
                                    .get("名称")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                systems.insert(name, json!(cnt));
                            }
                            abn += cnt;
                        }
                        let photos = st.list_photos(p, &m, &bname).len();
                        month_map.insert(
                            bname,
                            json!({ "abn": abn, "photos": photos, "systems": systems }),
                        );
                    }
                    out.insert(m, Value::Object(month_map));
                }
                ApiResult::data(Value::Object(out))
            }
            None => ApiResult::err("缺少 project"),
        },

        // 有照片的月份：导出中心的月份下拉要把它和记录月份合并，
        // 否则“只传了照片、没保存记录”的月份在界面上根本选不到。
        "/api/photo/months" => match q.get("project") {
            Some(p) => ApiResult::data(json!(st.photo_months(p))),
            None => ApiResult::err("缺少 project"),
        },

        "/api/records" => {
            let p = q.get("project").cloned().unwrap_or_default();
            let m = q.get("month").cloned().unwrap_or_default();
            let recs = match st.load_record(&p, &m) {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            // 附带每个楼栋的照片列表
            let mut out = serde_json::Map::new();
            for (bname, rec) in recs {
                let photos = st.list_photos(&p, &m, &bname);
                let mut v = rec.clone();
                v["_photos"] = json!(photos);
                out.insert(bname, v);
            }
            ApiResult::data(Value::Object(out))
        }

        "/api/record/save" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let building = body_json
                .as_ref()
                .and_then(|b| b.get("building"))
                .and_then(|v| v.as_str());
            let rec = body_json.as_ref().and_then(|b| b.get("record"));
            let create_only = body_json
                .as_ref()
                .and_then(|b| b.get("create_only"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match (p, m, building, rec) {
                (Some(p), Some(m), Some(b), Some(r)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    if !r.is_object() {
                        return fail("记录格式不正确");
                    }
                    if let Some(d) = r.get("日期").and_then(|v| v.as_str()) {
                        let d = clean_controls(d, false);
                        let d = d.trim();
                        if !d.is_empty() && !valid_date(d) {
                            return fail("实测日期格式不正确（应为 YYYY-MM-DD）");
                        }
                    }
                    // 补测日期（可选）：没测完过几天补测的，每个日期都要合法且不与主日期重复
                    let mut rec_norm = r.clone();
                    let main_date = rec_norm
                        .get("日期")
                        .and_then(|v| v.as_str())
                        .map(|x| x.trim())
                        .unwrap_or("")
                        .to_string();
                    if let Some(extras) = rec_norm.get_mut("补测日期") {
                        let mut cleaned: Vec<Value> = Vec::new();
                        if let Some(arr) = extras.as_array() {
                            for d in arr {
                                let s = d
                                    .as_str()
                                    .map(|x| clean_controls(x, false))
                                    .unwrap_or_default();
                                let s = s.trim();
                                if s.is_empty() {
                                    continue;
                                }
                                if !valid_date(s) {
                                    return fail(format!(
                                        "补测日期 {s} 格式不正确（应为 YYYY-MM-DD）"
                                    ));
                                }
                                if s == main_date || cleaned.iter().any(|x| x.as_str() == Some(s)) {
                                    continue;
                                }
                                cleaned.push(json!(s));
                            }
                        }
                        *extras = json!(cleaned);
                    }
                    // 状态与数据一致性兜底：有没有异常只由异常条数决定。
                    // 新前端已按此规则传状态，这里再纠正一次，旧版前端或手工调用也不会写出矛盾数据。
                    if let Some(sys) = rec_norm.get_mut("系统").and_then(|v| v.as_array_mut()) {
                        for s in sys.iter_mut() {
                            let has_abn = s
                                .get("异常")
                                .and_then(|v| v.as_array())
                                .map(|a| !a.is_empty())
                                .unwrap_or(false);
                            let want = if has_abn { "部分异常" } else { "正常" };
                            if s.get("状态").and_then(|v| v.as_str()) != Some(want) {
                                s["状态"] = json!(want);
                            }
                            // 给每条异常补稳定 id：台账按「来源ID」跟着同一行更新，
                            // 源里改描述也不会裂成新旧两行。
                            if let Some(arr) = s.get_mut("异常").and_then(|v| v.as_array_mut()) {
                                for a in arr.iter_mut() {
                                    let has_id = a
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .map(|x| !x.trim().is_empty())
                                        .unwrap_or(false);
                                    if !has_id {
                                        a["id"] = json!(crate::ledger::new_source_id());
                                    }
                                }
                            }
                        }
                    }
                    let r = &rec_norm;
                    let _guard = st.lock_writes();
                    let mut recs = match st.load_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    if create_only && recs.contains_key(b) {
                        return fail("该楼栋本月已有记录，请从列表进入编辑，避免覆盖");
                    }
                    recs.insert(b.to_string(), r.clone());
                    match st.save_record(p, m, &recs) {
                        Ok(_) => {
                            // 源记录保存后自动补台账；台账失败不影响实测记录本身。
                            if let Err(e) = crate::ledger::sync_fire_saved(st, p, m, b, r) {
                                log(st, &format!("同步隐患台账失败（{p}/{m}/{b}）：{e}"));
                            }
                            let date = r.get("日期").and_then(|v| v.as_str()).unwrap_or("—");
                            log_op(st, &format!("保存楼栋实测：{p} / {m} / {b}，日期 {date}"));
                            ApiResult::ok()
                        }
                        Err(e) => ApiResult::err(format!("保存失败：{e}")),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // 批量录入「全部系统正常」：只补本月还没录的楼栋，已有记录一律不动。
        // 用于大部分楼栋都正常的月份，省去逐栋点「新增 → 保存」。
        "/api/record/normal/batch" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let date = body_json
                .as_ref()
                .and_then(|b| b.get("date"))
                .and_then(|v| v.as_str());
            let names: Vec<String> = body_json
                .as_ref()
                .and_then(|b| b.get("buildings"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            match (p, m, date) {
                (Some(p), Some(m), Some(date)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    if !valid_date(date) {
                        return fail("实测日期格式不正确（应为 YYYY-MM-DD）");
                    }
                    if names.is_empty() {
                        return fail("没有要录入的楼栋");
                    }
                    let proj = match st.load_project(p) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    let _guard = st.lock_writes();
                    let mut recs = match st.load_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    let (created, skipped, unknown) =
                        fill_normal_records(&mut recs, &proj, &names, date);
                    if !created.is_empty() {
                        if let Err(e) = st.save_record(p, m, &recs) {
                            return fail(format!("保存失败：{e}"));
                        }
                        // 这些楼栋本月只有「正常」状态，台账里不该留有本月的异常项。
                        // 一次加载、一次保存，避免逐栋重复读写整份台账。
                        let items: Vec<(String, Value)> = created
                            .iter()
                            .filter_map(|n| recs.get(n).map(|r| (n.clone(), r.clone())))
                            .collect();
                        if let Err(e) = crate::ledger::sync_fire_batch_saved(st, p, m, &items) {
                            log(st, &format!("批量录入后同步隐患台账失败（{p}/{m}）：{e}"));
                        }
                        log_op(
                            st,
                            &format!(
                                "批量录入全部正常：{p} / {m}，新建 {} 栋",
                                created.len()
                            ),
                        );
                    }
                    ApiResult::data(json!({
                        "created": created.len(),
                        "skipped": skipped,
                        "unknown": unknown,
                    }))
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/record/delete" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let b = body_json
                .as_ref()
                .and_then(|b| b.get("building"))
                .and_then(|v| v.as_str());
            match (p, m, b) {
                (Some(p), Some(m), Some(b)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    let _guard = st.lock_writes();
                    let mut recs = match st.load_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    recs.remove(b);
                    match st.save_record(p, m, &recs) {
                        Ok(_) => {
                            // 台账是历史账，不随源记录物理删除；只标记来源已删除。
                            if let Err(e) = crate::ledger::mark_fire_source_deleted(st, p, m, b) {
                                log(st, &format!("标记台账来源删除失败（{p}/{m}/{b}）：{e}"));
                            }
                            log_op(st, &format!("删除楼栋实测：{p} / {m} / {b}"));
                            ApiResult::ok()
                        }
                        Err(e) => ApiResult::err(format!("删除失败：{e}")),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // ---------- 照片 ----------
        "/api/photos" => {
            let p = q.get("project").cloned().unwrap_or_default();
            let m = q.get("month").cloned().unwrap_or_default();
            let b = q.get("building").cloned().unwrap_or_default();
            ApiResult::data(json!(st.list_photos(&p, &m, &b)))
        }

        "/api/photo/upload" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let bld = body_json
                .as_ref()
                .and_then(|b| b.get("building"))
                .and_then(|v| v.as_str());
            let files = body_json
                .as_ref()
                .and_then(|b| b.get("files"))
                .and_then(|v| v.as_array());
            match (p, m, bld, files) {
                (Some(p), Some(m), Some(bld), Some(files)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    // 与备份/删除串行：避免备份把写到一半的照片打进去，
                    // 同时防止两个同名上传互相截断。
                    let _guard = st.lock_writes();
                    let mut n = 0;
                    // 记录实际落盘的文件名：前端「撤销本次上传」要按名字精确删除，
                    // 同名文件后端会自动加序号，不能用用户原始文件名猜。
                    let mut names = Vec::new();
                    let mut errs = Vec::new();
                    for f in files {
                        let name = f
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("photo.jpg");
                        let name = clean_controls(name, false);
                        let name = name.trim();
                        let b64 = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let ext = std::path::Path::new(name)
                            .extension()
                            .map(|e| e.to_string_lossy().to_lowercase())
                            .unwrap_or_default();
                        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
                            // 不能静默丢弃：用户选了 HEIC/GIF 却提示“已添加 0 张”会以为程序坏了
                            errs.push(format!("{name}（不支持的图片格式）"));
                            continue;
                        }
                        match base64_decode(b64) {
                            Some(bytes) if !bytes.is_empty() => {
                                if !AppState::valid_image_bytes(&bytes) {
                                    errs.push(format!("{name}（不是有效图片）"));
                                    continue;
                                }
                                match st.save_photo_bytes(p, m, bld, name, &bytes) {
                                    Ok(path) => {
                                        n += 1;
                                        if let Some(fname) = path.file_name() {
                                            names.push(fname.to_string_lossy().to_string());
                                        }
                                    }
                                    Err(_) => errs.push(name.to_string()),
                                }
                            }
                            _ => errs.push(format!("{name}（解码失败或内容为空）")),
                        }
                    }
                    if n > 0 {
                        log_op(st, &format!("上传现场照片：{p} / {m} / {bld}，共 {n} 张"));
                    }
                    if !errs.is_empty() {
                        log_warn(st, &format!("上传现场照片有失败：{}", errs.join("；")));
                    }
                    ApiResult::data(json!({"saved": n, "names": names, "failed": errs}))
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/photo/delete" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let bld = body_json
                .as_ref()
                .and_then(|b| b.get("building"))
                .and_then(|v| v.as_str());
            let f = body_json
                .as_ref()
                .and_then(|b| b.get("filename"))
                .and_then(|v| v.as_str());
            match (p, m, bld, f) {
                (Some(p), Some(m), Some(bld), Some(f)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    let _guard = st.lock_writes();
                    let _export_guard = st.lock_exports();
                    match st.delete_photo(p, m, bld, f) {
                        Ok(()) => {
                            log_op(st, &format!("删除现场照片：{p} / {m} / {bld} / {f}"));
                            ApiResult::ok()
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // 一键清空某楼栋某月的全部照片（选错楼栋时用，免得一张张点）。
        // 范围严格限定在 项目/月份/楼栋 三个参数确定的那个目录内。
        "/api/photo/clear" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let bld = body_json
                .as_ref()
                .and_then(|b| b.get("building"))
                .and_then(|v| v.as_str());
            match (p, m, bld) {
                (Some(p), Some(m), Some(bld)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    if bld.trim().is_empty() {
                        return fail("楼栋不能为空");
                    }
                    let _guard = st.lock_writes();
                    let _export_guard = st.lock_exports();
                    let n = match st.clear_photos(p, m, bld) {
                        Ok(n) => n,
                        Err(e) => return fail(e),
                    };
                    // 记录里的「照片」字段同步清掉，避免残留指向已删文件的文件名
                    let mut recs = match st.load_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    if let Some(rec) = recs.get_mut(bld) {
                        rec["照片"] = json!([]);
                        if let Err(e) = st.save_record(p, m, &recs) {
                            return fail(format!("照片已清空，但保存记录失败：{e}"));
                        }
                    }
                    log_op(st, &format!("清空现场照片：{p} / {m} / {bld}，共 {n} 张"));
                    ApiResult::data(json!({ "deleted": n }))
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // ---------- 承租单位月检查 ----------
        "/api/tenant/base" => match q.get("project") {
            Some(p) => {
                if let Err(e) = st.load_project(p) {
                    return fail(e);
                }
                match st.load_tenant_base(p) {
                    // 读取时把内置高频库合并进返回结果（只读，不写盘）：
                    // - 保留用户已有的顺序和自定义项
                    // - 只补内置库里新增、项目里还没有的条目
                    // 这样以后规则库新增短语，老项目会自动看到，不必手动“载入”。
                    Ok(v) => {
                        let library = crate::tenant_docgen::load_problem_library(st);
                        ApiResult::data(merge_builtin_problems(&v, &library))
                    }
                    Err(e) => ApiResult::err(e),
                }
            }
            None => ApiResult::err("缺少 project"),
        },

        "/api/tenant/base/save" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let data = body_json.as_ref().and_then(|b| b.get("data"));
            match (p, data) {
                (Some(p), Some(d)) if d.is_object() => {
                    if let Err(e) = st.load_project(p) {
                        return fail(e);
                    }
                    let raw_units = d
                        .get("承租单位")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let raw_problems = d
                        .get("检查问题项")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    if raw_units.len() > 300 {
                        return fail("承租单位最多 300 家");
                    }
                    if raw_problems.len() > 300 {
                        return fail("检查问题项最多 300 个");
                    }
                    for item in &raw_units {
                        if let Some(s) = item.as_str() {
                            if clean_controls(s, false).trim().chars().count() > 80 {
                                return fail(format!("承租单位名称过长（最多 80 字）：{s}"));
                            }
                        }
                    }
                    for item in &raw_problems {
                        if let Some(s) = item.as_str() {
                            if clean_controls(s, false).trim().chars().count() > 120 {
                                return fail(format!("检查问题项过长（最多 120 字）：{s}"));
                            }
                        }
                    }
                    let units = sanitize_string_list(d.get("承租单位"), 300, 80);
                    for i in 0..units.len() {
                        for j in (i + 1)..units.len() {
                            if AppState::safe(&units[i]) == AppState::safe(&units[j]) {
                                return fail(format!(
                                    "「{}」和「{}」会映射到同一照片目录，请修改名称",
                                    units[i], units[j]
                                ));
                            }
                        }
                    }
                    let _guard = st.lock_writes();
                    let old_base = match st.load_tenant_base(p) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    // 基础信息页已不再维护「检查问题项」；未传该字段时保留历史值，
                    // 避免用户保存承租单位时把旧数据清空。
                    let problems = if d.get("检查问题项").is_some() {
                        sanitize_string_list(d.get("检查问题项"), 300, 120)
                    } else {
                        sanitize_string_list(old_base.get("检查问题项"), 300, 120)
                    };
                    // 忽略名单只由「忽略/恢复」接口维护；这里以磁盘上的最新名单为准。
                    // 注意：store 里的名单函数都以「整个基础数据对象」为根，
                    // 所以先放进 holder，最后再取出来写回 value，避免多包一层。
                    let mut holder = json!({});
                    holder[crate::store::IGNORE_TENANTS] = old_base
                        .get(crate::store::IGNORE_TENANTS)
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    crate::store::retain_ignored(&mut holder, crate::store::IGNORE_TENANTS, &units);
                    let old_units = sanitize_string_list(old_base.get("承租单位"), 300, 80);
                    let added: Vec<String> = units
                        .iter()
                        .filter(|n| !old_units.contains(n))
                        .cloned()
                        .collect();
                    // 新加的承租单位在已经过去的月份里本来就不存在，自动忽略，
                    // 避免选到历史月份时被算成“未检查”。当月及以后照常显示。
                    let mut auto_ignored = 0usize;
                    if !added.is_empty() {
                        for m in past_months(st, p, true) {
                            // 该月已经检查过这家单位的，不自动忽略：历史记录照常统计。
                            let recs = st.load_tenant_record(p, &m).unwrap_or_default();
                            let missing: Vec<String> = added
                                .iter()
                                .filter(|n| !recs.contains_key(n.as_str()))
                                .cloned()
                                .collect();
                            auto_ignored += crate::store::add_ignored_names(
                                &mut holder,
                                crate::store::IGNORE_TENANTS,
                                &m,
                                &missing,
                            );
                        }
                    }
                    let mut value = json!({
                        "承租单位": units,
                        "检查问题项": problems,
                    });
                    value[crate::store::IGNORE_TENANTS] = holder
                        .get(crate::store::IGNORE_TENANTS)
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    match st.save_tenant_base(p, &value) {
                        Ok(_) => {
                            let n_units = value
                                .get("承租单位")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            let n_problems = value
                                .get("检查问题项")
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                                .unwrap_or(0);
                            log_op(
                                st,
                                &format!(
                                    "保存承租单位基础信息：{p}，单位 {n_units} 家，问题项 {n_problems} 条（新增 {} 家，自动忽略历史月份 {auto_ignored} 项）",
                                    added.len()
                                ),
                            );
                            ApiResult::data(value)
                        }
                        Err(e) => ApiResult::err(format!("保存失败：{e}")),
                    }
                }
                (Some(_), Some(_)) => ApiResult::err("数据格式不正确（应为对象）"),
                _ => ApiResult::err("缺少参数"),
            }
        }

        // ---------- 隐患规则库（短语 + 默认整改建议） ----------
        "/api/tenant/library" => {
            let lib = crate::tenant_docgen::load_problem_library(st);
            ApiResult::data(json!(lib
                .iter()
                .map(|(phrase, advice)| json!([phrase, advice]))
                .collect::<Vec<_>>()))
        }

        "/api/tenant/library/save" => {
            let value = match body_json.as_ref() {
                Some(v) if v.is_array() => v,
                Some(v) => v.get("rules").or_else(|| v.get("library")).unwrap_or(v),
                None => return fail("缺少词库数据"),
            };
            let _guard = st.lock_writes();
            match crate::tenant_docgen::save_problem_library(st, value) {
                Ok(items) => ApiResult::data(json!(items
                    .iter()
                    .map(|(phrase, advice)| json!([phrase, advice]))
                    .collect::<Vec<_>>())),
                Err(e) => ApiResult::err(e),
            }
        }

        // ---------- 备注快捷常用语库（隐患台账备注用，全局共用） ----------
        "/api/note/library" => ApiResult::data(json!(crate::tenant_docgen::load_note_library(st))),

        "/api/note/library/save" => {
            let value = match body_json.as_ref() {
                Some(v) if v.is_array() => v,
                Some(v) => v.get("notes").or_else(|| v.get("library")).unwrap_or(v),
                None => return fail("缺少备注库数据"),
            };
            let _guard = st.lock_writes();
            match crate::tenant_docgen::save_note_library(st, value) {
                Ok(items) => ApiResult::data(json!(items)),
                Err(e) => ApiResult::err(e),
            }
        }

        "/api/tenant/rename" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let old = body_json
                .as_ref()
                .and_then(|b| b.get("old"))
                .and_then(|v| v.as_str());
            let new = body_json
                .as_ref()
                .and_then(|b| b.get("new"))
                .and_then(|v| v.as_str());
            match (p, old, new) {
                (Some(p), Some(o), Some(n)) => {
                    let old_clean = clean_controls(o, false);
                    let new_clean = clean_controls(n, false);
                    let _guard = st.lock_writes();
                    let _export_guard = st.lock_exports();
                    match st.rename_tenant(p, old_clean.trim(), new_clean.trim()) {
                        Ok(name) => {
                            // 台账跟随改名：先把旧名字的来源行改成新名字，
                            // 再逐月同步；否则按「来源ID+楼栋+月份」匹配会
                            // 把旧行当成已删除、新名字全部重新建一行。
                            if let Err(e) =
                                crate::ledger::rename_tenant_entries(st, p, old_clean.trim(), &name)
                            {
                                log(st, &format!("台账跟随承租单位改名失败（{p}/{name}）：{e}"));
                            }
                            for m in st.tenant_record_months(p) {
                                if let Ok(recs) = st.load_tenant_record(p, &m) {
                                    if let Some(rec) = recs.get(&name) {
                                        if let Err(e) =
                                            crate::ledger::sync_tenant_saved(st, p, &m, &name, rec)
                                        {
                                            log(
                                                st,
                                                &format!("同步隐患台账失败（{p}/{m}/{name}）：{e}"),
                                            );
                                        }
                                    }
                                }
                            }
                            log_op(st, &format!("重命名承租单位：{p}，{old_clean} → {name}"));
                            ApiResult::data(json!(name))
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/tenant/months" => match q.get("project") {
            Some(p) => ApiResult::data(json!(st
                .tenant_record_months(p)
                .into_iter()
                .filter(|m| crate::docgen::valid_month(m))
                .collect::<Vec<_>>())),
            None => ApiResult::err("缺少 project"),
        },

        "/api/tenant/records" => {
            let p = q.get("project").cloned().unwrap_or_default();
            let m = q.get("month").cloned().unwrap_or_default();
            if !crate::docgen::valid_month(&m) {
                return fail("月份格式不正确（应为 YYYY-MM）");
            }
            if let Err(e) = st.load_project(&p) {
                return fail(e);
            }
            let recs = match st.load_tenant_record(&p, &m) {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            let mut out = serde_json::Map::new();
            for (name, rec) in recs {
                let photos = st.list_tenant_photos(&p, &m, &name);
                let mut v = rec.clone();
                v["_photos"] = json!(photos);
                out.insert(name, v);
            }
            ApiResult::data(Value::Object(out))
        }

        "/api/tenant/records/save" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            // 顶部批量日期；每户记录可带自己的「日期」覆盖它。
            let default_date_raw = body_json
                .as_ref()
                .and_then(|b| b.get("date"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let default_date = clean_controls(default_date_raw, false);
            let default_date = default_date.trim();
            let records = body_json
                .as_ref()
                .and_then(|b| b.get("records"))
                .and_then(|v| v.as_object());
            match (p, m, records) {
                (Some(p), Some(m), Some(records)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    if !default_date.is_empty() && !valid_date(default_date) {
                        return fail("检查日期格式不正确（应为 YYYY-MM-DD）");
                    }
                    if let Err(e) = st.load_project(p) {
                        return fail(e);
                    }
                    let base = match st.load_tenant_base(p) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    let base_units: Vec<String> = base
                        .get("承租单位")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str())
                                .map(|s| s.trim().to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    let existing = match st.load_tenant_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    let mut incoming = serde_json::Map::new();
                    for (name, rec) in records {
                        let name_clean = clean_controls(name, false);
                        let name = name_clean.trim();
                        if name.is_empty() {
                            continue;
                        }
                        if name.chars().count() > 80 {
                            return fail(format!("承租单位名称过长：{name}"));
                        }
                        if !base_units.iter().any(|x| x == name) && !existing.contains_key(name) {
                            return fail(format!("「{name}」不在承租单位基础信息中"));
                        }
                        if !rec.is_object() {
                            return fail(format!("「{name}」的记录格式不正确"));
                        }
                        let status =
                            match rec.get("状态").and_then(|v| v.as_str()).unwrap_or("未检查")
                            {
                                "异常" | "有问题" => "异常",
                                "正常" => "正常",
                                _ => "未检查",
                            };
                        let raw_problems = rec
                            .get("问题项")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        if raw_problems.len() > 50 {
                            return fail(format!("「{name}」的问题项最多 50 个"));
                        }
                        for item in &raw_problems {
                            if let Some(s) = item.as_str() {
                                if clean_controls(s, false).trim().chars().count() > 300 {
                                    return fail(format!("「{name}」的问题项过长（最多 300 字）"));
                                }
                            }
                        }
                        let mut problems = sanitize_string_list(rec.get("问题项"), 50, 300);
                        if status != "异常" {
                            problems.clear();
                        }
                        // 问题项的稳定 id：按文本对齐复用旧 id，新问题补新 id。
                        // 台账用「来源ID」引用它们，问题文本改了也能对上同一行。
                        let mut problem_ids: Vec<String> = Vec::new();
                        {
                            let prev_problems = existing
                                .get(name)
                                .and_then(|r| r.get("问题项"))
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let prev_ids = existing
                                .get(name)
                                .and_then(|r| r.get("问题项ID"))
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let mut used = vec![false; prev_problems.len()];
                            for p in &problems {
                                let mut reuse: Option<String> = None;
                                for (i, old) in prev_problems.iter().enumerate() {
                                    if used[i] {
                                        continue;
                                    }
                                    if old.as_str().map(|s| s.trim()) == Some(p.as_str()) {
                                        used[i] = true;
                                        reuse = prev_ids
                                            .get(i)
                                            .and_then(|v| v.as_str())
                                            .filter(|s| !s.trim().is_empty())
                                            .map(|s| s.to_string());
                                        break;
                                    }
                                }
                                problem_ids
                                    .push(reuse.unwrap_or_else(crate::ledger::new_source_id));
                            }
                        }
                        // 检查日期可逐户填写，也可留空；没带日期时沿用批量日期。
                        let rec_date_raw = rec
                            .get("日期")
                            .and_then(|v| v.as_str())
                            .unwrap_or(default_date);
                        let rec_date = clean_controls(rec_date_raw, false);
                        let rec_date = rec_date.trim();
                        if !rec_date.is_empty() && !valid_date(rec_date) {
                            return fail(format!(
                                "「{name}」的检查日期格式不正确（应为 YYYY-MM-DD）"
                            ));
                        }
                        let rec_date = if status == "未检查" {
                            String::new()
                        } else {
                            rec_date.to_string()
                        };
                        let advice = clean_controls(
                            rec.get("整改建议").and_then(|v| v.as_str()).unwrap_or(""),
                            true,
                        )
                        .trim()
                        .chars()
                        .take(1000)
                        .collect::<String>();
                        let advice = if status == "异常" {
                            advice
                        } else {
                            String::new()
                        };
                        let advice_source = match rec
                            .get("整改建议来源")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                        {
                            "manual" => "manual",
                            "auto" => "auto",
                            _ => {
                                if advice.is_empty()
                                    || advice.contains("监督管理部门")
                                    || advice.contains("建议限期整改")
                                    || advice.lines().all(|l| {
                                        let t = l.trim();
                                        t.is_empty()
                                            || t.chars().next().is_some_and(|c| c.is_ascii_digit())
                                    })
                                {
                                    "auto"
                                } else {
                                    "manual"
                                }
                            }
                        };
                        // 照片以磁盘实际文件为准，防止客户端写入不存在的文件名。
                        let photos = st.list_tenant_photos(p, m, name);
                        incoming.insert(
                            name.to_string(),
                            json!({
                                "日期": rec_date,
                                "状态": status,
                                "问题项": problems,
                                "问题项ID": problem_ids,
                                "整改建议": advice,
                                "整改建议来源": advice_source,
                                "照片": photos,
                            }),
                        );
                    }
                    let _guard = st.lock_writes();
                    let mut all = match st.load_tenant_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    let sync_items: Vec<(String, Value)> = incoming
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    for (k, v) in incoming {
                        all.insert(k, v);
                    }
                    match st.save_tenant_record(p, m, &all) {
                        Ok(_) => {
                            // 每一户保存后都同步台账：状态变正常/未检查时问题项已清空，
                            // 台账里对应的来源条目会标「源已删除」，而不是继续显示旧问题。
                            for (name, rec) in &sync_items {
                                if let Err(e) =
                                    crate::ledger::sync_tenant_saved(st, p, m, name, rec)
                                {
                                    log(st, &format!("同步隐患台账失败（{p}/{m}/{name}）：{e}"));
                                }
                            }
                            let abn = sync_items
                                .iter()
                                .filter(|(_, v)| {
                                    v.get("状态").and_then(|s| s.as_str()) == Some("异常")
                                })
                                .count();
                            log_op(
                                st,
                                &format!(
                                    "保存承租单位月检查：{p} / {m}，本次 {} 户，其中异常 {abn} 户",
                                    sync_items.len()
                                ),
                            );
                            let mut out = serde_json::Map::new();
                            for (k, v) in &all {
                                let mut rv = v.clone();
                                rv["_photos"] = json!(st.list_tenant_photos(p, m, k));
                                out.insert(k.clone(), rv);
                            }
                            ApiResult::data(json!({"saved": all.len(), "records": out}))
                        }
                        Err(e) => ApiResult::err(format!("保存失败：{e}")),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/tenant/record/delete" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let t = body_json
                .as_ref()
                .and_then(|b| b.get("tenant"))
                .and_then(|v| v.as_str());
            let delete_photos = body_json
                .as_ref()
                .and_then(|b| b.get("photos"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match (p, m, t) {
                (Some(p), Some(m), Some(t)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    let tenant_clean = clean_controls(t, false);
                    let t = tenant_clean.trim();
                    if t.is_empty() {
                        return fail("承租单位名称为空");
                    }
                    if let Err(e) = st.load_project(p) {
                        return fail(e);
                    }
                    let _guard = st.lock_writes();
                    let mut all = match st.load_tenant_record(p, m) {
                        Ok(v) => v,
                        Err(e) => return fail(e),
                    };
                    all.remove(t);
                    match st.save_tenant_record(p, m, &all) {
                        Ok(_) => {
                            if delete_photos {
                                for f in st.list_tenant_photos(p, m, t) {
                                    st.delete_tenant_photo(p, m, t, &f);
                                }
                            }
                            if let Err(e) = crate::ledger::mark_tenant_source_deleted(st, p, m, t) {
                                log(st, &format!("标记台账来源删除失败（{p}/{m}/{t}）：{e}"));
                            }
                            log_op(
                                st,
                                &format!(
                                    "删除承租单位月检查：{p} / {m} / {t}{}",
                                    if delete_photos { "（含照片）" } else { "" }
                                ),
                            );
                            ApiResult::ok()
                        }
                        Err(e) => ApiResult::err(format!("删除失败：{e}")),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/tenant/photos" => {
            let p = q.get("project").cloned().unwrap_or_default();
            let m = q.get("month").cloned().unwrap_or_default();
            let t = q.get("tenant").cloned().unwrap_or_default();
            ApiResult::data(json!(st.list_tenant_photos(&p, &m, &t)))
        }

        "/api/tenant/photo/upload" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let tenant = body_json
                .as_ref()
                .and_then(|b| b.get("tenant"))
                .and_then(|v| v.as_str());
            let files = body_json
                .as_ref()
                .and_then(|b| b.get("files"))
                .and_then(|v| v.as_array());
            match (p, m, tenant, files) {
                (Some(p), Some(m), Some(tenant), Some(files)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    let tenant_clean = clean_controls(tenant, false);
                    let tenant = tenant_clean.trim();
                    if tenant.is_empty() || tenant.chars().count() > 80 {
                        return fail("承租单位名称不正确");
                    }
                    if let Err(e) = st.load_project(p) {
                        return fail(e);
                    }
                    // 只允许给基础信息中的单位，或本月已有历史记录的单位上传，
                    // 防止 UI 之外写入无法管理的孤儿照片目录。
                    let base = st.load_tenant_base(p).unwrap_or_else(|_| json!({}));
                    let in_base = base
                        .get("承租单位")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().any(|x| x.as_str() == Some(tenant)))
                        .unwrap_or(false);
                    let has_record = st
                        .load_tenant_record(p, m)
                        .map(|r| r.contains_key(tenant))
                        .unwrap_or(false);
                    if !in_base && !has_record {
                        return fail("承租单位不在基础信息或本月记录中");
                    }
                    let mut errs = Vec::new();
                    let mut saved = 0;
                    // 和现场照片一样，返回实际写入的文件名，供前端「撤销本次上传」精确删除。
                    let mut names = Vec::new();
                    for f in files {
                        let name = f
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("photo.jpg");
                        let name = clean_controls(name, false);
                        let name = name.trim();
                        let b64 = f.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        let ext = std::path::Path::new(name)
                            .extension()
                            .map(|e| e.to_string_lossy().to_lowercase())
                            .unwrap_or_default();
                        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
                            errs.push(format!("{name}（不支持的图片格式）"));
                            continue;
                        }
                        match base64_decode(b64) {
                            Some(bytes) if !bytes.is_empty() => {
                                if !AppState::valid_image_bytes(&bytes) {
                                    errs.push(format!("{name}（不是有效图片）"));
                                    continue;
                                }
                                match st
                                    .save_tenant_photo_bytes(p, m, tenant, name, &bytes)
                                {
                                    Ok(path) => {
                                        saved += 1;
                                        if let Some(fname) = path.file_name() {
                                            names.push(fname.to_string_lossy().to_string());
                                        }
                                    }
                                    Err(_) => errs.push(name.to_string()),
                                }
                            }
                            _ => errs.push(format!("{name}（解码失败或内容为空）")),
                        }
                    }
                    if saved > 0 {
                        log_op(
                            st,
                            &format!("上传承租单位照片：{p} / {m} / {tenant}，共 {saved} 张"),
                        );
                    }
                    if !errs.is_empty() {
                        log_warn(st, &format!("上传承租单位照片有失败：{}", errs.join("；")));
                    }
                    ApiResult::data(json!({
                        "saved": saved,
                        "names": names,
                        "photos": st.list_tenant_photos(p, m, tenant),
                        "failed": errs,
                    }))
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/tenant/photo/delete" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let tenant = body_json
                .as_ref()
                .and_then(|b| b.get("tenant"))
                .and_then(|v| v.as_str());
            let f = body_json
                .as_ref()
                .and_then(|b| b.get("filename"))
                .and_then(|v| v.as_str());
            match (p, m, tenant, f) {
                (Some(p), Some(m), Some(tenant), Some(f)) => {
                    if !crate::docgen::valid_month(m) {
                        return fail("月份格式不正确（应为 YYYY-MM）");
                    }
                    st.delete_tenant_photo(p, m, tenant, f);
                    log_op(st, &format!("删除承租单位照片：{p} / {m} / {tenant} / {f}"));
                    ApiResult::data(json!(st.list_tenant_photos(p, m, tenant)))
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // 报表模板只由导出流程读取（tenant_docgen），界面不再提供编辑入口，
        // 因此也不再暴露 /api/tenant/template 的读写接口。

        "/api/tenant/export/word" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let sort = body_json
                .as_ref()
                .and_then(|b| b.get("sort"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match (p, m) {
                (Some(p), Some(m)) => {
                    let task = export_task_id(&body_json);
                    st.export_task_begin(task);
                    let r = crate::tenant_docgen::export_word(st, p, m, sort, task);
                    st.export_task_finish(task, r.ok, r.error.as_deref().unwrap_or(""));
                    if r.ok {
                        log_op(st, &format!("导出承租单位 Word 报告：{p} / {m}"));
                    } else {
                        log_warn(
                            st,
                            &format!(
                                "导出承租单位 Word 报告失败：{p} / {m}：{}",
                                r.error.as_deref().unwrap_or("未知错误")
                            ),
                        );
                    }
                    r
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // 隐患台账 Excel 版：12 列横版 + 按单位连排的隐患内容与照片，内容同 Word 版。
        "/api/tenant/export/ledger-xlsx" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let sort = body_json
                .as_ref()
                .and_then(|b| b.get("sort"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match (p, m) {
                (Some(p), Some(m)) => {
                    let task = export_task_id(&body_json);
                    st.export_task_begin(task);
                    match crate::ledger_xlsx::export(st, p, m, sort, task) {
                        Ok(v) => {
                            st.export_task_finish(task, true, "");
                            log_op(st, &format!("导出隐患整改台账 Excel：{p} / {m}"));
                            ApiResult::data(v)
                        }
                        Err(e) => {
                            st.export_task_finish(task, false, &e);
                            log_warn(st, &format!("导出隐患整改台账 Excel 失败：{p} / {m}：{e}"));
                            ApiResult::err(e)
                        }
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // 隐患排查整改台账：横版仿宋，12 列表格 + 隐患清单/照片。
        "/api/tenant/export/ledger" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let sort = body_json
                .as_ref()
                .and_then(|b| b.get("sort"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match (p, m) {
                (Some(p), Some(m)) => {
                    let task = export_task_id(&body_json);
                    st.export_task_begin(task);
                    let r = crate::ledger_docgen::export_word(st, p, m, sort, task);
                    st.export_task_finish(task, r.ok, r.error.as_deref().unwrap_or(""));
                    if r.ok {
                        log_op(st, &format!("导出隐患排查整改台账：{p} / {m}"));
                    } else {
                        log_warn(
                            st,
                            &format!(
                                "导出隐患排查整改台账失败：{p} / {m}：{}",
                                r.error.as_deref().unwrap_or("未知错误")
                            ),
                        );
                    }
                    r
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        // ---------- 隐患台账 ----------
        "/api/ledger" => match q.get("project") {
            Some(p) => match crate::ledger::payload(st, p) {
                Ok(v) => ApiResult::data(v),
                Err(e) => ApiResult::err(e),
            },
            None => ApiResult::err("缺少 project"),
        },

        "/api/ledger/save" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let rec = body_json.as_ref().and_then(|b| b.get("record"));
            match (p, rec) {
                (Some(p), Some(rec)) if rec.is_object() => {
                    let _guard = st.lock_writes();
                    match crate::ledger::save_entry(st, p, rec) {
                        Ok(v) => {
                            // 字段现名「问题描述」；保留旧名兜底，兼容历史调用方。
                            let desc = rec
                                .get("问题描述")
                                .or_else(|| rec.get("隐患内容"))
                                .or_else(|| rec.get("隐患描述"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("");
                            let brief: String = desc.chars().take(30).collect();
                            log_op(st, &format!("保存隐患台账条目：{p}，{brief}"));
                            ApiResult::data(v)
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                (Some(_), Some(_)) => ApiResult::err("台账记录格式不正确"),
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/ledger/delete" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let ids = body_json
                .as_ref()
                .and_then(|b| b.get("ids"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            match p {
                Some(p) if !ids.is_empty() => {
                    let _guard = st.lock_writes();
                    // 台账删除只软删台账；旧前端可能仍传 sync_source，这里忽略。
                    match crate::ledger::delete_entries(st, p, &ids) {
                        Ok(n) => {
                            log_op(st, &format!("删除隐患台账：{p}，{n} 条"));
                            ApiResult::data(json!({"删除": n}))
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                Some(_) => ApiResult::err("请选择要删除的条目"),
                None => ApiResult::err("缺少 project"),
            }
        }

        "/api/ledger/batch" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let ids = body_json
                .as_ref()
                .and_then(|b| b.get("ids"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let patch = body_json
                .as_ref()
                .and_then(|b| b.get("patch"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            match p {
                Some(p) if !ids.is_empty() => {
                    let _guard = st.lock_writes();
                    match crate::ledger::batch_patch(st, p, &ids, &patch) {
                        Ok(n) => {
                            log_op(st, &format!("批量更新隐患台账：{p}，{n} 条"));
                            ApiResult::data(json!({"更新": n}))
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                Some(_) => ApiResult::err("请选择要修改的条目"),
                None => ApiResult::err("缺少 project"),
            }
        }

        "/api/ledger/import_rows" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let rows = body_json
                .as_ref()
                .and_then(|b| b.get("rows"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            match p {
                Some(p) if !rows.is_empty() => {
                    if rows.len() > 20_000 {
                        return fail("一次最多导入 20000 条");
                    }
                    let _guard = st.lock_writes();
                    // Excel 导入只落台账；旧前端的 push_source 参数忽略。
                    match crate::ledger::import_rows(st, p, &rows) {
                        Ok(v) => {
                            log_op(st, &format!("导入隐患台账：{p}，提交 {} 条", rows.len()));
                            ApiResult::data(v)
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                Some(_) => ApiResult::err("没有可导入的数据"),
                None => ApiResult::err("缺少 project"),
            }
        }

        // 解析 Excel，只返回预览行；真正写入走 /api/ledger/import_rows。
        "/api/ledger/import_xlsx" => {
            let data = body_json
                .as_ref()
                .and_then(|b| b.get("data"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let filename = body_json
                .as_ref()
                .and_then(|b| b.get("filename"))
                .and_then(|v| v.as_str())
                .unwrap_or("导入.xlsx");
            if data.len() > 80 * 1024 * 1024 {
                return fail("Excel 文件过大（base64 后超过 80MB）");
            }
            match crate::xlsx::decode_base64(data) {
                Ok(bytes) => match crate::xlsx::parse_ledger(&bytes) {
                    Ok(rows) => ApiResult::data(json!({
                        "filename": filename,
                        "rows": rows,
                        "行数": rows.len(),
                    })),
                    Err(e) => ApiResult::err(e),
                },
                Err(e) => ApiResult::err(e),
            }
        }

        "/api/ledger/export" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let ids = body_json
                .as_ref()
                .and_then(|b| b.get("ids"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            match p {
                Some(p) if !ids.is_empty() => {
                    let task = export_task_id(&body_json);
                    st.export_task_begin(task);
                    match crate::ledger::export_xlsx(st, p, &ids, task) {
                        Ok(v) => {
                            st.export_task_finish(task, true, "");
                            log_op(st, &format!("导出隐患台账 Excel：{p}，{} 条", ids.len()));
                            ApiResult::data(v)
                        }
                        Err(e) => {
                            st.export_task_finish(task, false, &e);
                            ApiResult::err(e)
                        }
                    }
                }
                Some(_) => ApiResult::err("当前筛选没有可导出的数据"),
                None => ApiResult::err("缺少 project"),
            }
        }

        // ---------- 标准库 ----------
        // 界面只读取标准系统库（S.standard），不再提供保存/重置入口。
        "/api/standard" => match load_standard(st) {
            Ok(v) => ApiResult::data(v),
            Err(e) => ApiResult::err(e),
        },

        // ---------- 异常类型库（按系统分类，录入时点选） ----------
        "/api/anomaly-types" => match load_anomaly_types(st) {
            Ok(v) => ApiResult::data(v),
            Err(e) => ApiResult::err(e),
        },
        "/api/anomaly-types/save" => match body_json.as_ref().and_then(|b| b.get("data")) {
            Some(data) if data.is_object() => {
                let p = st.data_dir().join("anomaly_types.json");
                let _guard = st.lock_writes();
                match AppState::write_json_atomic(&p, &normalize_anomaly_types(data)) {
                    Ok(_) => ApiResult::data(normalize_anomaly_types(data)),
                    Err(e) => ApiResult::err(format!("保存失败：{e}")),
                }
            }
            Some(_) => ApiResult::err("类型库格式应为 { 系统: [类型] }"),
            None => ApiResult::err("缺少 data"),
        },
        // 恢复内置库（删掉用户自定义文件）
        "/api/anomaly-types/reset" => {
            let p = st.data_dir().join("anomaly_types.json");
            let _guard = st.lock_writes();
            let _ = std::fs::remove_file(&p);
            match load_anomaly_types(st) {
                Ok(v) => ApiResult::data(v),
                Err(e) => ApiResult::err(e),
            }
        }

        // ---------- 照片打包导出 ----------
        // 按月份 + 类型（全部/实测/承租）打包成 zip；
        // 目录结构：月份 -> 类型 -> 楼栋或承租单位，后续新增照片类型在这里扩展。
        "/api/export/photos" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let kind = body_json
                .as_ref()
                .and_then(|b| b.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("all")
                .trim();
            if p.is_empty() {
                return fail("请选择项目");
            }
            if !crate::docgen::valid_month(m) {
                return fail("月份格式不正确（应为 YYYY-MM）");
            }
            if kind.is_empty() || !matches!(kind, "all" | "fire" | "tenant") {
                return fail("照片类型不正确");
            }
            let task = export_task_id(&body_json);
            st.export_task_begin(task);
            let _export_guard = st.lock_exports();
            let result = crate::photos::export_zip(st, p, m, kind, task);
            match result {
                Ok(r) => {
                    st.export_task_finish(task, true, "");
                    log_op(
                        st,
                        &format!("导出照片：{p} / {m}，{}，共 {} 张", r.kind_label, r.photos),
                    );
                    ApiResult::data(json!({
                        "filename": r.filename,
                        "path": r.path.to_string_lossy(),
                        "download_url": r.download_url,
                        "size": r.size,
                        "photos": r.photos,
                        "skipped": r.skipped,
                        "notice": if r.skipped > 0 {
                            format!("有 {} 个文件已损坏或不是图片，已跳过", r.skipped)
                        } else {
                            String::new()
                        },
                        "groups": r.groups,
                    }))
                }
                Err(e) => {
                    st.export_task_finish(task, false, &e);
                    ApiResult::err(e)
                }
            }
        }

        // ---------- 导出 ----------
        "/api/export/word" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let m = body_json
                .as_ref()
                .and_then(|b| b.get("month"))
                .and_then(|v| v.as_str());
            let sections = body_json
                .as_ref()
                .and_then(|b| b.get("sections"))
                .and_then(|v| v.as_array());
            match (p, m) {
                (Some(p), Some(m)) => {
                    let task = export_task_id(&body_json);
                    st.export_task_begin(task);
                    let r = crate::docgen::export_word(st, p, m, sections, task);
                    st.export_task_finish(task, r.ok, r.error.as_deref().unwrap_or(""));
                    if r.ok {
                        log_op(st, &format!("导出消防维保 Word：{p} / {m}"));
                    } else {
                        log_warn(
                            st,
                            &format!(
                                "导出消防维保 Word 失败：{p} / {m}：{}",
                                r.error.as_deref().unwrap_or("未知错误")
                            ),
                        );
                    }
                    r
                }
                _ => ApiResult::err("缺少参数"),
            }
        }
        // 把 outputs/ 下已导出的 Word 转成 PDF，返回可下载的 pdf 文件名。
        "/api/convert/pdf" => {
            let file = body_json
                .as_ref()
                .and_then(|b| b.get("file"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // 转换会写固定脚本并读同名 docx；与导出/删图串行，避免两边同时动同一份文件
            let task = export_task_id(&body_json);
            st.export_task_begin(task);
            let _export_guard = st.lock_exports();
            match crate::pdf::convert(st, file, task) {
                Ok((name, size)) => {
                    st.export_task_finish(task, true, "");
                    log_op(st, &format!("Word 转 PDF：{name}（{} KB）", size / 1024));
                    let path = st.outputs_dir().join(&name);
                    ApiResult::data(json!({
                        "filename": name,
                        "size": size,
                        "path": crate::docgen::download_url(&path, &st.root),
                    }))
                }
                Err(e) => {
                    st.export_task_finish(task, false, &e);
                    ApiResult::err(e)
                }
            }
        }

        // ---------- 备份 / 合并 / 版本 ----------
        "/api/version" => {
            let current = env!("CARGO_PKG_VERSION").to_string();
            let update_configured = crate::updater::is_configured();
            // 只有显式 ?check=1 才联网查线上版本。
            // 页面里的存活探测每 4 秒调一次本接口，若每次都去请求 GitHub，
            // 匿名 API 每小时 60 次的限额几分钟就被打光，手动检查更新自然老失败。
            let want_check = q
                .get("check")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            let latest_real = if want_check && update_configured {
                crate::updater::latest_version_cached(std::time::Duration::from_secs(120))
            } else {
                None
            };
            // 查不到线上版本（网络/限流）时不能谎称“已是最新”——单独标记出来，
            // 前端据此提示“检查失败/无法获取”，而不是误导用户。
            // 没发起检查时该字段为 null，前端不能拿它下结论。
            let reachable = if want_check {
                json!(latest_real.is_some())
            } else {
                Value::Null
            };
            let latest = latest_real.unwrap_or_else(|| current.clone());
            ApiResult::data(json!({
                "current": current,
                "latest": latest,
                "channel": "stable",
                // 未接入更新仓库时前端要提示「本地版本」，不能谎称已是最新。
                "update_configured": update_configured,
                // 是否真的拿到了线上版本号（仅在 ?check=1 时有意义）
                "update_reachable": reachable,
                // 数据目录结构版本，排障时可直接看到当前数据处于哪一代结构。
                "data_version": crate::schema::data_version(&st.root),
                "data_version_supported": crate::schema::CURRENT_DATA_VERSION,
                // 隔离测试实例（exe 名含 -dev/-test）：测试脚本必须看到 true 才允许跑，
                // 防止再出现「测试打到真实实例、测试项目写进真实数据」。
                "isolated": st.isolated,
            }))
        }

        "/api/update/status" => ApiResult::data(crate::updater::status_snapshot()),

        "/api/update/apply" => {
            // 兜底：即使前端是旧版、没有先调暂停接口，更新一开始也由后端
            // 停住自动同步，避免替换程序与同步写 data 叠在一起。
            // 每个同步文件都是完整落盘再改名，停在哪一轮都可安全续上。
            crate::sync2::pause(true);
            match crate::updater::apply(&st.root) {
                Ok((cur, latest)) => {
                    // 只有真的要升级时才退出当前进程：
                    // 旧进程不退，exe 文件始终被占用，更新脚本无法覆盖它。
                    if latest != cur {
                        log_op(st, &format!("更新程序：{cur} → {latest}"));
                        ApiResult::data(
                            json!({ "current": cur, "latest": latest, "restarting": true }),
                        )
                    } else {
                        // 已是最新、不重启：立刻把同步恢复，不能一直停着。
                        crate::sync2::pause(false);
                        ApiResult::data(
                            json!({ "current": cur, "latest": latest, "restarting": false }),
                        )
                    }
                }
                Err(e) => {
                    // 更新失败必须恢复同步，否则用户之后的保存都不会再自动同步。
                    crate::sync2::pause(false);
                    ApiResult::err(e)
                }
            }
        }

        // ---------- 登录 / 会话 ----------
        "/api/auth/status" => {
            let accs = crate::auth::accounts(&st.root).unwrap_or_default();
            ApiResult::data(json!({
                "logged_in": false,
                "has_accounts": !accs.is_empty(),
                "count": accs.len(),
            }))
        }
        // 本机自动登录：程序只监听 127.0.0.1，数据就放在程序目录里，
        // 打开工作台的人本来就能直接看到 data/ 下的文件，再让用户记一个
        // 起不到保护作用的口令只剩麻烦。这里直接发一个正常会话令牌，
        // 后续接口的鉴权逻辑完全不变（令牌丢了页面刷新会再拿一个）。
        "/api/auth/auto" => {
            // 带着仍然有效的令牌来自动登录时直接复用，不再每次发新令牌。
            // 否则并发 401 的多个请求会互相把对方的会话轮换掉，旧弹窗永远登录不上。
            if let Some(u) = token.and_then(|t| st.sessions.user_of(t)) {
                ApiResult::data(json!({
                    "token": token.unwrap_or(""),
                    "username": u,
                }))
            } else {
                let accs = crate::auth::accounts(&st.root).unwrap_or_default();
                let user = accs
                    .iter()
                    .find(|a| a.admin)
                    .or_else(|| accs.first())
                    .map(|a| a.username.clone());
                match user {
                    Some(u) => ApiResult::data(json!({
                        "token": st.sessions.create(&u),
                        "username": u,
                    })),
                    None => ApiResult::err("本机还没有账号，请重新启动工作台"),
                }
            }
        }
        // 本机免登录：只有 /api/auth/auto 一种取会话方式。
        // 旧的登录、退出、改密接口随登录页一起移除，不再对外暴露账号密码校验。

        "/api/merge" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("project"))
                .and_then(|v| v.as_str());
            let src = body_json
                .as_ref()
                .and_then(|b| b.get("src"))
                .and_then(|v| v.as_str());
            let dst = body_json
                .as_ref()
                .and_then(|b| b.get("dst"))
                .and_then(|v| v.as_str());
            // months：只合并这些月份的记录和照片；不传或传空数组 = 全部月份（兼容旧调用）。
            // 传了月份就必须每个都合法：以前会把非法项过滤掉，过滤空了再当“全部月份”，
            // 用户少填一个字符就可能误触发整栋楼的大合并。
            let months: Option<Vec<String>> = match body_json
                .as_ref()
                .and_then(|b| b.get("months"))
                .and_then(|v| v.as_array())
            {
                Some(arr) if !arr.is_empty() => {
                    let mut list = Vec::new();
                    for v in arr {
                        let m = v.as_str().unwrap_or("").trim();
                        if !crate::docgen::valid_month(m) {
                            return fail("月份格式不正确（应为 YYYY-MM）");
                        }
                        if !list.contains(&m.to_string()) {
                            list.push(m.to_string());
                        }
                    }
                    Some(list)
                }
                _ => None,
            };
            match (p, src, dst) {
                (Some(p), Some(src), Some(dst)) => {
                    let _guard = st.lock_writes();
                    // 合并会移动照片文件；必须等正在进行的导出结束，
                    // 否则导出可能读到“照片已搬走、记录还没更新”的半套数据。
                    let _export_guard = st.lock_exports();
                    let scope = months.as_deref().filter(|v| !v.is_empty());
                    match merge_buildings(st, p, src, dst, scope) {
                        Ok(n) => {
                            // 台账来源行跟着换楼栋名，销号/整改人/备注不丢；
                            // 否则按「来源ID+楼栋+月份」匹配会认不出旧行。
                            if let Err(e) =
                                crate::ledger::merge_building_entries(st, p, src, dst, scope)
                            {
                                log(st, &format!("合并楼栋后台账跟随失败（{p}）：{e}"));
                            }
                            log_op(
                                st,
                                &format!(
                                    "合并楼栋：{p}，{src} → {dst}，移动 {n} 条{}",
                                    months
                                        .as_ref()
                                        .filter(|v| !v.is_empty())
                                        .map(|v| format!("（{}）", v.join("、")))
                                        .unwrap_or_default()
                                ),
                            );
                            ApiResult::data(json!({"moved": n}))
                        }
                        Err(e) => ApiResult::err(e),
                    }
                }
                _ => ApiResult::err("缺少参数"),
            }
        }

        "/api/log" => {
            let msg = body_json
                .as_ref()
                .and_then(|b| b.get("msg"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            crate::api::log(st, msg);
            ApiResult::ok()
        }

        // 回收站：列出 / 恢复 / 永久删除
        "/api/trash/list" => ApiResult::data(json!(st.list_trash())),

        "/api/trash/restore" => {
            let entry = body_json
                .as_ref()
                .and_then(|b| b.get("entry"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if entry.is_empty() {
                ApiResult::err("缺少参数")
            } else {
                let _guard = st.lock_writes();
                let _export_guard = st.lock_exports();
                match st.restore_trash_entry(entry) {
                    Ok(msg) => {
                        log_op(st, &format!("从回收站恢复项目：{entry}"));
                        ApiResult::data(json!(msg))
                    }
                    Err(e) => ApiResult::err(e),
                }
            }
        }

        "/api/trash/purge" => {
            let entry = body_json
                .as_ref()
                .and_then(|b| b.get("entry"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if entry.is_empty() {
                ApiResult::err("缺少参数")
            } else {
                let _guard = st.lock_writes();
                let _export_guard = st.lock_exports();
                match st.purge_trash_entry(entry) {
                    Ok(msg) => {
                        log_op(st, &format!("永久删除回收站条目：{entry}"));
                        ApiResult::data(json!(msg))
                    }
                    Err(e) => ApiResult::err(e),
                }
            }
        }

        // ---------- 自动同步（常驻端口 + 墓碑） ----------
        "/api/sync2/status" => ApiResult::data(crate::sync2::status_json(&st.root)),

        "/api/sync2/config" => {
            let cfg = crate::sync2::load_config(&st.root);
            let mut v = crate::sync2::status_json(&st.root);
            v["key"] = json!(cfg.key);
            ApiResult::data(v)
        }

        "/api/sync2/config/save" => {
            let body = body_json.as_ref();
            // 先校验，避免校验失败时已经写了一半配置。
            if let Some(v) = body.and_then(|b| b.get("port")) {
                let p = v.as_u64().unwrap_or(0);
                if !(1024..=65535).contains(&p) {
                    return fail("同步端口应在 1024-65535 之间");
                }
            }
            if let Some(v) = body
                .and_then(|b| b.get("peer"))
                .and_then(|v| v.as_str())
            {
                if clean_controls(v, false).trim().chars().count() > 200 {
                    return fail("对端地址过长（最多 200 字）");
                }
            }
            if let Some(v) = body
                .and_then(|b| b.get("key"))
                .and_then(|v| v.as_str())
            {
                let s = clean_controls(v, false);
                let n = s.trim().chars().count();
                if n < 6 {
                    return fail("同步密钥至少 6 位");
                }
                if n > 64 {
                    return fail("同步密钥最多 64 位");
                }
            }
            // 读改写一次完成：后台配对线程可能同时在改配置，不能拿旧副本整份覆盖。
            let saved = crate::sync2::update_config(&st.root, |cfg| {
                if let Some(v) = body
                    .and_then(|b| b.get("enabled"))
                    .and_then(|v| v.as_bool())
                {
                    cfg.enabled = v;
                }
                // 照片同步已改为始终开启（界面上不再提供开关）。
                // 老配置里的 sync_photos=false 由 load_config 统一迁回 true；
                // 这里不再接受该字段，避免留下一个用户看不见的关闭入口。
                if let Some(v) = body.and_then(|b| b.get("port")) {
                    cfg.port = v.as_u64().unwrap_or(0) as u16;
                }
                if let Some(arr) = body
                    .and_then(|b| b.get("peers"))
                    .and_then(|v| v.as_array())
                {
                    let mut list: Vec<String> = Vec::new();
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let s = clean_controls(s, false);
                            let s = s.trim();
                            if !s.is_empty()
                                && s.chars().count() <= 200
                                && !list.iter().any(|x| x == s)
                            {
                                list.push(s.to_string());
                            }
                        }
                    }
                    cfg.peers = list;
                    cfg.peer.clear();
                }
                if let Some(v) = body
                    .and_then(|b| b.get("auto_discover"))
                    .and_then(|v| v.as_bool())
                {
                    cfg.auto_discover = v;
                }
                if let Some(v) = body
                    .and_then(|b| b.get("peer"))
                    .and_then(|v| v.as_str())
                {
                    cfg.peer = clean_controls(v, false).trim().to_string();
                }
                if let Some(v) = body
                    .and_then(|b| b.get("key"))
                    .and_then(|v| v.as_str())
                {
                    cfg.key = clean_controls(v, false).trim().to_string();
                }
                (
                    cfg.enabled,
                    cfg.port,
                    cfg.key.clone(),
                    crate::sync2::peer_list(cfg).len(),
                    cfg.sync_photos,
                )
            });
            match saved {
                Ok((enabled, port, key, paired, photos)) => {
                    log_op(
                        st,
                        &format!(
                            "保存自动同步配置：{}，端口 {}，已配对 {} 台，照片{}",
                            if enabled { "启用" } else { "停用" },
                            port,
                            paired,
                            if photos { "同步" } else { "不同步" }
                        ),
                    );
                    crate::sync2::kick();
                    let mut v = crate::sync2::status_json(&st.root);
                    v["key"] = json!(key);
                    ApiResult::data(v)
                }
                Err(e) => ApiResult::err(e),
            }
        }

        "/api/sync2/test/mode" => {
            let mode = body_json
                .as_ref()
                .and_then(|b| b.get("mode"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if mode.is_empty() {
                return fail("缺少测试方式");
            }
            let key = body_json
                .as_ref()
                .and_then(|b| b.get("key"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let r = crate::sync2::test_mode(&st.root, &mode, key);
            if r.get("summary").is_some() {
                ApiResult::data(r)
            } else {
                ApiResult::err(
                    r.get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("测试失败"),
                )
            }
        }

        "/api/sync2/peers/probe" => ApiResult::data(crate::sync2::probe_peers(&st.root)),

        "/api/sync2/run" => {
            let cfg = crate::sync2::load_config(&st.root);
            if crate::sync2::peer_list(&cfg).is_empty() {
                return fail("还没有配对成功的电脑，同一局域网里打开软件会自动配对");
            }
            crate::sync2::kick();
            log_op(st, "手动触发自动同步");
            ApiResult::data(json!({"started": true}))
        }

        // 更新程序前后由前端显式调用：true=停住自动同步，false=恢复。
        // 只影响内存里的标志，不落盘；程序重启后自动恢复同步。
        "/api/sync2/pause" => {
            let paused = body_json
                .as_ref()
                .and_then(|b| b.get("paused"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            crate::sync2::pause(paused);
            log_op(
                st,
                if paused {
                    "自动同步已暂停（更新程序）"
                } else {
                    "自动同步已恢复"
                },
            );
            ApiResult::data(crate::sync2::status_json(&st.root))
        }

        "/api/sync2/peer/remove" => {
            let addr = body_json
                .as_ref()
                .and_then(|b| b.get("addr"))
                .and_then(|v| v.as_str())
                .map(|s| clean_controls(s, false))
                .unwrap_or_default();
            let addr = addr.trim().to_string();
            if addr.is_empty() {
                return fail("请指定要移除的电脑");
            }
            if addr.chars().count() > 200 {
                return fail("地址过长");
            }
            match crate::sync2::remove_peer(&st.root, &addr) {
                Ok(()) => {
                    log_op(st, &format!("移除已配对电脑 {addr}"));
                    ApiResult::data(crate::sync2::status_json(&st.root))
                }
                Err(e) => return fail(e),
            }
        }

        // ---------- 直连同步（局域网自动发现 + 连接码） ----------
        "/api/sync2/direct/status" => ApiResult::data(crate::netdirect::status_json(&st.root)),

        "/api/sync2/discover" => {
            let r = crate::sync2::discover(st);
            ApiResult::data(r)
        }

        "/api/sync2/direct/connect-addrs" => {
            let text = body_json
                .as_ref()
                .and_then(|b| b.get("addrs"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return fail("请先填对方 IP");
            }
            let r = crate::netdirect::connect_addrs(&st.root, text);
            let n = r.get("ok_count").and_then(|v| v.as_u64()).unwrap_or(0);
            log_op(st, &format!("直连同步：手动填地址配对，成功 {n} 台"));
            ApiResult::data(r)
        }

        "/api/sync2/history" => ApiResult::data(json!(crate::sync2::read_history(&st.root, 100))),

        "/api/log/tail" => {
            let date = q.get("date").map(|s| s.as_str()).unwrap_or("");
            let limit = q
                .get("lines")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(500)
                .clamp(50, 5000);
            ApiResult::data(log_tail(st, date, limit))
        }

        // 导出任务进度：导出接口仍是同步的，前端在等待期间轮询这里拿真实阶段。
        "/api/export/progress" => match q.get("task") {
            Some(task) => match st.export_task_snapshot(task) {
                Some(v) => ApiResult::data(v),
                None => ApiResult::err("任务不存在或已过期"),
            },
            None => ApiResult::err("缺少 task"),
        },

        // 停止生成：标记取消，导出循环在下一个缩略图处收尾。
        "/api/export/cancel" => match body_json.as_ref().and_then(|b| b.get("task")).and_then(|v| v.as_str()) {
            Some(task) if !task.is_empty() => {
                st.export_task_cancel(task);
                ApiResult::ok()
            }
            _ => ApiResult::err("缺少 task"),
        },

        // 数据目录：让界面直接告诉用户数据存在哪，并能一键打开。
        "/api/data/dir" => ApiResult::data(json!({
            "root": st.root.to_string_lossy().to_string(),
            "data": st.root.join("data").to_string_lossy().to_string(),
            "outputs": st.outputs_dir().to_string_lossy().to_string(),
            "downloads": crate::runtime::downloads_dir(&st.root).to_string_lossy().to_string(),
            "updates": crate::runtime::updates_dir(&st.root).to_string_lossy().to_string(),
        })),

        // 数据体检：把历次自动化测试留下的项目列出来，让用户自己决定要不要清。
        // 只读：这里绝不删除任何东西，清理走常规的 /api/project/delete（移入回收站，可恢复）。
        "/api/data/suspects" => {
            let mut list: Vec<Value> = Vec::new();
            for p in st.list_projects() {
                // 与启动自检共用同一套判定，避免两边名单不一致。
                if !crate::store::is_test_project_name(&p) {
                    continue;
                }
                let (files, bytes) = st.project_usage(&p);
                list.push(json!({ "name": p, "files": files, "bytes": bytes }));
            }
            ApiResult::data(json!(list))
        }

        // 打开数据/备份目录。路径由服务端白名单决定，不拼用户传来的任意路径。
        "/api/data/reveal" => {
            let which = body_json
                .as_ref()
                .and_then(|b| b.get("dir"))
                .and_then(|v| v.as_str())
                .unwrap_or("data");
            let path = match which {
                "data" => st.root.join("data"),
                "backups" => st.root.join("backups"),
                "outputs" => st.outputs_dir(),
                _ => return fail("不支持的目录"),
            };
            match reveal_dir_in_explorer(&path) {
                Ok(_) => ApiResult::ok(),
                Err(e) => ApiResult::err(e),
            }
        }

        // 桌面快捷方式：默认不自动创建（运行产物只留程序目录）。
        // 只有用户在使用帮助里主动点「创建桌面快捷方式」才写桌面。
        #[cfg(windows)]
        "/api/shortcut/create" => {
            let icon = crate::instance::write_icon(&st.root);
            let ok = crate::instance::ensure_desktop_shortcut(
                &st.root,
                icon.as_deref(),
                env!("CARGO_PKG_VERSION"),
                true,
            );
            if ok {
                log_op(st, "已按用户请求创建桌面快捷方式");
                ApiResult::ok()
            } else {
                ApiResult::err("创建桌面快捷方式失败（桌面不可写或被安全软件拦截）")
            }
        }

        // 导出结果定位：在资源管理器里选中 outputs 下的文件，而不是让用户自己找。
        "/api/outputs/reveal" => {
            let file = body_json
                .as_ref()
                .and_then(|b| b.get("file"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            // 只接受 outputs 目录里的纯文件名，拒绝路径分隔符和 ..
            let pure_name = Path::new(&file)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if file.is_empty() || pure_name != file {
                return fail("文件名不正确");
            }
            let path = st.outputs_dir().join(&file);
            if !path.is_file() {
                return fail("文件不存在，可能已被移动或删除");
            }
            match reveal_in_explorer(&path) {
                Ok(_) => ApiResult::ok(),
                Err(e) => ApiResult::err(e),
            }
        }

        // 下载副本：复制 outputs 里的成品到系统「下载」文件夹，并记下位置，
        // 让结果页能直接显示“副本在哪、点开就能看”。
        "/api/outputs/download-copy" => {
            let file = body_json
                .as_ref()
                .and_then(|b| b.get("file"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pure_name = Path::new(&file)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if file.is_empty() || pure_name != file {
                return fail("文件名不正确");
            }
            // 用户自选保存位置；不传时兼容旧调用，落到程序目录下的 downloads。
            let dir_text = body_json
                .as_ref()
                .and_then(|b| b.get("dir"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let target_dir = if dir_text.is_empty() {
                crate::runtime::downloads_dir(&st.root)
            } else {
                let d = PathBuf::from(dir_text);
                if !d.is_dir() {
                    return fail("保存位置不存在或不是文件夹");
                }
                d
            };
            let custom_name = body_json
                .as_ref()
                .and_then(|b| b.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&file);
            let pure_custom = Path::new(custom_name)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if pure_custom != custom_name {
                return fail("保存文件名不正确");
            }
            let src = st.outputs_dir().join(&file);
            if !src.is_file() {
                return fail("文件不存在，可能已被移动或删除");
            }
            match copy_to_dir(&st.root, &target_dir, custom_name, &src) {
                Ok((name, path, size)) => {
                    log_op(st, &format!("下载副本：{name}（{} KB）", size / 1024));
                    ApiResult::data(json!({
                        "filename": name,
                        "path": path.to_string_lossy(),
                        "size": size,
                    }))
                }
                Err(e) => ApiResult::err(e),
            }
        }

        // 默认保存位置：程序目录下的 downloads，供前端预填保存位置输入框。
        "/api/downloads/default" => ApiResult::data(json!({
            "dir": crate::runtime::downloads_dir(&st.root).to_string_lossy()
        })),

        // 打开 Windows 文件夹选择框，让用户自己挑保存位置。
        "/api/pick-folder" => match crate::filedlg::pick_folder() {
            Ok(dir) => ApiResult::data(json!({ "dir": dir })),
            Err(e) => ApiResult::err(e),
        },

        // 备份直接保存到用户指定的文件夹（不再偷偷塞进「下载」）。
        "/api/backup/save-to" => {
            let dir_text = body_json
                .as_ref()
                .and_then(|b| b.get("dir"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if dir_text.is_empty() {
                return fail("请选择保存位置");
            }
            let dir = PathBuf::from(dir_text);
            if !dir.is_dir() {
                return fail("保存位置不存在或不是文件夹");
            }
            let fallback = format!("联齐消防工作台_数据备份_{}.zip", crate::api_now_stamp());
            let name = body_json
                .as_ref()
                .and_then(|b| b.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&fallback);
            let pure_name = Path::new(name)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if pure_name != name {
                return fail("保存文件名不正确");
            }
            let task = export_task_id(&body_json);
            st.export_task_begin(task);
            let result = (|| -> Result<(String, PathBuf, u64), String> {
                let tmp = crate::web::build_backup_zip(st, task)?;
                let mut target = dir.join(name);
                if target.exists() {
                    target = unique_download_target(&dir, name);
                }
                let size =
                    std::fs::copy(&tmp, &target).map_err(|e| format!("保存备份失败：{e}"))?;
                let _ = std::fs::remove_file(&tmp);
                let real = target
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| name.to_string());
                Ok((real, target, size))
            })();
            match result {
                Ok((name, path, size)) => {
                    record_download(&st.root, &name, &path, size);
                    log_op(st, &format!("生成备份：{name}（{} KB）", size / 1024));
                    st.export_task_finish(task, true, "");
                    ApiResult::data(json!({
                        "filename": name,
                        "path": path.to_string_lossy(),
                        "size": size,
                    }))
                }
                Err(e) => {
                    st.export_task_finish(task, false, &e);
                    ApiResult::err(e)
                }
            }
        }

        // 最近下载的副本：关了导出弹窗也能从界面点开，不用自己翻文件夹。
        "/api/downloads/list" => ApiResult::data(json!(list_downloads(&st.root))),

        // 用系统默认程序打开文件（下载副本后可点文件名直接打开）。
        "/api/file/open" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match allow_user_file(st, p) {
                Some(path) => match open::that(&path) {
                    Ok(_) => ApiResult::ok(),
                    Err(e) => ApiResult::err(format!("打开文件失败：{e}")),
                },
                None => ApiResult::err("文件不在可打开的位置"),
            }
        }

        // 在资源管理器里定位任意一个导出/下载文件。
        "/api/file/reveal" => {
            let p = body_json
                .as_ref()
                .and_then(|b| b.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match allow_user_file(st, p) {
                Some(path) => match reveal_in_explorer(&path) {
                    Ok(_) => ApiResult::ok(),
                    Err(e) => ApiResult::err(e),
                },
                None => ApiResult::err("文件不在可定位的位置"),
            }
        }

        // 最近导出：弹窗底部列出来，关了也能找回文件。
        "/api/outputs/list" => {
            let mut items: Vec<(u64, Value)> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(st.outputs_dir()) {
                for e in rd.flatten() {
                    let p = e.path();
                    if !p.is_file() {
                        continue;
                    }
                    let ext = p
                        .extension()
                        .and_then(|x| x.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    // 照片包也是导出产物，必须出现在「最近导出」里；
                    // 只列 docx/xlsx/pdf 会让刚生成的 zip 看不到，反而显示几条旧文档。
                    if !matches!(ext.as_str(), "docx" | "xlsx" | "pdf" | "zip") {
                        continue;
                    }
                    let Ok(meta) = std::fs::metadata(&p) else {
                        continue;
                    };
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    items.push((
                        modified,
                        json!({
                            "filename": p.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                            "size": meta.len(),
                            "modified": modified,
                        }),
                    ));
                }
            }
            items.sort_by_key(|a| std::cmp::Reverse(a.0));
            ApiResult::data(Value::Array(
                items.into_iter().take(20).map(|x| x.1).collect(),
            ))
        }

        // 打开程序目录下的 downloads（备份/副本结果用）。
        "/api/downloads/open" => {
            let dir = crate::runtime::downloads_dir(&st.root);
            let _ = std::fs::create_dir_all(&dir);
            match open::that(&dir) {
                Ok(_) => ApiResult::ok(),
                Err(e) => ApiResult::err(format!("打开下载文件夹失败：{e}")),
            }
        }

        // 打开日志文件夹：用户要把日志发给维护人员时，不用自己去找
        // 程序目录下的 data\logs。
        "/api/log/open" => {
            let dir = st.data_dir().join("logs");
            let _ = std::fs::create_dir_all(&dir);
            match open::that(&dir) {
                Ok(_) => ApiResult::ok(),
                Err(e) => ApiResult::err(format!("打开文件夹失败：{e}")),
            }
        }

        _ => {
            write_log(
                st,
                "WARN",
                &format!("未知接口：{} {}", method.as_str(), path),
            );
            return (404, "{\"ok\":false,\"error\":\"unknown api\"}".to_string());
        }
    };

    let code = if result.ok { 200 } else { 400 };
    // 轮询接口（版本检查每 4 秒一次、同步进度每 0.5 秒一次）不记访问日志，
    // 否则一天的日志会被这些空转请求淹没，真正要查的操作反而找不到。
    if !is_quiet_path(path) {
        write_log(
            st,
            "访问",
            &format!(
                "{} {} -> {} ({}ms){}",
                method.as_str(),
                path,
                code,
                started.elapsed().as_millis(),
                result
                    .error
                    .as_deref()
                    .map(|e| format!(" 失败：{e}"))
                    .unwrap_or_default()
            ),
        );
    }
    (
        code,
        serde_json::to_string(&result).unwrap_or_else(|_| "{\"ok\":false}".to_string()),
    )
}

fn is_quiet_path(path: &str) -> bool {
    matches!(
        path,
        "/api/version"
            | "/api/log"
            | "/api/log/tail"
            | "/api/update/status"
            // 自动同步页每 2 秒轮询一次状态；记访问日志会一天刷几万条。
            | "/api/sync2/status"
            // 同步弹窗打开期间还会轮询历史/在线探测，同样不记。
            | "/api/sync2/history"
            | "/api/sync2/peers/probe"
            // 导出期间每 400ms 轮询一次进度，同样不记访问日志。
            | "/api/export/progress"
    )
}

fn fail(msg: impl Into<String>) -> (u16, String) {
    let result = ApiResult::err(msg);
    (
        400,
        serde_json::to_string(&result).unwrap_or_else(|_| "{\"ok\":false}".to_string()),
    )
}

/// 清洗字符串数组：去控制字符、去空白、去重、限量、限长（按字符数，避免中文名被截断）。
/// 把内置高频隐患库合并进项目清单（只读合并，不改磁盘文件）：
/// - 已有条目顺序与自定义项全部保留
/// - 只补内置库里新增、清单里还没有的短语
/// - 返回 `内置库新增` 便于前端提示“还差几条没写入项目”
fn merge_builtin_problems(v: &Value, library: &[(String, String)]) -> Value {
    let units = v
        .get("承租单位")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut problems: Vec<String> = v
        .get("检查问题项")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let before = problems.len();
    for (phrase, _) in library {
        if !problems.iter().any(|x| x == phrase) {
            problems.push(phrase.clone());
        }
    }
    let added = problems.len() - before;
    // 以原对象为底：按月忽略名单等后来新增的字段不能被读取合并顺手丢掉。
    let mut out = v.clone();
    if !out.is_object() {
        out = json!({});
    }
    out["承租单位"] = json!(units);
    out["检查问题项"] = json!(problems);
    out["内置库新增"] = json!(added);
    out
}
/// 当前本地月份（YYYY-MM）。东八区，避免月初 UTC 偏差。
fn current_month_label() -> String {
    chrono_like_now().chars().take(7).collect()
}

/// 已经过去的记录月份（不含当月）：新加的楼栋/单位在这些月份里本来就不存在。
/// `include_tenant` 为 true 时连承租检查月份一起算，供承租单位名单使用。
fn past_months(st: &AppState, project: &str, include_tenant: bool) -> Vec<String> {
    let current = current_month_label();
    let mut months: Vec<String> = st.record_months(project);
    if include_tenant {
        months.extend(st.tenant_record_months(project));
    }
    months.retain(|m| crate::docgen::valid_month(m) && m.as_str() < current.as_str());
    months.sort();
    months.dedup();
    months
}

/// 项目「楼栋」清单里的名称。
fn building_names(v: Option<&Value>) -> Vec<String> {
    v.and_then(|p| p.get("楼栋"))
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("名称").and_then(|n| n.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn sanitize_string_list(v: Option<&Value>, max_items: usize, max_len: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(arr) = v.and_then(|x| x.as_array()) else {
        return out;
    };
    for item in arr {
        let Some(s) = item.as_str() else { continue };
        let s = clean_controls(s, false);
        let s = s.trim();
        if s.is_empty() || s.chars().count() > max_len {
            continue;
        }
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
        if out.len() >= max_items {
            break;
        }
    }
    out
}

/// XML 1.0 不允许大部分 C0 控制字符；输入阶段先清掉，避免导出后 Word 打不开。
fn clean_controls(s: &str, allow_newlines: bool) -> String {
    s.chars()
        .filter(|c| {
            if !c.is_control() {
                true
            } else if allow_newlines {
                matches!(c, '\t' | '\n' | '\r')
            } else {
                false
            }
        })
        .collect()
}

/// 批量录入「全部系统正常」的默认记录。
/// 只处理项目里真实存在、且本月还没有记录的楼栋；已有记录原样保留。
/// 返回（本次新建的楼栋、因已有记录而跳过的楼栋、项目里找不到的楼栋）。
fn fill_normal_records(
    recs: &mut BTreeMap<String, Value>,
    proj: &Value,
    names: &[String],
    date: &str,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let buildings: BTreeMap<&str, &Value> = proj
        .get("楼栋")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|b| {
                    b.get("名称")
                        .and_then(|v| v.as_str())
                        .map(|n| (n, b))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut created = Vec::new();
    let mut skipped = Vec::new();
    let mut unknown = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw in names {
        let name = raw.trim();
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        let Some(b) = buildings.get(name) else {
            unknown.push(name.to_string());
            continue;
        };
        if recs.contains_key(name) {
            skipped.push(name.to_string());
            continue;
        }
        // 系统清单以项目基础信息为准：本月新加/删除的系统都能对上。
        let systems: Vec<Value> = b
            .get("系统")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.get("名称").and_then(|v| v.as_str()))
                    .filter(|n| !n.trim().is_empty())
                    .map(|n| json!({ "名称": n, "异常": [], "状态": "正常" }))
                    .collect()
            })
            .unwrap_or_default();
        recs.insert(
            name.to_string(),
            json!({ "日期": date, "系统": systems, "照片": [] }),
        );
        created.push(name.to_string());
    }
    (created, skipped, unknown)
}

/// 校验 YYYY-MM-DD，并按真实日历校验（含闰年）。
fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let y: u32 = s[0..4].parse().unwrap_or(0);
    let m: u32 = s[5..7].parse().unwrap_or(0);
    let d: u32 = s[8..10].parse().unwrap_or(0);
    if y == 0 || !(1..=12).contains(&m) {
        return false;
    }
    let leap = (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=days).contains(&d)
}

fn parse_query(q: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(crate::web::pct_decode(k), crate::web::pct_decode(v));
        }
    }
    map
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    // 去掉 data URL 前缀
    let s = s.split(',').next_back().unwrap_or(s);
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits = 0;
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// 合并楼栋。
///
/// * `months == None`：全部月份。源楼栋的配置、所有月份的记录和照片并入目标，然后删除源楼栋。
/// * `months == Some([...])`：只合并列出的月份。源楼栋**保留**（配置也不动），
///   其他月份的记录和照片原样留着——否则它们会变成“记录里有、配置里没有”的孤儿。
///   这种模式正是“11 月选错了楼栋，只想把这个月的数据挪过去”的场景。
fn merge_buildings(
    st: &AppState,
    project: &str,
    src: &str,
    dst: &str,
    months: Option<&[String]>,
) -> Result<usize, String> {
    if src == dst {
        return Err("源和目标不能相同".into());
    }
    let whole_building = months.is_none();

    let mut proj = st.load_project(project)?;
    let arr = proj
        .get_mut("楼栋")
        .and_then(|v| v.as_array_mut())
        .ok_or("项目数据异常")?;

    let src_idx = arr
        .iter()
        .position(|b| b.get("名称").and_then(|v| v.as_str()) == Some(src))
        .ok_or("源楼栋不存在")?;
    let dst_idx = arr
        .iter()
        .position(|b| b.get("名称").and_then(|v| v.as_str()) == Some(dst))
        .ok_or("目标楼栋不存在")?;

    let src_systems = arr[src_idx]
        .get("系统")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // 系统按名称合并（设备层已移除，配置里只有系统名）
    {
        let dst_bld = &mut arr[dst_idx];
        let dst_systems = dst_bld
            .get_mut("系统")
            .and_then(|v| v.as_array_mut())
            .ok_or("目标楼栋数据异常")?;
        for s in src_systems {
            let sname = s
                .get("名称")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !dst_systems
                .iter()
                .any(|x| x.get("名称").and_then(|v| v.as_str()) == Some(sname.as_str()))
            {
                dst_systems.push(s);
            }
        }
    }
    if whole_building {
        arr.remove(src_idx);
        // 源楼栋被整体并入目标：它所有月份的忽略项一起清掉，避免留下旧名字。
        crate::store::remove_ignored(&mut proj, crate::store::IGNORE_BUILDINGS, src);
    }

    // 先把所有月份记录读入内存；任何一个月损坏都在改动前终止。
    let all_months = st.record_months(project);
    let mut originals: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
    for m in &all_months {
        originals.push((m.clone(), st.load_record(project, m)?));
    }
    // 只处理范围内的月份：范围外的记录原样保留，不进 merged（也就不会被重写）。
    let in_scope = |m: &str| months.map(|ms| ms.iter().any(|x| x == m)).unwrap_or(true);

    // 在内存中合并记录；照片稍后按磁盘实际文件移动并回填。
    let mut merged: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
    for (m, recs) in &originals {
        if !in_scope(m) || !recs.contains_key(src) {
            continue;
        }
        let mut nr = recs.clone();
        let srec = nr.remove(src).unwrap_or_else(|| json!({}));
        let tgt = nr.entry(dst.to_string()).or_insert_with(|| {
            json!({
                "日期": "", "照片": [], "系统": [], "处理情况": ""
            })
        });
        // 日期：目标为空时沿用源记录
        if tgt
            .get("日期")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            if let Some(d) = srec.get("日期").and_then(|v| v.as_str()) {
                if !d.trim().is_empty() {
                    tgt["日期"] = json!(d);
                }
            }
        }
        // 系统合并
        if let Some(ss) = srec.get("系统").and_then(|v| v.as_array()) {
            if tgt.get("系统").and_then(|v| v.as_array()).is_none() {
                tgt["系统"] = json!([]);
            }
            if let Some(ts) = tgt.get_mut("系统").and_then(|v| v.as_array_mut()) {
                for s in ss {
                    let sn = s.get("名称").and_then(|v| v.as_str()).unwrap_or("");
                    if let Some(ex) = ts
                        .iter_mut()
                        .find(|x| x.get("名称").and_then(|v| v.as_str()) == Some(sn))
                    {
                        if s.get("状态").and_then(|v| v.as_str()) != Some("正常") {
                            ex["状态"] = json!("部分异常");
                        }
                        if let Some(sa) = s.get("异常").and_then(|v| v.as_array()) {
                            if ex.get("异常").and_then(|v| v.as_array()).is_none() {
                                ex["异常"] = json!([]);
                            }
                            if let Some(ea) = ex.get_mut("异常").and_then(|v| v.as_array_mut()) {
                                for a in sa {
                                    if !ea.contains(a) {
                                        ea.push(a.clone());
                                    }
                                }
                            }
                            // 有异常条目的系统，状态必须同步为部分异常（新版由异常条数决定状态）
                            if !sa.is_empty() {
                                ex["状态"] = json!("部分异常");
                            }
                        }
                    } else {
                        ts.push(s.clone());
                    }
                }
            }
        }
        // 处理情况拼接
        let sh = srec.get("处理情况").and_then(|v| v.as_str()).unwrap_or("");
        if !sh.is_empty() {
            let th = tgt.get("处理情况").and_then(|v| v.as_str()).unwrap_or("");
            let joined = if th.is_empty() {
                sh.to_string()
            } else if th.contains(sh) {
                th.to_string()
            } else {
                format!("{th}；{sh}")
            };
            tgt["处理情况"] = json!(joined);
        }
        merged.push((m.clone(), nr));
    }

    // 照片月份来源：记录月份 ∪ 磁盘上实际存在的照片月份。
    // 源楼栋可能“只传了照片没保存记录”（或记录后来被删），
    // 只遍历记录月份会把这些照片漏在原地，合并后既搬不过去也清理不掉。
    // 指定了月份范围时，只看范围内的（照片目录名就是月份）。
    let mut photo_months: Vec<String> = Vec::new();
    {
        let photos_root = st.data_dir().join("photos").join(AppState::safe(project));
        let mut candidates: Vec<String> = all_months.clone();
        if let Ok(rd) = std::fs::read_dir(&photos_root) {
            for e in rd.filter_map(|e| e.ok()) {
                if e.path().is_dir() {
                    if let Some(name) = e.file_name().to_str() {
                        if !candidates.iter().any(|m| m == name) {
                            candidates.push(name.to_string());
                        }
                    }
                }
            }
        }
        for m in candidates {
            if in_scope(&m) {
                photo_months.push(m);
            }
        }
    }

    // 规划并移动照片（重名自动编号，失败时回滚已移动文件）。
    let mut planned: Vec<(PathBuf, PathBuf)> = Vec::new();
    for m in &photo_months {
        let ph_src = st
            .data_dir()
            .join("photos")
            .join(AppState::safe(project))
            .join(AppState::safe(m))
            .join(AppState::safe(src));
        let ph_dst = st
            .data_dir()
            .join("photos")
            .join(AppState::safe(project))
            .join(AppState::safe(m))
            .join(AppState::safe(dst));
        if !ph_src.exists() {
            continue;
        }
        std::fs::create_dir_all(&ph_dst).map_err(|e| format!("创建照片目录失败：{e}"))?;
        for fname in st.list_photos(project, m, src) {
            let from = ph_src.join(&fname);
            let to = unique_photo_target(&ph_dst, &fname);
            planned.push((from, to));
        }
    }

    let mut moved_files: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (from, to) in &planned {
        match std::fs::rename(from, to) {
            Ok(_) => moved_files.push((from.clone(), to.clone())),
            Err(e) => {
                rollback_photos(&moved_files);
                return Err(format!("移动照片失败（{}）：{e}", from.display()));
            }
        }
    }

    // 照片落到磁盘后，用实际文件列表回填目标记录，避免记录里出现不存在的文件名。
    for (m, recs) in &mut merged {
        if let Some(tgt) = recs.get_mut(dst) {
            tgt["照片"] = json!(st.list_photos(project, m, dst));
        }
    }

    // 保存所有月份记录；任何一步失败就恢复原记录并回滚照片。
    for (m, recs) in &merged {
        if let Err(e) = st.save_record(project, m, recs) {
            for (om, odata) in &originals {
                let _ = st.save_record(project, om, odata);
            }
            rollback_photos(&moved_files);
            return Err(format!("保存 {m} 记录失败：{e}"));
        }
    }

    // 最后保存项目配置；失败则恢复记录和照片。
    if let Err(e) = st.save_project(project, &proj) {
        for (om, odata) in &originals {
            let _ = st.save_record(project, om, odata);
        }
        rollback_photos(&moved_files);
        return Err(format!("保存项目失败：{e}"));
    }

    // 成功后再清理源楼栋照片目录（含 .thumbs）。
    // 部分合并时只清理搬空的那些月份目录；没搬空（范围外）的目录原样保留。
    for m in &photo_months {
        let ph_src = st
            .data_dir()
            .join("photos")
            .join(AppState::safe(project))
            .join(AppState::safe(m))
            .join(AppState::safe(src));
        if ph_src.exists() {
            let _ = std::fs::remove_dir_all(&ph_src);
        }
    }

    Ok(merged.len())
}

fn unique_photo_target(dir: &Path, filename: &str) -> PathBuf {
    let base = Path::new(filename);
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = base
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut target = dir.join(filename);
    let mut n = 1;
    while target.exists() {
        target = if ext.is_empty() {
            dir.join(format!("{stem} ({n})"))
        } else {
            dir.join(format!("{stem} ({n}).{ext}"))
        };
        n += 1;
    }
    target
}

fn rollback_photos(moved: &[(PathBuf, PathBuf)]) {
    for (from, to) in moved.iter().rev() {
        let _ = std::fs::rename(to, from);
    }
}
fn load_standard(st: &AppState) -> Result<Value, String> {
    let custom = st.data_dir().join("standard_systems.json");
    if custom.exists() {
        let text =
            std::fs::read_to_string(&custom).map_err(|e| format!("读取标准系统库失败：{e}"))?;
        return serde_json::from_str(&text)
            .map_err(|e| format!("标准系统库数据损坏（{}）：{e}", custom.display()));
    }
    // 内置标准库
    serde_json::from_str(include_str!("../assets/standards.json"))
        .map_err(|e| format!("内置标准库异常：{e}"))
}

/// 异常类型库：{ 系统名: [异常类型...] }。
///
/// 设备层已移除，录入时直接按系统选类型、或手写描述。
/// 兼容旧格式：`{ 系统: { 设备: [类型...] } }` 读入时按出现顺序展平进系统列表，
/// 老用户自定义的类型不会丢。
/// 读取优先级：用户在页面上加/删过的 `data/anomaly_types.json` → 内置库。
/// 第一次读取且用户以前自定义过「常用短语」时，把短语迁到「其他」下（不落盘，只读合并），
/// 避免升级后用户自己加的短语凭空消失。
fn load_anomaly_types(st: &AppState) -> Result<Value, String> {
    let p = st.data_dir().join("anomaly_types.json");
    if p.exists() {
        let text = std::fs::read_to_string(&p).map_err(|e| format!("读取异常类型库失败：{e}"))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("异常类型库数据损坏（{}）：{e}", p.display()))?;
        return Ok(normalize_anomaly_types(&v));
    }
    let raw: Value = serde_json::from_str(include_str!("../assets/anomaly_types.json"))
        .map_err(|e| format!("内置异常类型库异常：{e}"))?;
    let mut lib = normalize_anomaly_types(&raw);
    // 旧版「常用短语」只对用户自定义过的（文件存在）迁移；内置那 14 条已被新库覆盖，不要重复。
    let old = st.data_dir().join("abnormal_phrases.json");
    if old.exists() {
        let builtin: Vec<String> =
            serde_json::from_str(include_str!("../assets/phrases.json")).unwrap_or_default();
        if let Some(phrases) = std::fs::read_to_string(&old)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        {
            let other = lib
                .as_object_mut()
                .ok_or("内置异常类型库格式错误")?
                .entry("其他".to_string())
                .or_insert_with(|| json!([]));
            let arr = other
                .as_array_mut()
                .ok_or("内置异常类型库「其他」格式错误")?;
            for ph in phrases {
                let ph = ph.trim();
                if !ph.is_empty()
                    && !builtin.iter().any(|b| b == ph)
                    && !arr.iter().any(|x| x == ph)
                {
                    arr.push(json!(ph));
                }
            }
        }
    }
    Ok(lib)
}

/// 清洗：去空、去重、去首尾空格；单个系统最多 200 条。
/// 兼容旧格式 `{系统: {设备: [类型]}}`：把各设备分组下的类型展平进系统列表。
/// 也兼容 `{系统: [类型]}`。非数组/对象返回空系统。
pub(crate) fn normalize_anomaly_types(v: &Value) -> Value {
    fn collect(merged: &mut Vec<String>, arr: &[Value]) {
        for t in arr.iter().filter_map(|x| x.as_str()).map(|s| s.trim()) {
            if t.is_empty() || t.chars().count() > 100 || merged.iter().any(|x| x == t) {
                continue;
            }
            merged.push(t.to_string());
            if merged.len() >= 200 {
                break;
            }
        }
    }
    let mut out = serde_json::Map::new();
    if let Some(obj) = v.as_object() {
        for (sys, val) in obj {
            let sys = sys.trim();
            if sys.is_empty() || sys.chars().count() > 80 {
                continue;
            }
            let mut merged: Vec<String> = Vec::new();
            match val {
                Value::Array(arr) => collect(&mut merged, arr),
                // 旧结构：设备名 → 类型数组。设备名不再保留，类型按出现顺序进系统列表。
                Value::Object(groups) => {
                    for arr in groups.values() {
                        if let Some(arr) = arr.as_array() {
                            collect(&mut merged, arr);
                        }
                    }
                }
                _ => continue,
            }
            out.insert(sys.to_string(), json!(merged));
        }
    }
    Value::Object(out)
}

/// 普通事件：启动、托盘、内部状态变化。
pub fn log(st: &AppState, msg: &str) {
    write_log(st, "INFO", msg);
}

/// 用户业务操作：保存、删除、导出、同步等。和普通事件分开放，
/// 排查问题时一眼能看出「谁在什么时候做了什么」。
pub fn log_op(st: &AppState, msg: &str) {
    write_log(st, "操作", msg);
}

pub fn log_warn(st: &AppState, msg: &str) {
    write_log(st, "WARN", msg);
}

fn write_log(st: &AppState, level: &str, msg: &str) {
    // 客户端可以直接调 /api/log：把换行压平，避免伪造出额外的日志行
    let msg = msg.replace(['\r', '\n'], " ");
    let msg = msg.trim();
    if msg.is_empty() {
        return;
    }
    let dir = st.data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let now = chrono_like_now();
    let date = now.get(..10).unwrap_or("unknown");
    // 按天分文件：出问题时要看的是「今天/出问题那天」，而不是翻一个
    // 越来越大的单文件。文件名固定 YYYY-MM-DD.log，方便按日期筛选。
    let p = dir.join(format!("{date}.log"));
    // 多个请求线程会同时写日志。Windows 上先 open 再格式化写入时，
    // 两行会互相穿插成半截（实测 1000 行里十几行坏）。用一把全局锁
    // 把「判断是否跨天 → 一次写完一整行」串起来，保证日志始终可读。
    static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let is_new_day = !p.exists();
    let line = format!("{now} [{level}] {msg}\n");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
    }
    if is_new_day {
        prune_logs(&dir, 90);
    }
}

/// 只保留最近 N 天的按天日志，避免常年使用后占满磁盘。
/// 只删严格符合 `YYYY-MM-DD.log` 的文件，`运行日志.log` 等旧文件不动。
fn prune_logs(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.len() == 14
                && name.ends_with(".log")
                && name.as_bytes()[..10].iter().enumerate().all(|(i, b)| {
                    if i == 4 || i == 7 {
                        *b == b'-'
                    } else {
                        b.is_ascii_digit()
                    }
                })
        })
        .collect();
    files.sort();
    let remove = files.len().saturating_sub(keep);
    for p in files.into_iter().take(remove) {
        let _ = std::fs::remove_file(p);
    }
}

/// 日志列表 + 内容。无 date 时跨天倒着取，保证「最近 N 行」不会因为
/// 刚过零点只看到 3 行。
fn log_tail(st: &AppState, date: &str, limit: usize) -> Value {
    let dir = st.data_dir().join("logs");
    let mut files: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let p = e.path();
                    let name = p.file_name()?.to_str()?.to_string();
                    if name.len() != 14 || !name.ends_with(".log") {
                        return None;
                    }
                    let d = name.trim_end_matches(".log").to_string();
                    Some((d, p))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| b.0.cmp(&a.0)); // 新的在前

    let dates: Vec<String> = files.iter().map(|(d, _)| d.clone()).collect();
    let picked: Vec<&(String, PathBuf)> = if date.is_empty() {
        files.iter().collect()
    } else {
        files.iter().filter(|(d, _)| d == date).collect()
    };

    let mut collected: Vec<String> = Vec::new();
    for (_, p) in picked {
        if collected.len() >= limit {
            break;
        }
        let Ok(text) = std::fs::read_to_string(p) else {
            continue;
        };
        let all: Vec<&str> = text.lines().collect();
        let need = limit - collected.len();
        let start = all.len().saturating_sub(need);
        let mut chunk: Vec<String> = all[start..].iter().map(|s| s.to_string()).collect();
        chunk.extend(collected);
        collected = chunk;
    }
    let mut text = collected.join("\n");
    // 单次返回给前端的内容留个上限，避免几个月日志一次塞爆页面。
    const MAX_CHARS: usize = 800_000;
    if text.chars().count() > MAX_CHARS {
        text = text
            .chars()
            .skip(text.chars().count() - MAX_CHARS)
            .collect();
    }
    json!({ "dates": dates, "date": date, "text": text })
}

fn chrono_like_now() -> String {
    // 无第三方 chrono：用系统时间格式化
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // 转本地时间（东八区）
    let secs = now + 8 * 3600;
    let days = secs / 86400;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days as i64);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
/// 在资源管理器里选中文件。
/// 必须用 raw_arg 原样传 `/select,"路径"`：std::process 会自动给参数再加一层
/// 引号并转义里面的引号，结果 explorer 认不出 /select，只会打开「此电脑」。
/// 在资源管理器里打开一个文件夹（与选中文件的 reveal_in_explorer 区分）。
fn reveal_dir_in_explorer(path: &Path) -> Result<(), String> {
    if !path.is_dir() {
        return Err("文件夹不存在".into());
    }
    open::that(path).map_err(|e| format!("打开文件夹失败：{e}"))
}

fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("文件不存在，可能已被移动或删除".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map_err(|e| format!("打开文件位置失败：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let dir = path.parent().unwrap_or(path);
        open::that(dir).map_err(|e| format!("打开文件夹失败：{e}"))
    }
}

/// 只允许打开 outputs 或系统下载文件夹里的文件，防止被拿来读任意路径。
fn allow_user_file(st: &AppState, raw: &str) -> Option<PathBuf> {
    if raw.trim().is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        return None;
    }
    let canon = p.canonicalize().ok()?;
    if !canon.is_file() {
        return None;
    }
    let ok_outputs = st
        .outputs_dir()
        .canonicalize()
        .map(|d| canon.starts_with(d))
        .unwrap_or(false);
    let dl = crate::runtime::downloads_dir(&st.root);
    let ok_downloads = dl
        .canonicalize()
        .map(|d| canon.starts_with(d))
        .unwrap_or(false);
    // 自选目录里刚下载的副本也要能定位：它已经登记在本机下载记录里。
    let ok_logged = read_download_log(&st.root).iter().any(|v| {
        v.get("path")
            .and_then(|x| x.as_str())
            .and_then(|s| Path::new(s).canonicalize().ok())
            .map(|p| p == canon)
            .unwrap_or(false)
    });
    if ok_outputs || ok_downloads || ok_logged {
        Some(canon)
    } else {
        None
    }
}

fn download_log_path(root: &Path) -> PathBuf {
    // 放在 .sync 下：它只是本机记录，里面的绝对路径不该同步到别的电脑。
    root.join("data").join(".sync").join("downloads.json")
}

fn read_download_log(root: &Path) -> Vec<Value> {
    std::fs::read(download_log_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
        .unwrap_or_default()
}

fn record_download(root: &Path, filename: &str, path: &Path, size: u64) {
    let mut items = read_download_log(root);
    items.retain(|x| {
        x.get("path")
            .and_then(|v| v.as_str())
            .map(|p| p != path.to_string_lossy())
            .unwrap_or(true)
    });
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    items.insert(
        0,
        json!({
            "filename": filename,
            "path": path.to_string_lossy(),
            "size": size,
            "ts": now,
        }),
    );
    items.truncate(50);
    let p = download_log_path(root);
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&items) {
        let _ = std::fs::write(p, bytes);
    }
}

fn unique_download_target(dir: &Path, filename: &str) -> PathBuf {
    crate::runtime::unique_path(dir, filename)
}

/// 把成品复制到指定文件夹：同名被占用时改用「文件名-进程号」，
/// 绝不因为一个锁文件让下载失败。
fn copy_to_dir(
    root: &Path,
    dir: &Path,
    filename: &str,
    src: &Path,
) -> Result<(String, PathBuf, u64), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("创建保存文件夹失败：{e}"))?;
    let mut target = dir.join(filename);
    let size = match std::fs::copy(src, &target) {
        Ok(n) => n,
        Err(_) => {
            target = unique_download_target(dir, filename);
            std::fs::copy(src, &target).map_err(|e| format!("保存到指定文件夹失败：{e}"))?
        }
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| filename.to_string());
    record_download(root, &name, &target, size);
    Ok((name, target, size))
}

fn list_downloads(root: &Path) -> Vec<Value> {
    let mut items: Vec<Value> = read_download_log(root)
        .into_iter()
        .filter(|x| {
            x.get("path")
                .and_then(|v| v.as_str())
                .map(|p| Path::new(p).is_file())
                .unwrap_or(false)
        })
        .collect();
    items.truncate(20);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_date_checks_calendar() {
        assert!(valid_date("2026-11-26"));
        assert!(valid_date("2026-01-01"));
        assert!(valid_date("2024-02-29"));
        assert!(!valid_date("2023-02-29"));
        assert!(!valid_date("2026-11-31"));
        assert!(!valid_date("2026-04-31"));
        assert!(!valid_date("2026-13-01"));
        assert!(!valid_date("2026-00-10"));
        assert!(!valid_date("2026-11-32"));
        assert!(!valid_date("2026/11/26"));
        assert!(!valid_date("2026-1-1"));
        assert!(!valid_date("2026-11-2中"));
        assert!(!valid_date("0000-01-01"));
    }

    #[test]
    fn fill_normal_records_only_fills_missing() {
        let proj = json!({
            "楼栋": [
                { "名称": "1#楼", "系统": [{ "名称": "消火栓系统" }, { "名称": "火灾自动报警系统" }] },
                { "名称": "2#楼", "系统": [] }
            ]
        });
        let mut recs = BTreeMap::new();
        recs.insert("2#楼".to_string(), json!({ "日期": "2026-12-01", "系统": [] }));
        let names = vec![
            "1#楼".to_string(),
            "2#楼".to_string(),
            "不存在的楼".to_string(),
            "1#楼".to_string(),
        ];
        let (created, skipped, unknown) =
            fill_normal_records(&mut recs, &proj, &names, "2026-12-13");
        assert_eq!(created, vec!["1#楼"]);
        assert_eq!(skipped, vec!["2#楼"]);
        assert_eq!(unknown, vec!["不存在的楼"]);
        let r = recs.get("1#楼").expect("应新建 1#楼记录");
        assert_eq!(r["日期"], "2026-12-13");
        assert_eq!(r["照片"].as_array().unwrap().len(), 0);
        let sys = r["系统"].as_array().unwrap();
        assert_eq!(sys.len(), 2);
        assert_eq!(sys[0]["状态"], "正常");
        assert!(sys[0]["异常"].as_array().unwrap().is_empty());
        // 已有记录不能被批量录入覆盖。
        assert_eq!(recs.get("2#楼").unwrap()["日期"], "2026-12-01");
    }

    #[test]
    fn fill_normal_records_handles_empty_system_list() {
        let proj = json!({ "楼栋": [{ "名称": "空系统楼", "系统": [] }] });
        let mut recs = BTreeMap::new();
        let (created, skipped, unknown) =
            fill_normal_records(&mut recs, &proj, &["空系统楼".to_string()], "2026-12-13");
        assert_eq!(created, vec!["空系统楼"]);
        assert!(skipped.is_empty() && unknown.is_empty());
        assert!(recs["空系统楼"]["系统"].as_array().unwrap().is_empty());
    }

    #[test]
    fn merge_builtin_keeps_order_and_only_appends_missing() {
        // 用户自定义项、顺序都要保留；只补内置库里缺的短语。
        let stored = json!({
            "承租单位": ["蜜雪冰城"],
            "检查问题项": ["我的自定义隐患", "灭火器过期或压力不足"]
        });
        let lib = crate::tenant_docgen::builtin_problem_library();
        let merged = merge_builtin_problems(&stored, &lib);
        let probs: Vec<&str> = merged["检查问题项"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(probs[0], "我的自定义隐患");
        assert_eq!(probs[1], "灭火器过期或压力不足");
        let builtin = crate::tenant_docgen::TENANT_PROBLEM_LIBRARY.len();
        assert_eq!(probs.len(), builtin + 1);
        // 全部内置短语都在，且没有重复
        let mut uniq = probs.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), probs.len());
        for (phrase, _) in crate::tenant_docgen::TENANT_PROBLEM_LIBRARY {
            assert!(probs.contains(phrase));
        }
        assert_eq!(merged["内置库新增"], json!(builtin - 1));
        // 幂等：再合并一次不新增
        assert_eq!(
            merge_builtin_problems(&merged, &lib)["内置库新增"],
            json!(0)
        );
        // 原始数据不被改动（只读合并）
        assert_eq!(stored["检查问题项"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn sanitize_list_dedupes_trims_and_limits() {
        let v = json!([" 灭火器过期 ", "", "疏散通道堵塞", "灭火器过期", 3]);
        assert_eq!(
            sanitize_string_list(Some(&v), 10, 20),
            vec!["灭火器过期", "疏散通道堵塞"]
        );
        let v = json!(["1", "2", "3"]);
        assert_eq!(sanitize_string_list(Some(&v), 2, 20), vec!["1", "2"]);
        let long = "中".repeat(21);
        let v = json!([long]);
        assert!(sanitize_string_list(Some(&v), 10, 20).is_empty());
        assert!(sanitize_string_list(None, 10, 20).is_empty());
    }

    #[test]
    fn control_chars_are_removed_from_names_and_text() {
        let v = json!(["a\u{1}b", "c\u{0}", " 正常\u{7f}店 "]);
        assert_eq!(
            sanitize_string_list(Some(&v), 10, 20),
            vec!["ab", "c", "正常店"]
        );
        assert_eq!(clean_controls("甲\n乙", true), "甲\n乙");
        assert_eq!(clean_controls("甲\n乙", false), "甲乙");
    }

    fn temp_state(tag: &str) -> (AppState, PathBuf) {
        let dir = crate::testutil::temp_dir(&format!("api-{tag}"));
        (AppState::new(dir.clone()), dir)
    }

    fn put_photo(st: &AppState, p: &str, m: &str, b: &str, name: &str) {
        let dir = st.photo_dir(p, m, b);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    fn seed_merge_project(st: &AppState) {
        st.save_project(
            "P",
            &json!({
                "项目名称": "P",
                "楼栋": [
                    {"名称": "消防水泵房", "系统": [{"名称": "消火栓系统"}]},
                    {"名称": "报警阀组间", "系统": [{"名称": "自动喷水灭火系统"}]}
                ]
            }),
        )
        .unwrap();
        let rec = |date: &str, sys: &str| json!({"日期": date, "照片": [], "系统": [{"名称": sys, "状态": "正常", "异常": []}], "处理情况": ""});
        let mut oct = BTreeMap::new();
        oct.insert("消防水泵房".to_string(), rec("2026-10-09", "消火栓系统"));
        st.save_record("P", "2026-10", &oct).unwrap();
        let mut nov = BTreeMap::new();
        nov.insert("消防水泵房".to_string(), rec("2026-11-09", "消火栓系统"));
        nov.insert(
            "报警阀组间".to_string(),
            rec("2026-11-10", "自动喷水灭火系统"),
        );
        st.save_record("P", "2026-11", &nov).unwrap();
        put_photo(st, "P", "2026-10", "消防水泵房", "oct.jpg");
        put_photo(st, "P", "2026-11", "消防水泵房", "nov.jpg");
    }

    /// 指定月份合并：只动那个月，源楼栋保留，其他月份的记录和照片原样不动。
    /// 这正是“11 月选错了楼栋，只想把这个月的数据挪过去”的场景。
    #[test]
    fn merge_single_month_keeps_source_building_and_other_months() {
        let (st, _dir) = temp_state("merge_month");
        seed_merge_project(&st);

        let months = vec!["2026-11".to_string()];
        merge_buildings(&st, "P", "消防水泵房", "报警阀组间", Some(&months)).unwrap();

        // 源楼栋还在配置里
        let proj = st.load_project("P").unwrap();
        let names: Vec<&str> = proj["楼栋"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["名称"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"消防水泵房"));
        assert!(names.contains(&"报警阀组间"));

        // 11 月：源楼栋记录已并入目标，照片也搬过去了
        let nov = st.load_record("P", "2026-11").unwrap();
        assert!(!nov.contains_key("消防水泵房"));
        let tgt = &nov["报警阀组间"];
        assert_eq!(tgt["系统"].as_array().unwrap().len(), 2);
        assert_eq!(tgt["照片"], json!(["nov.jpg"]));
        assert!(st
            .list_photos("P", "2026-11", "报警阀组间")
            .contains(&"nov.jpg".to_string()));
        assert!(st.list_photos("P", "2026-11", "消防水泵房").is_empty());

        // 10 月：记录和照片完全不动
        let oct = st.load_record("P", "2026-10").unwrap();
        assert!(oct.contains_key("消防水泵房"));
        assert!(!oct.contains_key("报警阀组间"));
        assert_eq!(
            st.list_photos("P", "2026-10", "消防水泵房"),
            vec!["oct.jpg".to_string()]
        );
    }

    /// 不传月份 = 全部月份合并（旧行为）：源楼栋被删除，所有月份记录都并入。
    #[test]
    fn merge_all_months_removes_source_building() {
        let (st, _dir) = temp_state("merge_all");
        seed_merge_project(&st);

        merge_buildings(&st, "P", "消防水泵房", "报警阀组间", None).unwrap();

        let proj = st.load_project("P").unwrap();
        let names: Vec<&str> = proj["楼栋"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["名称"].as_str().unwrap())
            .collect();
        assert!(!names.contains(&"消防水泵房"));
        for m in ["2026-10", "2026-11"] {
            let recs = st.load_record("P", m).unwrap();
            assert!(!recs.contains_key("消防水泵房"), "{m} 源记录应已并入");
            assert!(recs.contains_key("报警阀组间"), "{m} 目标应有记录");
        }
        assert_eq!(
            st.list_photos("P", "2026-10", "报警阀组间"),
            vec!["oct.jpg".to_string()]
        );
        assert_eq!(
            st.list_photos("P", "2026-11", "报警阀组间"),
            vec!["nov.jpg".to_string()]
        );
    }

    #[test]
    fn anomaly_types_normalized_and_builtin_loads() {
        // 清洗：去空、去重、去首尾空格；旧「系统 → 设备」结构展平进系统列表
        let v = json!({
            "消火栓系统": [" 栓口水压不足 ", "", "栓口水压不足", 3],
            "火灾自动报警系统": { "火灾探测器": ["探测器故障或误报", " 探测器故障或误报 "], "": ["x"], "坏值": 1 },
            "": ["x"]
        });
        let n = normalize_anomaly_types(&v);
        assert_eq!(n["消火栓系统"], json!(["栓口水压不足"]));
        let alarm: Vec<&str> = n["火灾自动报警系统"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert_eq!(alarm.len(), 2, "旧设备分组下的类型应全部展平：{alarm:?}");
        assert!(alarm.contains(&"探测器故障或误报"));
        assert!(alarm.contains(&"x"));
        assert!(n.get("").is_none());
        // 内置库非空，且为「系统 → 类型」扁平结构；「其他」分类存在（灭火器等非系统隐患挂这里）
        let st_dir = crate::testutil::temp_dir("api-anomaly-types");
        let st = AppState::new(st_dir.clone());
        let lib = load_anomaly_types(&st).unwrap();
        let obj = lib.as_object().unwrap();
        assert!(obj.len() >= 10);
        assert!(obj
            .iter()
            .all(|(_, v)| v.as_array().map(|a| !a.is_empty()).unwrap_or(false)));
        assert!(obj.contains_key("其他"));
        let fds = lib["火灾自动报警系统"].as_array().unwrap();
        assert!(fds.iter().any(|t| t == "探测器故障或误报"));
        let _ = std::fs::remove_dir_all(st_dir);
    }
}
