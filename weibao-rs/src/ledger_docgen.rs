//! 校园安全隐患排查整改台账 Word（横版仿宋）
//!
//! 版式（用户定稿）：
//!   - A4 横版，上下左右 2cm，全文仿宋
//!   - 大标题：项目名称 + 校园安全隐患排查整改台账，三号加粗居中
//!   - 标题下一行：小四，左空 4 格「单位：项目名称」，
//!     右端「日期：本月最晚检查日期」，行尾再空 4 格
//!   - 12 列表格：表头小四加粗，正文五号居中；一条隐患一行
//!   - 表格后另起一页：连续序号列出的隐患内容，每个单位的隐患列完后接现场照片

use crate::docgen::{
    self, cell, esc, page_break, para, row_end, row_start, table_end, table_start, CellOpts,
    DocBuilder, PageLayout,
};
use crate::store::{ApiResult, AppState};
use crate::tenant_docgen::{
    fitted_dims, load_problem_library, parse_tenant_sort, photo_spans, problems_of,
    recommend_advice, sort_tenants, status_of, strip_leading_number, ADVICE_FALLBACK,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

const FONT_FS: &str = "仿宋";
const SZ_TITLE: u32 = 32; // 三号 16pt
const SZ_SMALL4: u32 = 24; // 小四 12pt
const SZ_5: u32 = 21; // 五号 10.5pt

/// A4 横版正文宽度：16838 - 2cm × 2 = 14570 twips。
const CONTENT_W: u32 = 14570;

/// 12 列宽度。固定列按用户要求留白；剩余宽度由
/// 「存在的安全隐患」和「整改措施」平分。
fn column_widths() -> [u32; 12] {
    const FIXED: u32 = 700 + 1300 + 1300 + 1200 + 660 + 1300 + 940 + 940 + 1300 + 700;
    let main = (CONTENT_W - FIXED) / 2;
    [
        700,  // 序号：够 2 位数
        1300, // 部门/院系：同排查时间
        1300, // 排查时间：2026-11-29
        1200, // 排查项目：消防安全（4 字，避免换行）
        main, // 存在的安全隐患
        660,  // 隐患等级：2 字
        main, // 整改措施
        1300, // 整改时限：同排查时间
        940,  // 责任人：3 字
        940,  // 整改处理结果：3 字
        1300, // 销号时间：同排查时间
        700,  // 备注：2 字
    ]
}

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

pub(crate) struct HazardRow {
    pub tenant: String,
    pub date: String,
    pub problem: String,
    pub advice: String,
    pub level: String,
    pub deadline: String,
}

// ---------- 隐患等级 / 整改时限 ----------
//
// 等级按隐患的实际内容判断，优先级从高到低：
//   1. 危及疏散、灭火供水、报警、防火分隔、违规住人/充电/危化品 → 高
//   2. 记录、状态卡、制度类管理问题 → 低（先于中风险判断，
//      避免“灭火器无检查记录”因为出现“灭火器”被判为中）
//   3. 器材缺失/过期、电气、培训、厨房等一般隐患 → 中
//
// 整改时限按“整改动作”判断：
//   30日：管网/水泵/电源、防火分隔、逃生口改造、电气线路整改等大修大改；
//   7日 ：需要采购、更换、专业维修或组织培训；
//   1日 ：清理、移除、关闭、归位、补记录等可立即完成的动作。

struct ClassRule {
    re: regex::Regex,
    value: &'static str,
}

fn level_rules() -> &'static [ClassRule] {
    static RULES: std::sync::OnceLock<Vec<ClassRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| {
        LEVEL_RULES
            .iter()
            .map(|(pattern, value)| ClassRule {
                re: regex::Regex::new(pattern).expect("隐患等级规则正则必须有效"),
                value,
            })
            .collect()
    })
}

const LEVEL_RULES: &[(&str, &str)] = &[
    // 高风险
    (r"安全出口.*(锁闭|封堵|数量不足|无法开启)", "高"),
    (
        r"疏散(通道|楼梯|楼梯间|走道).*(堆放|堵塞|占用|锁闭|封闭)",
        "高",
    ),
    (r"(消火栓|消防栓).*(无水|压力不足)", "高"),
    (
        r"(消防水泵|稳压|消防水池|消防水箱|水泵接合器|消防电源).*(故障|失效|不足|未处于自动|不能)",
        "高",
    ),
    (r"防火卷帘.*(不能正常工作|故障|损坏)", "高"),
    (
        r"(手报|消报|手动报警|声光报警|火灾探测器).*(不能正常工作|故障|失效|误报)",
        "高",
    ),
    (r"防火封堵|未封堵|孔洞.*(未|没有)", "高"),
    (r"(防盗窗|广告牌).*(逃生口|逃生窗|遮挡)", "高"),
    (r"违规住人|夹层住人", "高"),
    (r"电动自行车.*(室内|楼道|楼梯间)|室内.*充电", "高"),
    (r"易燃易爆|危险品", "高"),
    (r"燃气.*(泄漏|阀门未关闭)", "高"),
    (r"消防设施.*(停用|擅自停用)", "高"),
    (r"动火.*(未审批|无监护)", "高"),
    (r"消防控制室.*无人值班", "高"),
    (r"消防车通道.*(占用|堵塞|被占用)", "高"),
    (r"上月检查.*未整改", "高"),
    // 低风险：记录、状态卡、制度类（必须排在中风险之前）
    (
        r"状态卡|检查卡|检查记录|巡查记录|维保记录|台账|制度|责任人|记录",
        "低",
    ),
    // 中风险
    (r"灭火器", "中"),
    (r"安全出口灯具|疏散指示|应急照明", "中"),
    (r"防火门|闭门器|顺序器", "中"),
    (
        r"(消火栓|消防栓).*(缺少|缺失|丢失|损坏|柜门|箱门|遮挡|堵塞|堆放|灭火器)",
        "中",
    ),
    (r"水带|水枪|连接头", "中"),
    (r"电气|电线|插座|配电箱|大功率|线路", "中"),
    (r"培训|演练", "中"),
    (r"油烟|厨房", "中"),
    (r"仓库|堆垛", "中"),
    (r"燃气|软管|灶具", "中"),
    (r"消防器材.*挪用|灭火器.*挪用", "中"),
    (r"消防设施.*(故障|报修)", "中"),
    (r"标志|标识", "中"),
];

