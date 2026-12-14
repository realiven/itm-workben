//! 照片打包导出：按月份和类型把现场照片压缩成 ZIP。
//!
//! 目录结构固定为：
//! - `月份/实测记录照片/楼栋/文件`
//! - `月份/租赁单位检查照片/承租单位/文件`
//!
//! 设计原则：
//! - 只读取当前项目的标准照片目录，不信任 JSON 里的文件名；
//! - `.thumbs` 缓存不导出，用户拿到的是原图；
//! - ZIP 内目录名与磁盘目录名使用同一套清洗规则，避免 `/`、`..` 把包内路径拆开；
//! - 楼栋/单位重名只打包一次，避免同一批照片出现两份；
//! - 包内按资源管理器习惯排序（数字按数值：2 在 10 前）；
//! - ZIP 内重复文件名自动追加序号，保证包内路径唯一；
//! - 没有照片时明确报错，避免生成空包让用户误以为导出成功；
//! - 无法识别的图片文件跳过并在结果里说明，不让一个坏文件拖垮整包；
//! - 先写临时文件再整体替换，中断不会留下损坏的 ZIP。

use crate::docgen::{download_url, month_compact, valid_month};
use crate::store::{natural_cmp, AppState};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

const FIRE_LABEL: &str = "实测记录照片";
const TENANT_LABEL: &str = "租赁单位检查照片";
const ALL_LABEL: &str = "全部照片";

pub struct PhotoExportResult {
    pub filename: String,
    pub path: PathBuf,
    pub download_url: String,
    pub size: u64,
    pub photos: usize,
    pub skipped: usize,
    pub kind_label: String,
    pub groups: Vec<Value>,
}

struct PhotoScope {
    group: &'static str,
    /// 界面上的名称，用于提示文案
    name: String,
    /// ZIP 内与磁盘一致的目录名
    dir_name: String,
    dir: PathBuf,
}

fn kind_allowed(kind: &str) -> bool {
    matches!(kind, "all" | "fire" | "tenant")
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "fire" => FIRE_LABEL,
        "tenant" => TENANT_LABEL,
        _ => ALL_LABEL,
    }
}

fn push_scope(
    out: &mut Vec<PhotoScope>,
    seen: &mut BTreeSet<(String, String)>,
    group: &'static str,
    name: &str,
    dir: PathBuf,
) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let dir_name = AppState::safe(name);
    // 楼栋/单位允许重名，但同一目录只应打包一次；否则每张照片都会重复出现。
    if !seen.insert((group.to_string(), dir_name.clone())) {
        return;
    }
    out.push(PhotoScope {
        group,
        name: name.to_string(),
        dir_name,
        dir,
    });
}

fn photo_scopes(st: &AppState, project: &str, month: &str, kind: &str) -> Vec<PhotoScope> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    if kind == "all" || kind == "fire" {
        for name in st
            .load_project(project)
            .ok()
            .and_then(|v| v.get("楼栋").and_then(Value::as_array).cloned())
            .unwrap_or_default()
        {
            if let Some(name) = name.get("名称").and_then(Value::as_str) {
                push_scope(
                    &mut out,
                    &mut seen,
                    FIRE_LABEL,
                    name,
                    st.photo_dir(project, month, name),
                );
            }
        }
    }
    if kind == "all" || kind == "tenant" {
        for name in st
            .load_tenant_base(project)
            .ok()
            .and_then(|v| v.get("承租单位").and_then(Value::as_array).cloned())
            .unwrap_or_default()
        {
            if let Some(name) = name.as_str() {
                push_scope(
                    &mut out,
                    &mut seen,
                    TENANT_LABEL,
                    name,
                    st.tenant_photo_dir(project, month, name),
                );
            }
        }
    }
    out
}

fn unique_entry(
    month: &str,
    group: &str,
    stem: &str,
    ext: &str,
    dir_name: &str,
    used: &mut BTreeSet<String>,
) -> String {
    let mut entry = format!("{month}/{group}/{dir_name}/{stem}.{ext}");
    if used.insert(entry.clone()) {
        return entry;
    }
    let mut n = 1;
    loop {
        entry = format!("{month}/{group}/{dir_name}/{stem} ({n}).{ext}");
        if used.insert(entry.clone()) {
            return entry;
        }
        n += 1;
    }
}

/// 只读文件头做格式判断，避免为了校验把整张照片再解码一遍。
fn image_magic_ok(head: &[u8]) -> bool {
    head.starts_with(&[0xff, 0xd8, 0xff])
        || head.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
        || head.starts_with(b"BM")
}

fn file_looks_like_image(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    let n = f.read(&mut head).unwrap_or(0);
    image_magic_ok(&head[..n])
}

