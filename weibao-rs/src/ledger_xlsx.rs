//! 隐患台账 Excel 版：12 列横版台账 + 按承租单位连排的隐患内容与现场照片。
//!
//! 与 Word 版共用 `ledger_docgen::collect_sheet_data`，保证两边单位顺序、
//! 隐患等级、整改建议、照片分组完全一致。照片每行 3 张，按 3:4 放大。

use crate::store::AppState;
use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Image, Workbook};
use serde_json::{json, Value};
use std::path::PathBuf;

const HEADERS: [&str; 12] = [
    "序号",
    "部门/院系",
    "排查时间",
    "排查项目",
    "存在的安全隐患",
    "隐患等级",
    "整改措施",
    "整改时限",
    "责任人",
    "整改处理结果",
    "销号时间",
    "备注",
];

const WIDTHS: [f64; 12] = [
    6.0, 14.0, 14.0, 10.0, 44.0, 9.0, 44.0, 14.0, 10.0, 12.0, 14.0, 10.0,
];

const FONT: &str = "仿宋";
// 照片按 3:4 放大到约 150×200 像素，每行 3 张。
const PHOTO_W: f64 = 150.0;
const PHOTO_H: f64 = 200.0;
const PHOTO_ROW_HEIGHT: f64 = 155.0;

fn xe(e: rust_xlsxwriter::XlsxError) -> String {
    format!("生成 Excel 失败：{e}")
}