fn deadline_rules() -> &'static [ClassRule] {
    static RULES: std::sync::OnceLock<Vec<ClassRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| {
        DEADLINE_RULES
            .iter()
            .map(|(pattern, value)| ClassRule {
                re: regex::Regex::new(pattern).expect("整改时限规则正则必须有效"),
                value,
            })
            .collect()
    })
}

const DEADLINE_RULES: &[(&str, &str)] = &[
    // 30日：大修大改
    (r"(消火栓|消防栓).*(无水|压力不足)", "30日"),
    (
        r"消防水泵|稳压|消防水池|消防水箱|水泵接合器|消防电源",
        "30日",
    ),
    (r"防火卷帘", "30日"),
    (r"防火封堵|未封堵|孔洞|防火分隔|管道井", "30日"),
    (r"安全出口.*(数量不足|不足)", "30日"),
    (r"疏散门.*(开启方向|方向错误)", "30日"),
    (r"防盗窗|逃生口|逃生窗", "30日"),
    (
        r"电气线路|私拉乱接|线缆杂乱|未穿管|线路老化|老化.*线路",
        "30日",
    ),
    (r"装修材料|阻燃|保温材料", "30日"),
    (r"仓库.*(未分隔|分隔)|冷库", "30日"),
    (r"消防设施.*(停用|擅自停用)", "30日"),
    // 7日：需采购、更换、专业维修或组织培训
    (
        r"灭火器.*(过期|压力不足|失压|收走|未配置|数量不足|失效)",
        "7日",
    ),
    (r"更换|充装|补配|补齐", "7日"),
    (
        r"(水带|水枪|连接头|灯具|闭门器|顺序器|探测器|手报|消报|声光|广播|箱门|柜门).*(缺少|缺失|丢失|损坏|脱落|故障|不亮|不能)",
        "7日",
    ),
    (
        r"(缺少|缺失|丢失).*(水带|水枪|连接头|灯具|闭门器|顺序器|探测器|手报|消报|声光|广播|箱门|柜门)",
        "7日",
    ),
    (r"培训|演练", "7日"),
    (r"油烟|厨房", "7日"),
    (r"燃气|软管|灶具", "7日"),
    (r"维修|报修", "7日"),
    (r"标志|标识", "7日"),
    (r"未整改", "7日"),
    // 1日：可立即整改
    (r"消火栓.*(内|柜门|箱门).*(灭火器|堵塞|遮挡)", "1日"),
    (
        r"清理|移开|移除|归位|关闭|开启|解除|拆除|劝离|停止|搬离|恢复|禁止",
        "1日",
    ),
    (
        r"遮挡|堵塞|堆放|占用|锁闭|封堵|常开|挪用|超负荷|违规住人|违规动火|燃气泄漏",
        "1日",
    ),
    (r"记录|台账|状态卡|检查卡|制度|责任人|巡查", "1日"),
];

fn classify(text: &str, rules: &[ClassRule], fallback: &'static str) -> &'static str {
    rules
        .iter()
        .find(|r| r.re.is_match(text))
        .map(|r| r.value)
        .unwrap_or(fallback)
}

/// 按隐患内容判断等级：高 / 中 / 低。认不出来的按“中”处理，避免漏判。
pub(crate) fn hazard_level(problem: &str) -> &'static str {
    classify(problem, level_rules(), "中")
}

/// 按整改动作判断时限：1日 / 7日 / 30日。
pub(crate) fn rectify_deadline(problem: &str, level: &str) -> &'static str {
    let fallback = match level {
        "高" | "低" => "1日",
        _ => "7日",
    };
    classify(problem, deadline_rules(), fallback)
}

pub(crate) struct LedgerSheetData {
    pub pname: String,
    pub latest: String,
    pub rows: Vec<HazardRow>,
    pub hazard_tenants: Vec<String>,
}