fn push_photo(
    month: &str,
    scope: &PhotoScope,
    file_name: &str,
    file: &Path,
    zip: &mut zip::ZipWriter<std::fs::File>,
    used: &mut BTreeSet<String>,
    groups: &mut Vec<Value>,
) -> Result<(), String> {
    let ext = file
        .extension()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default();
    if ext.is_empty() {
        return Ok(());
    }
    let mut src =
        std::fs::File::open(file).map_err(|e| format!("读取照片失败（{file_name}）：{e}"))?;
    let stem = file
        .file_stem()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default();
    let entry = unique_entry(month, scope.group, &stem, &ext, &scope.dir_name, used);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(&entry, opts)
        .map_err(|e| format!("写入照片失败（{entry}）：{e}"))?;
    // 边读边写，不把整张照片读进内存；导出上千张时内存占用更平稳。
    std::io::copy(&mut src, zip)
        .map_err(|e| format!("写入照片内容失败（{entry}）：{e}"))?;

    let idx = match groups
        .iter()
        .position(|g| g.get("类型").and_then(Value::as_str) == Some(scope.group))
    {
        Some(i) => i,
        None => {
            groups.push(json!({
                "类型": scope.group,
                "数量": 0,
                "来源": [],
            }));
            groups.len() - 1
        }
    };
    let g = &mut groups[idx];
    let old = g.get("数量").and_then(Value::as_u64).unwrap_or(0);
    g["数量"] = json!(old + 1);
    let label = format!("{}/{name}", scope.group, name = scope.dir_name);
    if let Some(arr) = g.get_mut("来源").and_then(Value::as_array_mut) {
        if !arr.iter().any(|v| v.as_str() == Some(label.as_str())) {
            arr.push(json!(label));
        }
    }
    Ok(())
}