pub fn export(
    st: &AppState,
    project: &str,
    month: &str,
    sort_key: &str,
    task: Option<&str>,
) -> Result<Value, String> {
    let _export_guard = st.lock_exports();
    st.export_task_report(task, 5, "正在读取承租单位检查记录");
    let data = crate::ledger_docgen::collect_sheet_data(st, project, month, sort_key)?;

    st.export_task_report(task, 20, "正在准备现场照片（首次较慢）");
    crate::ledger_docgen::prepare_thumbnails(st, project, month, &data.hazard_tenants, task);

    let mut wb = Workbook::new();
    let header_fmt = Format::new()
        .set_font_name(FONT)
        .set_font_size(11)
        .set_bold()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(FormatBorder::Thin)
        .set_background_color("#D9E2F3");
    let center_fmt = Format::new()
        .set_font_name(FONT)
        .set_font_size(10.5)
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(FormatBorder::Thin);
    let left_fmt = Format::new()
        .set_font_name(FONT)
        .set_font_size(10.5)
        .set_align(FormatAlign::Left)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(FormatBorder::Thin);
    let unit_fmt = Format::new()
        .set_font_name(FONT)
        .set_font_size(11)
        .set_bold()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap()
        .set_border(FormatBorder::Thin)
        .set_background_color("#F2F5F9");

    // ---------- Sheet1：12 列台账 ----------
    {
        let ws = wb.add_worksheet();
        ws.set_name("隐患排查整改台账").map_err(xe)?;
        ws.set_landscape();
        ws.set_paper_size(9); // A4
        ws.set_margins(0.4, 0.4, 0.5, 0.5, 0.2, 0.2);
        for (i, w) in WIDTHS.iter().enumerate() {
            ws.set_column_width(i as u16, *w).map_err(xe)?;
        }
        ws.set_row_height(0, 32.0).map_err(xe)?;
        for (j, title) in HEADERS.iter().enumerate() {
            ws.write_string_with_format(0, j as u16, *title, &header_fmt)
                .map_err(xe)?;
        }

        st.export_task_report(task, 66, "正在写入 12 列台账表格");
        for (i, row) in data.rows.iter().enumerate() {
            let r = (i + 1) as u32;
            let values = [
                format!("{}", i + 1),
                String::new(),
                row.date.clone(),
                "消防安全".to_string(),
                format!("{}：{}", row.tenant, row.problem),
                row.level.clone(),
                row.advice.clone(),
                row.deadline.clone(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ];
            for (j, text) in values.iter().enumerate() {
                let fmt = if j == 4 || j == 6 {
                    &left_fmt
                } else {
                    &center_fmt
                };
                ws.write_string_with_format(r, j as u16, text, fmt)
                    .map_err(xe)?;
            }
            ws.set_row_height(r, 42.0).map_err(xe)?;
            if i % 50 == 0 {
                let pct = 66 + ((i + 1) * 14 / data.rows.len().max(1)) as u8;
                st.export_task_report(
                    task,
                    pct,
                    &format!("正在写入台账 {}/{} 条", i + 1, data.rows.len()),
                );
            }
        }
        ws.set_freeze_panes(1, 0).map_err(xe)?;
        ws.autofilter(0, 0, data.rows.len() as u32, 11)
            .map_err(xe)?;
        let _ = ws.set_repeat_rows(0, 0);
    }

    // ---------- Sheet2：隐患内容 + 现场照片 ----------
    {
        let ws = wb.add_worksheet();
        ws.set_name("隐患内容与现场照片").map_err(xe)?;
        ws.set_landscape();
        ws.set_paper_size(9);
        ws.set_margins(0.4, 0.4, 0.5, 0.5, 0.2, 0.2);
        ws.set_column_width(0, 20.0).map_err(xe)?;
        ws.set_column_width(1, 58.0).map_err(xe)?;
        for c in 2..=4u16 {
            ws.set_column_width(c, 22.0).map_err(xe)?;
        }
        ws.set_row_height(0, 30.0).map_err(xe)?;
        ws.write_string_with_format(0, 0, "部门/院系", &header_fmt)
            .map_err(xe)?;
        ws.write_string_with_format(0, 1, "存在的安全隐患", &header_fmt)
            .map_err(xe)?;
        ws.merge_range(0, 2, 0, 4, "现场照片", &header_fmt)
            .map_err(xe)?;

        st.export_task_report(task, 82, "正在排版隐患内容与照片");
        let mut r: u32 = 1;
        for tenant in &data.hazard_tenants {
            let trows: Vec<&crate::ledger_docgen::HazardRow> =
                data.rows.iter().filter(|x| x.tenant == *tenant).collect();
            if trows.is_empty() {
                continue;
            }
            let start = r;
            // 单位行：隐患内容连排，与 Word 版一致（1.问题 ｜ 2.问题）。
            let mut content = String::new();
            for (k, row) in trows.iter().enumerate() {
                if k > 0 {
                    content.push_str(" ｜ ");
                }
                content.push_str(&format!("{}.{}", k + 1, row.problem));
            }
            ws.write_string_with_format(r, 1, &content, &left_fmt)
                .map_err(xe)?;
            ws.set_row_height(r, 46.0).map_err(xe)?;
            r += 1;

            // 该单位所有照片，每行 3 张放大。
            let thumbs = tenant_thumbs(st, project, month, tenant);
            for chunk in thumbs.chunks(3) {
                ws.set_row_height(r, PHOTO_ROW_HEIGHT).map_err(xe)?;
                for (i, p) in chunk.iter().enumerate() {
                    if let Ok(img) = Image::new(p) {
                        let img = img.set_scale_to_size(PHOTO_W, PHOTO_H, true);
                        ws.insert_image(r, 2 + i as u16, &img).map_err(xe)?;
                    }
                }
                r += 1;
            }
            // 单位名纵向合并，覆盖内容行与照片行。
            let last = r - 1;
            if last > start {
                ws.merge_range(start, 0, last, 0, tenant.as_str(), &unit_fmt)
                    .map_err(xe)?;
            } else {
                ws.write_string_with_format(start, 0, tenant.as_str(), &unit_fmt)
                    .map_err(xe)?;
            }
            r += 1; // 单位之间空一行
            let pct = 82 + (r.min(1000) / 20) as u8;
            st.export_task_report(task, pct.min(92), &format!("正在排版：{tenant}"));
        }
    }

    let out_dir = st.outputs_dir();
    let mm = crate::docgen::month_compact(month);
    let file_base = AppState::safe(&data.pname);
    let out_path = out_dir.join(format!("{file_base}校园安全隐患排查整改台账{mm}.xlsx"));

    st.export_task_report(task, 94, "正在保存 Excel 文件");
    wb.save(&out_path)
        .map_err(|e| format!("保存 Excel 失败：{e}"))?;

    Ok(json!({
        "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
        "path": crate::docgen::download_url(&out_path, &st.root),
        "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
    }))
}

fn tenant_thumbs(st: &AppState, project: &str, month: &str, tenant: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for fname in st.list_tenant_photos(project, month, tenant) {
        if let Some(p) = st.tenant_fit_thumb(project, month, tenant, &fname, 2400) {
            out.push(p);
        }
    }
    out
}