/// 读取并整理「12 列台账 + 照片页」所需数据；Word 与 Excel 两个导出版本共用，
/// 保证两边单位顺序、隐患等级、整改建议完全一致。
pub(crate) fn collect_sheet_data(
    st: &AppState,
    project: &str,
    month: &str,
    sort_key: &str,
) -> Result<LedgerSheetData, String> {
    if !docgen::valid_month(month) {
        return Err("月份格式不正确（应为 YYYY-MM）".into());
    }
    let proj = st.load_project(project)?;
    let base = st.load_tenant_base(project)?;
    let recs = st.load_tenant_record(project, month)?;
    if recs.is_empty() {
        return Err("本月还没有录入承租单位检查数据".into());
    }

    // 与月检查工作台、承租单位报告共用同一套顺序。
    let configured: Vec<String> = base
        .get("承租单位")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut tenants: Vec<String> = configured.clone();
    for name in recs.keys() {
        if !tenants.iter().any(|n| n == name) {
            tenants.push(name.clone());
        }
    }
    // 该月已忽略的单位不列入台账（与工作台、月检查报告保持同一口径）。
    let ignored = crate::store::ignored_names(&base, crate::store::IGNORE_TENANTS, month);
    tenants.retain(|n| !ignored.iter().any(|x| x == n));
    sort_tenants(
        &mut tenants,
        &configured,
        &recs,
        parse_tenant_sort(sort_key),
    );

    let library = load_problem_library(st);
    let mut rows: Vec<HazardRow> = Vec::new();
    let mut hazard_tenants: Vec<String> = Vec::new();
    for name in &tenants {
        let Some(rec) = recs.get(name) else { continue };
        if status_of(Some(rec)) != "异常" {
            continue;
        }
        let problems = problems_of(rec);
        let date = rec
            .get("日期")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if problems.is_empty() {
            // 异常但没填写具体问题：保留单位，避免整户从台账里消失。
            rows.push(HazardRow {
                tenant: name.clone(),
                date: date.clone(),
                problem: "（未填写具体问题）".to_string(),
                advice: hazard_advice(rec, "（未填写具体问题）", 0, &library),
                level: "—".to_string(),
                deadline: "—".to_string(),
            });
        } else {
            for (i, p) in problems.iter().enumerate() {
                let level = hazard_level(p);
                rows.push(HazardRow {
                    tenant: name.clone(),
                    date: date.clone(),
                    problem: p.clone(),
                    advice: hazard_advice(rec, p, i, &library),
                    level: level.to_string(),
                    deadline: rectify_deadline(p, level).to_string(),
                });
            }
        }
        if !hazard_tenants.iter().any(|x| x == name) {
            hazard_tenants.push(name.clone());
        }
    }
    if rows.is_empty() {
        return Err("本月没有需要列入台账的隐患（没有异常承租单位）".into());
    }

    let pname = proj
        .get("项目名称")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(project)
        .to_string();
    let latest = latest_check_date(&recs);
    Ok(LedgerSheetData {
        pname,
        latest,
        rows,
        hazard_tenants,
    })
}

pub fn export_word(
    st: &AppState,
    project: &str,
    month: &str,
    sort_key: &str,
    task: Option<&str>,
) -> ApiResult {
    let _export_guard = st.lock_exports();
    st.export_task_report(task, 5, "正在读取承租单位检查记录");
    let data = match collect_sheet_data(st, project, month, sort_key) {
        Ok(d) => d,
        Err(e) => return ApiResult::err(e),
    };

    // 先把照片缩略图并行生成好，避免首次导出逐张串行解码。
    st.export_task_report(task, 22, "正在整理隐患行");
    prepare_thumbnails(st, project, month, &data.hazard_tenants, task);
    st.export_task_report(task, 62, "照片准备完成，正在排版");

    let pname = &data.pname;
    let latest = &data.latest;
    let rows = &data.rows;

    let mut doc = DocBuilder::new();
    doc.media_base = month.to_string();
    let mut media: Vec<(String, PathBuf)> = Vec::new();

    build_title_block(&mut doc, pname, latest);
    st.export_task_report(task, 66, "正在写入 12 列台账表格");
    build_table(&mut doc, rows);
    st.export_task_report(task, 74, "正在排版隐患内容与照片");
    build_hazard_pages(&mut doc, st, project, pname, month, rows, &mut media);

    let out_dir = st.outputs_dir();
    let mm = docgen::month_compact(month);
    let file_base = AppState::safe(pname);
    let out_path = out_dir.join(format!("{file_base}校园安全隐患排查整改台账{mm}.docx"));

    st.export_task_report(task, 92, "正在打包 Word 台账");
    match docgen::write_package_with_styles(
        &out_path,
        &doc,
        &media,
        EMPTY_HEADER_XML,
        &footer_xml(),
        PageLayout::landscape_a4_2cm(),
        &docgen::styles_xml_with_font(FONT_FS),
    ) {
        Ok(_) => ApiResult::data(json!({
            "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
            "path": docgen::download_url(&out_path, &st.root),
            "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
        })),
        Err(e) => ApiResult::err(format!("生成失败：{e}")),
    }
}