fn collect_photos<'a>(
    st: &AppState,
    scopes: &'a [PhotoScope],
    task: Option<&str>,
) -> (Vec<(&'a PhotoScope, String, PathBuf)>, usize) {
    let total = scopes.len().max(1);
    let mut files = Vec::new();
    let mut skipped = 0usize;
    for (idx, scope) in scopes.iter().enumerate() {
        if let Ok(rd) = std::fs::read_dir(&scope.dir) {
            for e in rd.filter_map(Result::ok) {
                let p = e.path();
                if !p.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let ext = p
                    .extension()
                    .map(|x| x.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "bmp") {
                    continue;
                }
                if !file_looks_like_image(&p) {
                    skipped += 1;
                    continue;
                }
                files.push((scope, name, p));
            }
        }
        st.export_task_report(
            task,
            ((idx + 1) * 50 / total).min(50) as u8,
            &format!("正在扫描 {}：{}", scope.group, scope.name),
        );
    }
    files.sort_by(|a, b| {
        a.0.group
            .cmp(b.0.group)
            .then_with(|| natural_cmp(&a.0.dir_name, &b.0.dir_name))
            .then_with(|| natural_cmp(&a.1, &b.1))
    });
    (files, skipped)
}

fn source_keys(v: &Value) -> Vec<String> {
    v.get("来源")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|x| x.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn sort_groups(mut groups: Vec<Value>) -> Vec<Value> {
    groups.sort_by(|a, b| {
        let ka = a.get("类型").and_then(Value::as_str).unwrap_or("");
        let kb = b.get("类型").and_then(Value::as_str).unwrap_or("");
        ka.cmp(kb).then_with(|| source_keys(a).cmp(&source_keys(b)))
    });
    for g in &mut groups {
        if let Some(arr) = g.get_mut("来源").and_then(Value::as_array_mut) {
            arr.sort_by(|a, b| natural_cmp(a.as_str().unwrap_or(""), b.as_str().unwrap_or("")));
        }
    }
    groups
}

/// 文件名精确到秒；同一秒再导一次时追加序号，避免覆盖上一份。
fn unique_output(out_dir: &Path, filename: String) -> (String, PathBuf) {
    let mut path = out_dir.join(&filename);
    if !path.exists() {
        return (filename, path);
    }
    let stem = filename.strip_suffix(".zip").unwrap_or(&filename);
    let mut n = 2;
    loop {
        let name = format!("{stem}_{n}.zip");
        path = out_dir.join(&name);
        if !path.exists() {
            return (name, path);
        }
        n += 1;
    }
}

fn write_zip(
    st: &AppState,
    project_name: &str,
    month: &str,
    kind: &str,
    task: Option<&str>,
    scopes: Vec<PhotoScope>,
) -> Result<PhotoExportResult, String> {
    let (files, skipped) = collect_photos(st, &scopes, task);
    if files.is_empty() {
        if skipped > 0 {
            return Err(format!(
                "{}里没有可识别的图片（{} 个文件已损坏或格式不支持）",
                kind_label(kind),
                skipped
            ));
        }
        return Err(format!("{}没有可导出的照片", kind_label(kind)));
    }

    let out_dir = st.outputs_dir();
    std::fs::create_dir_all(&out_dir).map_err(|e| format!("创建导出目录失败：{e}"))?;
    let base = format!(
        "{}{}_照片包_{}_{kind}.zip",
        AppState::safe(project_name),
        month_compact(month),
        crate::api_now_stamp()
    );
    let (filename, out_path) = unique_output(&out_dir, base);
    let tmp_path = out_path.with_extension("zip.tmp");

    st.export_task_report(task, 55, "正在创建照片包");
    let result = (|| -> Result<(usize, Vec<Value>), String> {
        let file = std::fs::File::create(&tmp_path).map_err(|e| format!("创建照片包失败：{e}"))?;
        let mut zip = zip::ZipWriter::new(file);
        let total_files = files.len();
        let mut used = BTreeSet::new();
        let mut groups = Vec::new();
        for (i, (scope, file_name, path)) in files.into_iter().enumerate() {
            push_photo(
                month,
                scope,
                &file_name,
                &path,
                &mut zip,
                &mut used,
                &mut groups,
            )?;
            st.export_task_report(
                task,
                (55 + ((i + 1) * 35 / total_files).min(35)) as u8,
                &format!("正在打包 {}（{}/{total_files}）", scope.group, i + 1),
            );
        }
        zip.finish().map_err(|e| format!("完成照片包失败：{e}"))?;
        Ok((used.len(), groups))
    })();

    let (photos, groups) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    };
    std::fs::rename(&tmp_path, &out_path).map_err(|e| format!("保存照片包失败：{e}"))?;
    let size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    st.export_task_report(task, 95, "照片包已生成");
    Ok(PhotoExportResult {
        filename,
        path: out_path.clone(),
        download_url: download_url(&out_path, &st.root),
        size,
        photos,
        skipped,
        kind_label: kind_label(kind).to_string(),
        groups: sort_groups(groups),
    })
}

pub fn export_zip(
    st: &AppState,
    project: &str,
    month: &str,
    kind: &str,
    task: Option<&str>,
) -> Result<PhotoExportResult, String> {
    if !kind_allowed(kind) {
        return Err("照片类型不正确".into());
    }
    if !valid_month(month) {
        return Err("月份格式不正确（应为 YYYY-MM）".into());
    }
    if project.trim().is_empty() {
        return Err("请选择项目".into());
    }
    // 先确认项目存在：否则只会得到“没有照片”，用户会以为是照片丢了。
    // 保留原始错误（不存在 / 数据损坏），不要让损坏的项目被误报成“没有照片”。
    let proj = st
        .load_project(project)
        .map_err(|e| format!("{e}（{project}）"))?;
    let project_name = proj
        .get("项目名称")
        .and_then(Value::as_str)
        .unwrap_or(project);
    st.export_task_report(task, 5, "正在读取照片来源");
    let scopes = photo_scopes(st, project, month, kind);
    write_zip(st, project_name, month, kind, task, scopes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kind_labels_and_validation() {
        assert_eq!(kind_label("fire"), FIRE_LABEL);
        assert_eq!(kind_label("tenant"), TENANT_LABEL);
        assert_eq!(kind_label("all"), ALL_LABEL);
        assert!(kind_allowed("all"));
        assert!(kind_allowed("fire"));
        assert!(kind_allowed("tenant"));
        assert!(!kind_allowed(""));
        assert!(!kind_allowed("pdf"));
    }

    #[test]
    fn unique_entry_prevents_zip_path_collision() {
        let mut used = BTreeSet::new();
        let first = unique_entry("2026-11", FIRE_LABEL, "photo", "jpg", "A栋", &mut used);
        let second = unique_entry("2026-11", FIRE_LABEL, "photo", "jpg", "A栋", &mut used);
        assert_eq!(first, format!("2026-11/{FIRE_LABEL}/A栋/photo.jpg"));
        assert_eq!(second, format!("2026-11/{FIRE_LABEL}/A栋/photo (1).jpg"));
        assert_eq!(used.len(), 2);
    }

    #[test]
    fn sort_groups_orders_type_and_sources() {
        let groups = vec![
            json!({"类型": TENANT_LABEL, "来源": ["B", "A"], "数量": 2}),
            json!({"类型": FIRE_LABEL, "来源": ["B", "A"], "数量": 2}),
        ];
        let out = sort_groups(groups);
        assert_eq!(out[0]["类型"], FIRE_LABEL);
        assert_eq!(out[0]["来源"][0], "A");
    }

    #[test]
    fn sort_groups_uses_explorer_order() {
        let groups = vec![json!({
            "类型": FIRE_LABEL,
            "来源": [format!("{FIRE_LABEL}/10栋"), format!("{FIRE_LABEL}/2栋")],
            "数量": 2
        })];
        let out = sort_groups(groups);
        assert_eq!(out[0]["来源"][0], format!("{FIRE_LABEL}/2栋"));
    }

    #[test]
    fn image_magic_accepts_common_formats() {
        assert!(image_magic_ok(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(image_magic_ok(&[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a
        ]));
        assert!(image_magic_ok(b"BM1234"));
        assert!(!image_magic_ok(b"not an image"));
        assert!(!image_magic_ok(&[]));
    }

    #[test]
    fn push_scope_drops_duplicate_names() {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        push_scope(&mut out, &mut seen, FIRE_LABEL, "2栋", PathBuf::from("a"));
        push_scope(&mut out, &mut seen, FIRE_LABEL, " 2栋 ", PathBuf::from("a"));
        push_scope(&mut out, &mut seen, FIRE_LABEL, "A/B栋", PathBuf::from("b"));
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].dir_name, "A_B栋");
    }
}