/// 标题：三号加粗居中；下一行小四，单位靠左空 4 格，日期靠右，行尾留 4 格。
fn build_title_block(doc: &mut DocBuilder, project_name: &str, latest_date: &str) {
    para(
        doc,
        &format!("{project_name}校园安全隐患排查整改台账"),
        SZ_TITLE,
        true,
        "center",
        FONT_FS,
        "000000",
        0,
        180,
    );

    // 用小四 4 个字作为左右各 4 格的缩进；右对齐制表位落在右侧缩进处，
    // 中间自动留白，不靠数空格，项目名称长短变化也不会折行。
    const IND: u32 = 4 * 240;
    let tab_pos = CONTENT_W - IND;
    let left_text = format!("单位：{project_name}");
    let right_text = format!("日期：{}", display_date(latest_date));
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr><w:tabs><w:tab w:val="right" w:pos="{tab}"/></w:tabs><w:spacing w:before="120" w:after="240" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:right="{ind}"/><w:jc w:val="left"/></w:pPr>{left}<w:r><w:tab/></w:r>{right}</w:p>"#,
        tab = tab_pos,
        ind = IND,
        left = fs_run(&left_text, SZ_SMALL4, false),
        right = fs_run(&right_text, SZ_SMALL4, false),
    ));
}

fn fs_run(text: &str, size: u32, bold: bool) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/>{b}<w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr><w:t xml:space="preserve">{text}</w:t></w:r>"#,
        f = FONT_FS,
        text = esc(text)
    )
}

fn build_table(doc: &mut DocBuilder, rows: &[HazardRow]) {
    let widths = column_widths();
    table_start(doc, &widths, false);

    // 表头：小四加粗，跨页重复。
    row_start(doc, 760, true);
    for (i, title) in HEADERS.iter().enumerate() {
        cell(
            doc,
            widths[i],
            title,
            CellOpts {
                size: SZ_SMALL4,
                bold: true,
                align: "center".to_string(),
                font: FONT_FS.to_string(),
                vcenter: true,
                ..Default::default()
            },
        );
    }
    row_end(doc);

    // 正文：五号不加粗，单元格内水平/垂直居中。
    for (i, row) in rows.iter().enumerate() {
        row_start(doc, 460, false);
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
            cell(
                doc,
                widths[j],
                text,
                CellOpts {
                    size: SZ_5,
                    bold: false,
                    align: "center".to_string(),
                    font: FONT_FS.to_string(),
                    vcenter: true,
                    ..Default::default()
                },
            );
        }
        row_end(doc);
    }
    table_end(doc);
}

/// 表后另起一页：重复首页标题，按承租单位列出台账序号，随后接该单位现场照片。
fn build_hazard_pages(
    doc: &mut DocBuilder,
    st: &AppState,
    project: &str,
    project_name: &str,
    month: &str,
    rows: &[HazardRow],
    media: &mut Vec<(String, PathBuf)>,
) {
    page_break(doc);
    // 与首页同格式：三号加粗居中。
    para(
        doc,
        &format!("{project_name}校园安全隐患排查整改台账"),
        SZ_TITLE,
        true,
        "center",
        FONT_FS,
        "000000",
        0,
        240,
    );

    let mut i = 0usize;
    while i < rows.len() {
        let tenant = rows[i].tenant.clone();
        let mut end = i;
        while end < rows.len() && rows[end].tenant == tenant {
            end += 1;
        }
        if i > 0 {
            // 不同单位之间留一点空，避免上一家的照片紧贴下一家的单位行。
            para(doc, "", 6, false, "", FONT_FS, "", 0, 0);
        }
        // 空 4 格（小四 4 个字）；单位名后把每条隐患连排，用 ｜ 明显分隔。
        let thumbs = tenant_thumbs(st, project, month, &tenant);
        // 有照片时让单位行与下面的照片表保持同页，避免单位名留在页底、照片翻到下一页。
        inline_hazard_line(
            doc,
            &tenant,
            &rows[i..end],
            i + 1,
            4 * 240,
            !thumbs.is_empty(),
        );
        if !thumbs.is_empty() {
            build_photo_table(doc, &thumbs, media);
        }
        i = end;
    }
}

fn tenant_thumbs(
    st: &AppState,
    project: &str,
    month: &str,
    tenant: &str,
) -> Vec<(String, PathBuf)> {
    let mut thumbs: Vec<(String, PathBuf)> = Vec::new();
    for fname in st.list_tenant_photos(project, month, tenant) {
        if let Some(thumb) = st.tenant_fit_thumb(project, month, tenant, &fname, 2400) {
            thumbs.push((fname, thumb));
        }
    }
    thumbs
}

/// 单位行：单位名 + 该单位每条隐患（序号和内容连排，用 ｜ 分隔），空 4 格。
fn inline_hazard_line(
    doc: &mut DocBuilder,
    tenant: &str,
    rows: &[HazardRow],
    start_no: usize,
    indent: u32,
    keep_next: bool,
) {
    let mut runs = fs_run(&format!("{tenant}： "), SZ_SMALL4, true);
    for (k, row) in rows.iter().enumerate() {
        if k > 0 {
            runs.push_str(&fs_run(" ｜ ", SZ_SMALL4, false));
        }
        runs.push_str(&fs_run(&format!("{}.", start_no + k), SZ_SMALL4, true));
        runs.push_str(&fs_run(" ", SZ_SMALL4, false));
        runs.push_str(&fs_run(&row.problem, SZ_SMALL4, false));
    }
    let kn = if keep_next { "<w:keepNext/>" } else { "" };
    doc.body.push_str(&format!(
        r#"<w:p><w:pPr>{kn}<w:spacing w:before="0" w:after="120" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}"/><w:jc w:val="left"/></w:pPr>{runs}</w:p>"#,
        kn = kn,
        ind = indent,
        runs = runs
    ));
}

fn build_photo_table(
    doc: &mut DocBuilder,
    thumbs: &[(String, PathBuf)],
    media: &mut Vec<(String, PathBuf)>,
) {
    const PER_ROW: usize = 3;
    let widths = photo_widths(PER_ROW);
    photo_table_start(doc, &widths);
    let total_chunks = thumbs.len().div_ceil(PER_ROW);
    for (chunk_idx, chunk) in thumbs.chunks(PER_ROW).enumerate() {
        let is_last = chunk_idx + 1 == total_chunks;
        // 2 张时两张并排靠左，避免最后一张被拉到整行右侧形成大空档。
        let spans = if is_last && chunk.len() == 2 {
            vec![1, 1]
        } else {
            photo_spans(chunk.len(), PER_ROW, is_last)
        };
        row_start(doc, 3900, false);
        let mut col = 0usize;
        for (i, (_, thumb)) in chunk.iter().enumerate() {
            let span = spans[i];
            let cw: u32 = widths[col..col + span].iter().sum();
            col += span;
            let (iw, ih) = fitted_dims(thumb, 2_380_000, 2_380_000);
            let rid = media.len() + 1;
            let media_name = format!("limage{rid}.jpeg");
            media.push((media_name.clone(), thumb.clone()));
            doc.body.push_str(&format!(
                r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/><w:gridSpan w:val="{span}"/><w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="60" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="60" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="60" w:after="60"/><w:jc w:val="center"/></w:pPr><w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{iw}" cy="{ih}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:docPr id="{rid}" name="Picture {rid}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{rid}" name="{media_name}"/><pic:cNvPicPr><a:picLocks noChangeAspect="1"/></pic:cNvPicPr></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdPic{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{iw}" cy="{ih}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:tc>"#,
                cw = cw,
                span = span,
                iw = iw,
                ih = ih,
                rid = rid,
                media_name = media_name
            ));
        }
        // 只有 2 张照片时补满第 3 格，保持表格网格完整。
        if col < PER_ROW {
            let span = PER_ROW - col;
            let cw: u32 = widths[col..].iter().sum();
            doc.body.push_str(&format!(
                r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/><w:gridSpan w:val="{span}"/></w:tcPr><w:p><w:pPr><w:spacing w:before="0" w:after="0"/></w:pPr></w:p></w:tc>"#,
                cw = cw,
                span = span
            ));
        }
        row_end(doc);
    }
    table_end(doc);
}

fn photo_widths(n: usize) -> Vec<u32> {
    let base = CONTENT_W / n as u32;
    let rem = CONTENT_W % n as u32;
    (0..n)
        .map(|i| base + if i + 1 == n { rem } else { 0 })
        .collect()
}

/// 照片表：无边框，避免照片被网格线切割。
fn photo_table_start(doc: &mut DocBuilder, widths: &[u32]) {
    let total: u32 = widths.iter().sum();
    doc.body.push_str("<w:tbl><w:tblPr>");
    doc.body
        .push_str(&format!("<w:tblW w:w=\"{total}\" w:type=\"dxa\"/>"));
    doc.body
        .push_str("<w:jc w:val=\"center\"/><w:tblInd w:w=\"0\" w:type=\"dxa\"/>");
    doc.body.push_str("<w:tblBorders>");
    for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
        doc.body.push_str(&format!("<w:{side} w:val=\"nil\"/>"));
    }
    doc.body.push_str("</w:tblBorders><w:tblLayout w:type=\"fixed\"/><w:tblCellMar><w:top w:w=\"0\" w:type=\"dxa\"/><w:left w:w=\"0\" w:type=\"dxa\"/><w:bottom w:w=\"0\" w:type=\"dxa\"/><w:right w:w=\"0\" w:type=\"dxa\"/></w:tblCellMar></w:tblPr><w:tblGrid>");
    for w in widths {
        doc.body.push_str(&format!("<w:gridCol w:w=\"{w}\"/>"));
    }
    doc.body.push_str("</w:tblGrid>");
}

/// 单条隐患的整改措施：
///   - 手填建议按行与问题一一对应；只有一行时视为本单位总体要求，应用到每条隐患；
///   - 否则沿用系统规则按单条问题重新生成，保证“对应建议”不会串到别的隐患上。
fn hazard_advice(rec: &Value, problem: &str, index: usize, library: &[(String, String)]) -> String {
    let manual = rec
        .get("整改建议")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let source = rec
        .get("整改建议来源")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if source != "auto" && !manual.is_empty() {
        let lines: Vec<String> = manual
            .lines()
            .map(|l| strip_leading_number(l.trim()).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if let Some(line) = lines.get(index) {
            return line.clone();
        }
        if lines.len() == 1 {
            return lines[0].clone();
        }
    }
    let auto = recommend_advice(&[problem.to_string()], library);
    let auto = auto
        .lines()
        .map(|l| strip_leading_number(l.trim()).trim().to_string())
        // 每条建议本身以「。」结尾，直接 join("；") 会拼出「。；」。
        // 先去掉句末标点，再统一用「；」连接，最后补一个句号。
        .map(|l| l.trim_end_matches(['。', '；', ';', '，', ',']).to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("；");
    let auto = if auto.is_empty() {
        auto
    } else {
        format!("{auto}。")
    };
    if auto.is_empty() {
        ADVICE_FALLBACK.to_string()
    } else {
        auto
    }
}

/// 本月所有已录入日期里最晚的一天。
fn latest_check_date(recs: &BTreeMap<String, Value>) -> String {
    recs.values()
        .filter_map(|r| r.get("日期").and_then(|v| v.as_str()))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .max()
        .unwrap_or("")
        .to_string()
}

/// 台账抬头用中文日期：2026-11-29 → 2026年11月29日；无法识别时原样显示。
fn display_date(date: &str) -> String {
    let b = date.as_bytes();
    let ok = b.len() == 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);
    if !ok {
        return if date.trim().is_empty() {
            "—".to_string()
        } else {
            date.to_string()
        };
    }
    let m: u32 = date[5..7].parse().unwrap_or(1);
    let d: u32 = date[8..10].parse().unwrap_or(1);
    format!("{}年{}月{}日", &date[..4], m, d)
}

pub(crate) fn prepare_thumbnails(
    st: &AppState,
    project: &str,
    month: &str,
    tenants: &[String],
    task: Option<&str>,
) {
    let mut jobs: Vec<(String, String)> = Vec::new();
    for name in tenants {
        for fname in st.list_tenant_photos(project, month, name) {
            let dir = st.tenant_photo_dir(project, month, name);
            let src = dir.join(AppState::safe(&fname));
            let stem = src
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let out = dir.join(".thumbs").join(format!("{stem}_fit2400v2.jpg"));
            if !out.exists() || !crate::store::thumb_fresh(&src, &out) {
                jobs.push((name.clone(), fname));
            }
        }
    }
    if jobs.is_empty() {
        return;
    }
    const WORKERS: usize = 8;
    let chunk = jobs.len().div_ceil(WORKERS);
    let total = jobs.len();
    st.export_task_detail(task, &format!("需要生成 {total} 张照片缩略图"));
    let done = std::sync::atomic::AtomicUsize::new(0);
    let done_ref = &done;
    std::thread::scope(|s| {
        for part in jobs.chunks(chunk.max(1)) {
            s.spawn(move || {
                for (tenant, fname) in part {
                    // 用户点了"停止生成"：做完当前这张就停，不再处理后续。
                    if st.export_task_is_cancelled(task) {
                        break;
                    }
                    let _ = st.tenant_fit_thumb(project, month, tenant, fname, 2400);
                    let n = done_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n.is_multiple_of(5) || n == total {
                        let pct = 22 + (n * 38 / total.max(1)) as u8;
                        st.export_task_report(
                            task,
                            pct,
                            &format!("正在生成照片缩略图 {n}/{total}"),
                        );
                    }
                }
            });
        }
    });
    st.export_task_detail(task, "照片缩略图生成完成");
}

const EMPTY_HEADER_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:spacing w:before="0" w:after="0" w:line="20" w:lineRule="exact"/></w:pPr></w:p>
</w:hdr>"#;

fn footer_xml() -> String {
    // 全文仿宋，页码也保持一致。
    const RPR: &str = r#"<w:rPr><w:rFonts w:ascii="仿宋" w:eastAsia="仿宋" w:hAnsi="仿宋"/><w:sz w:val="18"/><w:szCs w:val="18"/><w:color w:val="808080"/></w:rPr>"#;
    let fld = |instr: &str, placeholder: &str| {
        format!(
            r#"<w:r>{RPR}<w:fldChar w:fldCharType="begin"/></w:r><w:r>{RPR}<w:instrText xml:space="preserve"> {instr} </w:instrText></w:r><w:r>{RPR}<w:fldChar w:fldCharType="separate"/></w:r><w:r>{RPR}<w:t>{placeholder}</w:t></w:r><w:r>{RPR}<w:fldChar w:fldCharType="end"/></w:r>"#
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:spacing w:before="0" w:after="0"/><w:jc w:val="center"/></w:pPr>
<w:r>{RPR}<w:t xml:space="preserve">第 </w:t></w:r>{page}<w:r>{RPR}<w:t xml:space="preserve"> 页 / 共 </w:t></w:r>{total}<w:r>{RPR}<w:t xml:space="preserve"> 页</w:t></w:r>
</w:p>
</w:ftr>"#,
        page = fld("PAGE", "1"),
        total = fld("NUMPAGES", "1")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_advice_join_has_no_double_punctuation() {
        // 一条问题命中两条建议时，用「；」连接；不能出现「。；」。
        let rec = json!({"整改建议": "", "整改建议来源": "auto"});
        let library = crate::tenant_docgen::builtin_problem_library();
        let advice = hazard_advice(&rec, "1F消火栓内缺少水带、灭火器过期", 0, &library);
        assert!(!advice.contains("。；"), "不应出现「。；」：{advice}");
        assert!(advice.contains("；"), "多条建议应以「；」连接：{advice}");
        assert!(advice.ends_with('。'), "结尾应有句号：{advice}");
    }

    #[test]
    fn columns_fill_landscape_content_width() {
        let widths = column_widths();
        assert_eq!(widths.iter().sum::<u32>(), CONTENT_W);
        assert_eq!(widths.len(), HEADERS.len());
        // 两列大字段平分剩余宽度
        assert_eq!(widths[4], widths[6]);
        // 排查时间/整改时限/销号时间同宽；部门/院系同排查时间宽
        assert_eq!(widths[1], widths[2]);
        assert_eq!(widths[7], widths[2]);
        assert_eq!(widths[10], widths[2]);
    }

    #[test]
    fn latest_date_uses_max_recorded_date() {
        let mut recs = BTreeMap::new();
        recs.insert("A".to_string(), json!({"日期": "2026-11-05"}));
        recs.insert("B".to_string(), json!({"日期": "2026-11-29"}));
        recs.insert("C".to_string(), json!({"日期": "  "}));
        recs.insert("D".to_string(), json!({}));
        assert_eq!(latest_check_date(&recs), "2026-11-29");
        assert_eq!(latest_check_date(&BTreeMap::new()), "");
    }

    #[test]
    fn header_date_is_chinese_and_safe() {
        assert_eq!(display_date("2026-11-29"), "2026年11月29日");
        assert_eq!(display_date("2026-01-01"), "2026年1月1日");
        assert_eq!(display_date("2026/11/29"), "2026/11/29");
        assert_eq!(display_date(""), "—");
    }

    #[test]
    fn manual_advice_matches_problem_index_then_repeats_single_line() {
        let lib = crate::tenant_docgen::builtin_problem_library();
        let rec = json!({
            "整改建议": "1. 立即更换灭火器\n2. 清理疏散通道",
            "整改建议来源": "manual",
        });
        assert_eq!(hazard_advice(&rec, "灭火器过期", 0, &lib), "立即更换灭火器");
        assert_eq!(hazard_advice(&rec, "通道堆物", 1, &lib), "清理疏散通道");
        // 超出手填行数时回落到单条问题自动建议
        let auto = hazard_advice(&rec, "灭火器过期", 2, &lib);
        assert!(auto.contains("灭火器"), "{auto}");

        let one = json!({
            "整改建议": "请于月底前完成整改并复查。",
            "整改建议来源": "manual",
        });
        assert_eq!(
            hazard_advice(&one, "任何问题", 3, &lib),
            "请于月底前完成整改并复查。"
        );
    }

    #[test]
    fn auto_advice_is_per_problem() {
        let lib = crate::tenant_docgen::builtin_problem_library();
        let rec = json!({"问题项": ["灭火器过期", "疏散通道堵塞"]});
        let a = hazard_advice(&rec, "灭火器过期", 0, &lib);
        assert!(a.contains("灭火器"), "{a}");
        assert!(!a.contains("疏散通道"), "{a}");
        let b = hazard_advice(&rec, "疏散通道堵塞", 1, &lib);
        assert!(b.contains("疏散通道") || b.contains("清理"), "{b}");
    }

    #[test]
    fn hazard_levels_and_deadlines_follow_content() {
        assert_eq!(hazard_level("灭火器过期或压力不足"), "中");
        assert_eq!(rectify_deadline("灭火器过期或压力不足", "中"), "7日");

        assert_eq!(hazard_level("疏散通道堆放杂物"), "高");
        assert_eq!(rectify_deadline("疏散通道堆放杂物", "高"), "1日");

        assert_eq!(hazard_level("消火栓无水或压力不足"), "高");
        assert_eq!(rectify_deadline("消火栓无水或压力不足", "高"), "30日");

        assert_eq!(hazard_level("灭火器无检查记录"), "低");
        assert_eq!(rectify_deadline("灭火器无检查记录", "低"), "1日");

        assert_eq!(hazard_level("防盗窗未设逃生口"), "高");
        assert_eq!(rectify_deadline("防盗窗未设逃生口", "高"), "30日");

        assert_eq!(hazard_level("2F防火卷帘不能正常工作"), "高");
        assert_eq!(rectify_deadline("2F防火卷帘不能正常工作", "高"), "30日");

        assert_eq!(hazard_level("2F手报、消报都不能正常工作"), "高");
        assert_eq!(rectify_deadline("2F手报、消报都不能正常工作", "高"), "7日");

        assert_eq!(hazard_level("1F东北角消火栓内2具灭火器"), "中");
        assert_eq!(rectify_deadline("1F东北角消火栓内2具灭火器", "中"), "1日");

        assert_eq!(hazard_level("消火栓箱缺少检查状态卡"), "低");
        assert_eq!(rectify_deadline("消火栓箱缺少检查状态卡", "低"), "1日");

        assert_eq!(
            hazard_level("1F优米拌对面消火栓内缺少水带和灭火器过期"),
            "中"
        );
        assert_eq!(
            rectify_deadline("1F优米拌对面消火栓内缺少水带和灭火器过期", "中"),
            "7日"
        );
    }

    #[test]
    fn generated_ledger_matches_layout_requirements() {
        use std::io::Read;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("wb_ledger_{}_{}", std::process::id(), stamp));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        std::fs::create_dir_all(data.join("projects")).unwrap();
        std::fs::create_dir_all(data.join("tenant_base")).unwrap();
        std::fs::create_dir_all(data.join("tenant_records/台账项目")).unwrap();
        std::fs::write(
            data.join("projects/台账项目.json"),
            r#"{"项目名称":"亳州学院南湖校区"}"#,
        )
        .unwrap();
        std::fs::write(
            data.join("tenant_base/台账项目.json"),
            r#"{"承租单位":["蜜雪冰城","打印室","正常户"]}"#,
        )
        .unwrap();
        std::fs::write(
            data.join("tenant_records/台账项目/2026-11.json"),
            r#"{
  "蜜雪冰城": {
    "状态": "异常",
    "日期": "2026-11-19",
    "问题项": ["灭火器过期", "疏散通道堆放杂物"],
    "整改建议": "1. 立即更换灭火器\n2. 清理疏散通道",
    "整改建议来源": "manual"
  },
  "打印室": {
    "状态": "异常",
    "日期": "2026-11-27",
    "问题项": ["电气线路私拉乱接"]
  },
  "正常户": {"状态": "正常", "日期": "2026-11-28", "问题项": []}
}"#,
        )
        .unwrap();

        let st = AppState::new(dir.clone());
        let r = export_word(&st, "台账项目", "2026-11", "base", None);
        assert!(r.ok, "{:?}", r.error);
        let data = r.data.unwrap();
        let filename = data["filename"].as_str().unwrap();
        let path = dir.join("outputs").join(filename);
        assert!(path.exists(), "{}", path.display());

        let file = std::fs::File::open(&path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        let mut xml = String::new();
        zip.by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        let mut styles = String::new();
        zip.by_name("word/styles.xml")
            .unwrap()
            .read_to_string(&mut styles)
            .unwrap();

        // 横版 A4、四边 2cm
        assert!(xml.contains(r#"<w:pgSz w:w="16838" w:h="11906" w:orient="landscape"/>"#));
        assert!(
            xml.contains(r#"<w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134""#)
        );
        // 全文仿宋，标题三号加粗（包括文档默认字体，后续编辑不会回落宋体）
        assert!(xml.contains(r#"w:eastAsia="仿宋""#));
        assert!(!xml.contains("宋体"));
        assert!(styles.contains(r#"w:eastAsia="仿宋""#));
        assert!(!styles.contains("宋体"));
        assert!(xml.contains("亳州学院南湖校区校园安全隐患排查整改台账"));
        assert!(xml.contains(r#"<w:sz w:val="32"/>"#));
        // 单位/日期行：单位靠左，日期取本月最晚检查日期
        assert!(xml.contains("单位：亳州学院南湖校区"));
        assert!(xml.contains("日期：2026年11月28日"));
        assert!(xml.contains(r#"<w:tab w:val="right" w:pos="13610"/>"#));
        assert!(xml.contains(r#"<w:ind w:left="960" w:right="960"/>"#));
        // 12 列表头
        assert_eq!(xml.matches("<w:gridCol").count(), 12);
        for h in HEADERS {
            assert!(xml.contains(h), "缺少表头：{h}");
        }
        // 三条隐患三条记录，正常户不进台账
        assert!(xml.contains("蜜雪冰城：灭火器过期"));
        assert!(xml.contains("蜜雪冰城：疏散通道堆放杂物"));
        assert!(xml.contains("打印室：电气线路私拉乱接"));
        assert!(!xml.contains("正常户："));
        assert!(xml.contains("消防安全"));
        // 手填建议按行对应；未手填的按单条问题自动生成
        assert!(xml.contains("立即更换灭火器"));
        assert!(xml.contains("清理疏散通道"));
        assert!(xml.contains("电气线路"));
        // 隐患等级/整改时限按内容填入
        assert!(xml.contains(">中</w:t>"), "缺少等级：中");
        assert!(xml.contains(">高</w:t>"), "缺少等级：高");
        assert!(xml.contains(">7日</w:t>"), "缺少时限：7日");
        assert!(xml.contains(">1日</w:t>"), "缺少时限：1日");
        assert!(xml.contains(">30日</w:t>"), "缺少时限：30日");
        // 表后分页，照片页重复首页标题，按单位列序号
        assert!(xml.contains("<w:pageBreakBefore/>"));
        assert_eq!(
            xml.matches("亳州学院南湖校区校园安全隐患排查整改台账")
                .count(),
            2,
            "首页和照片页各应有一个标题"
        );
        assert!(xml.contains(r#"<w:ind w:left="960"/>"#));
        // 照片页单位行带隐患内容，用 ｜ 明显分隔
        assert!(xml.contains(r#"<w:t xml:space="preserve">蜜雪冰城： </w:t>"#));
        assert!(xml.contains(r#"<w:t xml:space="preserve">1.</w:t>"#));
        assert!(xml.contains(r#"<w:t xml:space="preserve"> ｜ </w:t>"#));
        assert!(xml.contains(r#"<w:t xml:space="preserve">打印室： </w:t>"#));
        assert!(xml.contains(r#"<w:t xml:space="preserve">3.</w:t>"#));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
