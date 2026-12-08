//! 承租单位月检查 Word 报告
//!
//! 与消防实测报告共用 docgen 的 OOXML 排版/打包能力：
//!   - 封面：报告标题、月份、项目、检查单位/人员
//!   - 检查情况汇总：统计说明 + 逐户汇总表
//!   - 现场检查照片：按承租单位分组，正常/异常户均可附照片，保持原图比例嵌入（不裁切关键位置）
//!
//! 报告版式由系统内置，并可在「报告模板」里调整标题、说明和结尾文字；
//! 导出时把当月检查数据填入模板，一次生成 Word。

use crate::docgen::{
    self, esc, page_break, para, para_first_line, row_end, row_start, row_start_keep,
    section_title, table_end, table_start, DocBuilder, FONT, HEAD_BG, TABLE_W,
};
use crate::store::{ApiResult, AppState};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

const DEFAULT_TITLE: &str = "承租单位消防安全月检查汇总报告";
const DEFAULT_CLOSING: &str = "本报告由联齐消防工作台自动生成。";

/// 报告模板：保存在 data/tenant_report_template.json。
#[derive(Clone)]
struct TenantTemplate {
    title: String,
    /// 为空时取项目基础信息里的「维保单位」
    unit: String,
    /// 为空时取项目基础信息里的「维保人员」
    staff: String,
    /// 为空时自动生成统计说明
    intro: String,
    /// 单户未单独填写整改建议时使用的默认建议
    default_advice: String,
    closing: String,
    include_photos: bool,
}

impl Default for TenantTemplate {
    fn default() -> Self {
        Self {
            title: DEFAULT_TITLE.to_string(),
            unit: String::new(),
            staff: String::new(),
            intro: String::new(),
            default_advice: String::new(),
            closing: DEFAULT_CLOSING.to_string(),
            include_photos: true,
        }
    }
}

impl TenantTemplate {
    fn from_value(v: &Value) -> Self {
        let d = Self::default();
        Self {
            title: raw_field(v, "报告标题", 100)
                .filter(|s| !s.is_empty())
                .unwrap_or(d.title),
            unit: raw_field(v, "检查单位", 100).unwrap_or_default(),
            staff: raw_field(v, "检查人员", 100).unwrap_or_default(),
            intro: raw_field(v, "报告说明", 2000).unwrap_or_default(),
            default_advice: raw_field(v, "默认整改建议", 1000).unwrap_or_default(),
            closing: raw_field(v, "结尾说明", 500).unwrap_or(d.closing),
            include_photos: v
                .get("附现场照片")
                .and_then(|x| x.as_bool())
                .unwrap_or(true),
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "报告标题": self.title.clone(),
            "检查单位": self.unit.clone(),
            "检查人员": self.staff.clone(),
            "报告说明": self.intro.clone(),
            "默认整改建议": self.default_advice.clone(),
            "结尾说明": self.closing.clone(),
            "附现场照片": self.include_photos,
        })
    }
}

fn legacy_template_path(st: &AppState) -> PathBuf {
    st.data_dir().join("tenant_report_template.json")
}

fn load_template_result(st: &AppState, project: &str) -> Result<TenantTemplate, String> {
    if project.trim().is_empty() {
        let legacy = legacy_template_path(st);
        if !legacy.exists() {
            return Ok(TenantTemplate::default());
        }
        return load_template_file(&legacy);
    }
    let p = st.tenant_template_path(project);
    if p.exists() {
        return load_template_file(&p);
    }
    // 旧版全局模板作为回退，保证升级后已有模板继续生效；首次保存后才写入项目级文件。
    let legacy = legacy_template_path(st);
    if legacy.exists() {
        return load_template_file(&legacy);
    }
    Ok(TenantTemplate::default())
}

fn load_template_file(p: &Path) -> Result<TenantTemplate, String> {
    let text = std::fs::read_to_string(p)
        .map_err(|e| format!("读取报告模板失败（{}）：{e}", p.display()))?;
    let v: Value = serde_json::from_str(&text)
        .map_err(|e| format!("报告模板文件损坏（{}）：{e}", p.display()))?;
    Ok(TenantTemplate::from_value(&v))
}

pub fn load_template_json(st: &AppState, project: &str) -> Result<Value, String> {
    Ok(load_template_result(st, project)?.to_value())
}

pub fn save_template(st: &AppState, project: &str, value: &Value) -> Result<Value, String> {
    let t = TenantTemplate::from_value(value);
    let value = t.to_value();
    let p = if project.trim().is_empty() {
        legacy_template_path(st)
    } else {
        st.tenant_template_path(project)
    };
    // 已损坏的模板不能被一次保存静默覆盖，否则用户无法排查。
    if p.exists() {
        let old = std::fs::read_to_string(&p).map_err(|e| format!("读取现有报告模板失败：{e}"))?;
        serde_json::from_str::<Value>(&old)
            .map_err(|e| format!("现有报告模板已损坏，拒绝覆盖：{e}"))?;
    }
    AppState::write_json_atomic(&p, &value).map_err(|e| format!("保存模板失败：{e}"))?;
    Ok(value)
}

fn raw_field(v: &Value, key: &str, max_len: usize) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .map(|s| s.trim().chars().take(max_len).collect::<String>())
}

fn text_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

pub(crate) fn status_of(rec: Option<&Value>) -> &'static str {
    match rec.and_then(|r| r.get("状态")).and_then(|v| v.as_str()) {
        Some("正常") => "正常",
        Some("异常") | Some("有问题") => "异常",
        _ => "未检查",
    }
}

pub(crate) fn problems_of(rec: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(arr) = rec.get("问题项").and_then(|v| v.as_array()) {
        for x in arr {
            if let Some(s) = x.as_str() {
                let p = clean_problem_text(s);
                if !p.is_empty() && !out.iter().any(|q| q == &p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// 清理问题项：合并连续分隔符（“；；”“、；”）、去掉末尾标点，避免报告里出现叠字标点。
fn clean_problem_text(s: &str) -> String {
    let is_sep = |c: char| matches!(c, '、' | '，' | ',' | '；' | ';' | '。' | '.');
    let mut out = String::new();
    let mut run = 0usize;
    for c in s.trim().chars() {
        if is_sep(c) {
            if run == 0 {
                out.push(c);
            } else if run == 1 {
                out.pop();
                out.push('；');
            }
            run += 1;
        } else {
            run = 0;
            out.push(c);
        }
    }
    out.trim_end_matches(is_sep).trim().to_string()
}

/// 台账/报告排序方式。必须与前端 TENANT_SORT_OPTIONS 的 value 一一对应。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TenantSort {
    Base,
    Abnormal,
    Unchecked,
    Problems,
    Date,
}

pub(crate) fn parse_tenant_sort(key: &str) -> TenantSort {
    match key.trim() {
        "abnormal" => TenantSort::Abnormal,
        "unchecked" => TenantSort::Unchecked,
        "problems" => TenantSort::Problems,
        "date" => TenantSort::Date,
        _ => TenantSort::Base,
    }
}

fn sort_rank(status: &str, sort: TenantSort) -> u8 {
    match sort {
        TenantSort::Abnormal => match status {
            "异常" => 0,
            "正常" => 1,
            _ => 2,
        },
        TenantSort::Unchecked => match status {
            "未检查" => 0,
            "异常" => 1,
            _ => 2,
        },
        _ => 0,
    }
}

fn tenant_date(rec: Option<&Value>) -> &str {
    rec.and_then(|r| r.get("日期"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// 与工作台使用完全相同的排序规则；已移除单位永远排最后。
pub(crate) fn sort_tenants(
    tenants: &mut [String],
    configured: &[String],
    recs: &std::collections::BTreeMap<String, Value>,
    sort: TenantSort,
) {
    if sort == TenantSort::Base {
        return;
    }
    let base_index = |name: &str| -> usize {
        configured
            .iter()
            .position(|n| n == name)
            .unwrap_or(usize::MAX)
    };
    tenants.sort_by(|a, b| {
        let removed_a = !configured.iter().any(|n| n == a);
        let removed_b = !configured.iter().any(|n| n == b);
        let ra = recs.get(a);
        let rb = recs.get(b);
        let primary = match sort {
            TenantSort::Abnormal | TenantSort::Unchecked => {
                sort_rank(status_of(ra), sort).cmp(&sort_rank(status_of(rb), sort))
            }
            TenantSort::Problems => {
                let pa = ra.map(problems_of).unwrap_or_default().len();
                let pb = rb.map(problems_of).unwrap_or_default().len();
                pb.cmp(&pa).then_with(|| {
                    sort_rank(status_of(ra), TenantSort::Abnormal)
                        .cmp(&sort_rank(status_of(rb), TenantSort::Abnormal))
                })
            }
            TenantSort::Date => tenant_date(rb).cmp(tenant_date(ra)),
            TenantSort::Base => Ordering::Equal,
        };
        removed_a
            .cmp(&removed_b)
            .then(primary)
            .then_with(|| base_index(a).cmp(&base_index(b)))
            .then_with(|| a.cmp(b))
    });
}

/// 取单户整改建议：手填优先；旧记录没有该字段时按问题自动生成；再回落模板默认建议。
fn advice_of(rec: &Value, default_advice: &str, library: &[(String, String)]) -> String {
    let problems = problems_of(rec);
    if let Some(v) = rec.get("整改建议").and_then(|v| v.as_str()) {
        let v = v.trim();
        if !v.is_empty() {
            let source = rec
                .get("整改建议来源")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if source == "auto" {
                // 自动建议每次导出按当前规则重算；问题项为空时也返回空，
                // 不能回退到旧保存文本，否则“未填写问题”的异常户会残留旧建议。
                return recommend_advice(&problems, library);
            }
            return v.to_string();
        }
        // 明确清空时尊重用户；只有完全没有问题项时才回落到模板默认建议。
        if problems.is_empty() {
            return default_advice.trim().to_string();
        }
        return String::new();
    }
    let auto = recommend_advice(&problems, library);
    if !auto.is_empty() {
        auto
    } else {
        default_advice.trim().to_string()
    }
}

pub(crate) const ADVICE_FALLBACK: &str =
    "建议限期整改，整改完成后由监督管理部门复查，并留存整改前后照片。";

/// 与前端 TENANT_PROBLEM_LIBRARY 完全一致；问题项命中短语库时直接采用对应建议。
pub(crate) const TENANT_PROBLEM_LIBRARY: &[(&str, &str)] = &[
    (
        "灭火器过期或压力不足",
        "立即更换或充装灭火器，确保压力指针在绿区，并建立月度检查记录。",
    ),
    (
        "灭火器被遮挡或挪用",
        "立即移开遮挡物并归位，设置标识，禁止挪用。",
    ),
    ("灭火器数量不足", "按配置标准补足灭火器，合理设置取用点。"),
    (
        "灭火器无检查记录",
        "建立灭火器月度检查卡，记录压力、铅封、瓶体等情况。",
    ),
    (
        "疏散通道堆放杂物",
        "立即清理疏散通道，保持畅通，设置禁堆标识并纳入日常巡查。",
    ),
    (
        "安全出口锁闭或封堵",
        "立即解除锁闭和封堵，确保营业期间安全出口畅通。",
    ),
    (
        "安全出口标志缺失或损坏",
        "补齐或更换安全出口标志，确保断电后仍清晰可见。",
    ),
    (
        "疏散指示标志损坏或不亮",
        "更换损坏的疏散指示标志，并测试应急点亮功能。",
    ),
    (
        "应急照明灯具损坏或不亮",
        "更换损坏灯具，测试应急照明持续点亮时间。",
    ),
    (
        "应急照明测试时间不足",
        "检查电池和应急电源，确保应急点亮时间满足规范要求。",
    ),
    (
        "室内消火栓被遮挡",
        "清理消火栓箱前遮挡物，划设警戒线，确保箱门可正常开启。",
    ),
    (
        "消火栓箱门损坏或无法开启",
        "维修或更换箱门，确保紧急情况下能快速开启。",
    ),
    (
        "消火栓无水或压力不足",
        "检查管网阀门、水泵和供水，恢复正常压力并试水验证。",
    ),
    (
        "水带水枪缺失或损坏",
        "补齐水带、水枪并规范盘放，定期检查接口完好。",
    ),
    ("消火栓按钮故障", "维修或更换按钮，测试报警和启泵联动功能。"),
    (
        "防火门常开",
        "保持常闭防火门关闭，安装闭门器并张贴常闭标识。",
    ),
    (
        "防火门闭门器损坏",
        "更换或维修闭门器，确保门扇自动关闭严密。",
    ),
    (
        "防火门顺序器损坏",
        "维修或更换顺序器，确保双扇门按顺序闭合。",
    ),
    (
        "防火卷帘下方堆放杂物",
        "清理卷帘下方及两侧障碍物，划定禁放区域。",
    ),
    (
        "防火卷帘故障",
        "联系专业单位维修，测试手动、自动和联动降落功能。",
    ),
    (
        "火灾探测器被遮挡或拆除",
        "恢复探测器安装，清除遮挡物，测试报警功能。",
    ),
    (
        "火灾探测器故障或误报",
        "清洗、维修或更换探测器，排查灰尘、蒸汽等干扰源。",
    ),
    (
        "手动报警按钮被遮挡或损坏",
        "清除遮挡物，维修或更换按钮，测试报警信号。",
    ),
    (
        "消防广播不响或声音不足",
        "检修广播线路和扬声器，测试分区广播音量。",
    ),
    (
        "消防控制室无人值班",
        "落实24小时值班制度，值班人员持证上岗并做好记录。",
    ),
    (
        "消防控制室值班记录不全",
        "规范填写值班、报警、故障和交接班记录。",
    ),
    (
        "电气线路私拉乱接",
        "拆除临时线路，规范敷设并由持证电工整改。",
    ),
    (
        "电线未穿管保护",
        "对明敷线路穿管保护，避免与可燃物直接接触。",
    ),
    (
        "插座超负荷使用",
        "减少大功率设备同时使用，更换合格插座并分路供电。",
    ),
    (
        "配电箱周围堆放可燃物",
        "清理配电箱周围可燃物，保持安全距离并设置警示标识。",
    ),
    (
        "配电箱门缺失或损坏",
        "修复或更换配电箱门，保持箱体封闭完好。",
    ),
    (
        "电气线路老化或发热",
        "更换老化线路，检测接头和负载，消除发热隐患。",
    ),
    (
        "违规使用大功率电器",
        "停止使用违规电器，核定用电负荷并规范取电。",
    ),
    ("电动自行车室内停放", "立即移出室内，设置室外集中停放区域。"),
    (
        "电动自行车室内充电",
        "禁止室内充电，设置符合要求的集中充电设施。",
    ),
    (
        "锂电池充电区域不符合要求",
        "独立设置充电区域，配置灭火器材和断电保护。",
    ),
    ("燃气软管老化或未固定", "更换合格燃气软管并固定，定期检漏。"),
    (
        "燃气软管穿墙或超长",
        "规范燃气软管敷设，避免穿墙、超长和接头过多。",
    ),
    (
        "燃气阀门未关闭或泄漏",
        "立即关闭阀门、通风并报修，严禁明火和电气操作。",
    ),
    ("燃气灶具无熄火保护", "更换带熄火保护装置的灶具。"),
    ("油烟管道未定期清洗", "委托专业单位清洗油烟管道并留存记录。"),
    ("油烟净化器积油", "清洗或更换净化器滤芯，防止油污积聚。"),
    (
        "厨房灭火毯或灭火器缺失",
        "配齐灭火毯和适用的灭火器，放置在便于取用处。",
    ),
    ("厨房与餐厅防火分隔损坏", "修复防火隔墙、防火门和封堵孔洞。"),
    ("违规住人", "立即搬离住宿人员，恢复经营用途。"),
    (
        "存放易燃易爆物品",
        "清理违规存放物品，设置专用库房并控制存量。",
    ),
    (
        "装修材料不符合阻燃要求",
        "更换符合阻燃要求的装修材料，留存检测证明。",
    ),
    (
        "施工动火未审批",
        "停止动火作业，办理动火审批并落实监护措施。",
    ),
    (
        "动火作业无监护",
        "安排专人监护，清理周边可燃物并配备灭火器材。",
    ),
    (
        "消防设施被擅自停用",
        "立即恢复消防设施，落实停用审批和替代防范措施。",
    ),
    (
        "消防设施故障未报修",
        "登记故障并联系维保单位限期修复，修复前加强巡查。",
    ),
    (
        "消防设施维保记录缺失",
        "建立消防设施维保台账，保存检测、维修和维保记录。",
    ),
    ("员工不会使用灭火器", "组织灭火器使用培训和实操演练。"),
    ("员工不熟悉疏散路线", "组织疏散路线培训和应急演练。"),
    (
        "未开展消防培训或演练",
        "制定年度培训演练计划并留存签到、照片和记录。",
    ),
    (
        "消防安全责任人未明确",
        "明确消防安全责任人和管理人，张贴职责分工。",
    ),
    (
        "每日防火巡查记录缺失",
        "建立每日防火巡查制度，如实记录并闭环整改。",
    ),
    (
        "室外消防通道被占用",
        "清理占用车辆和物品，保持消防车通道畅通。",
    ),
    ("消防车通道标识缺失", "施划消防车通道标线并设置禁停标识。"),
    (
        "消防车通道被私家车占用",
        "劝离车辆，设置隔离设施并加强巡查。",
    ),
    ("疏散楼梯间堆放杂物", "清理楼梯间杂物，保持疏散楼梯畅通。"),
    (
        "常闭式防火门未保持关闭",
        "加装闭门器、顺序器，张贴常闭标识并纳入巡查。",
    ),
    (
        "防盗窗未设逃生口",
        "开设符合要求的逃生口，确保紧急情况下可开启。",
    ),
    (
        "广告牌遮挡逃生窗",
        "拆除或调整广告牌，保证逃生窗和救援口可用。",
    ),
    ("店铺夹层违规住人", "停止夹层住人，恢复经营或储物用途。"),
    (
        "店铺夹层疏散条件不足",
        "增设独立疏散通道和应急照明，确保夹层人员可安全疏散。",
    ),
    (
        "仓库货物堆放过高",
        "控制堆垛高度和间距，保持喷淋、灯具和通道净空。",
    ),
    ("仓库与经营区未分隔", "设置防火分隔，控制火灾蔓延。"),
    (
        "冷库保温材料不符合要求",
        "更换符合阻燃要求的保温材料，完善电气防火措施。",
    ),
    ("消防水池或水箱水位不足", "补充水源，检查补水阀和液位报警。"),
    (
        "消防水泵未处于自动状态",
        "将消防水泵切换至自动，检查控制柜和电源。",
    ),
    ("稳压设施故障", "维修稳压泵和气压罐，确保系统压力稳定。"),
    (
        "水泵接合器损坏或被埋压",
        "修复接合器并清理周边，设置明显标识。",
    ),
    ("消防电源或备用电源失效", "检修主备电源，测试切换功能。"),
    ("声光报警器故障", "维修或更换声光报警器，测试报警效果。"),
    ("重点部位无防火标识", "设置禁烟、禁火、疏散等警示标识。"),
    (
        "消防器材被挪用",
        "追回并归位消防器材，落实责任人和检查记录。",
    ),
    (
        "安全出口数量不足",
        "按规范增设安全出口，不得以锁闭方式替代管理。",
    ),
    (
        "疏散门开启方向错误",
        "调整为向疏散方向开启，确保紧急情况下快速逃生。",
    ),
    ("疏散走道宽度不足", "清理占道物品，恢复疏散走道净宽。"),
    (
        "安全出口灯具故障",
        "维修、更换或补装安全出口灯具，确保断电后正常点亮。",
    ),
    (
        "缺少安全出口灯具",
        "按规范补装安全出口灯具，确保疏散出口清晰可见。",
    ),
    (
        "疏散指示灯具故障",
        "维修或更换疏散指示灯具，并测试应急点亮功能。",
    ),
    (
        "手报或消报故障",
        "维修或更换手报、消报按钮，测试报警信号和联动功能。",
    ),
    (
        "防火卷帘不能正常工作",
        "维修防火卷帘并测试手动、自动和联动降落功能。",
    ),
    (
        "强电间未做防火封堵",
        "对强电间、管道井等孔洞进行防火封堵，恢复防火分隔完整性。",
    ),
    ("线缆杂乱", "整理电气线路，拆除私拉乱接，规范穿管敷设。"),
    (
        "消火栓柜门被堵塞",
        "清理消火栓箱门及周边障碍物，确保箱门可正常开启。",
    ),
    (
        "消火栓缺少水枪头",
        "补齐消火栓水枪头，检查接口和箱内附件完好。",
    ),
    (
        "消防水带连接头丢失",
        "补齐消防水带及连接头，规范盘放并定期检查接口。",
    ),
    (
        "上月检查未整改",
        "对上次检查发现的问题限期完成整改，整改完成后由监督管理部门复查并留存记录。",
    ),
    (
        "状态卡日期超出当月",
        "核对并更新检查状态卡，日期应与当月实际检查日期一致，严禁提前填写。",
    ),
    (
        "消火栓缺少检查状态卡",
        "补齐消火栓检查状态卡，如实记录检查日期和检查结果。",
    ),
    (
        "消火栓内堆放灭火器",
        "清理消火栓箱内违规存放的灭火器，确保箱门可正常开启、器材可取用。",
    ),
    (
        "灭火器已收走未配置",
        "立即补配灭火器，确保配置数量满足要求并建立检查记录。",
    ),
];

/// 高频隐患短语库文件（相对 data/）。不存在时使用内置常量。
const LIBRARY_FILE: &str = "tenant_problem_library.json";
const LIBRARY_MAX_ITEMS: usize = 300;
const LIBRARY_PHRASE_MAX: usize = 120;
const LIBRARY_ADVICE_MAX: usize = 1000;

/// 内置词库的拥有所有权的副本，便于与用户修改后的词库统一处理。
pub(crate) fn builtin_problem_library() -> Vec<(String, String)> {
    TENANT_PROBLEM_LIBRARY
        .iter()
        .map(|(phrase, advice)| (phrase.to_string(), advice.to_string()))
        .collect()
}

/// 解析词库：兼容 `[["短语","建议"]]` 和 `[{"短语":"…","建议":"…"}]` 两种格式。
fn parse_problem_library(v: &Value) -> Vec<(String, String)> {
    let arr = if let Some(arr) = v.as_array() {
        arr
    } else if let Some(arr) = v.get("rules").and_then(|x| x.as_array()) {
        arr
    } else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = Vec::new();
    for item in arr.iter().take(LIBRARY_MAX_ITEMS) {
        let (phrase, advice) = if let Some(pair) = item.as_array() {
            (
                pair.first().and_then(|x| x.as_str()).unwrap_or(""),
                pair.get(1).and_then(|x| x.as_str()).unwrap_or(""),
            )
        } else {
            (
                item.get("短语").and_then(|x| x.as_str()).unwrap_or(""),
                item.get("建议").and_then(|x| x.as_str()).unwrap_or(""),
            )
        };
        let phrase = phrase.trim();
        let advice = advice.trim();
        if phrase.is_empty()
            || advice.is_empty()
            || phrase.chars().count() > LIBRARY_PHRASE_MAX
            || advice.chars().count() > LIBRARY_ADVICE_MAX
        {
            continue;
        }
        if out.iter().any(|(p, _)| p == phrase) {
            continue;
        }
        out.push((phrase.to_string(), advice.to_string()));
    }
    out
}

/// 读取当前生效的词库：用户保存过就用用户版本，否则用内置版本。
pub(crate) fn load_problem_library(st: &AppState) -> Vec<(String, String)> {
    let p = st.data_dir().join(LIBRARY_FILE);
    if let Ok(text) = std::fs::read_to_string(&p) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            let items = parse_problem_library(&v);
            if !items.is_empty() {
                return items;
            }
        }
    }
    builtin_problem_library()
}

/// 保存用户词库。返回规范化后的完整列表，便于前端立即刷新。
pub(crate) fn save_problem_library(
    st: &AppState,
    value: &Value,
) -> Result<Vec<(String, String)>, String> {
    let raw_len = value
        .as_array()
        .or_else(|| value.get("rules").and_then(|x| x.as_array()))
        .map(|x| x.len())
        .unwrap_or(0);
    if raw_len > LIBRARY_MAX_ITEMS {
        return Err(format!("词库最多 {LIBRARY_MAX_ITEMS} 条"));
    }
    let items = parse_problem_library(value);
    if items.is_empty() {
        return Err("词库至少需要保留一条有效短语".to_string());
    }
    if items.len() > LIBRARY_MAX_ITEMS {
        return Err(format!("词库最多 {LIBRARY_MAX_ITEMS} 条"));
    }
    let p = st.data_dir().join(LIBRARY_FILE);
    let value = Value::Array(
        items
            .iter()
            .map(|(phrase, advice)| json!([phrase, advice]))
            .collect(),
    );
    AppState::write_json_atomic(&p, &value).map_err(|e| format!("保存失败：{e}"))?;
    Ok(items)
}

// ==================== 备注快捷常用语库（全局共用） ====================
// 隐患台账「备注」字段的快捷候选，存 data/note_library.json，所有项目共用。
// 与「高频隐患短语库」相互独立：这里只是备注的常用措辞，不参与整改建议匹配。
const NOTE_LIBRARY_FILE: &str = "note_library.json";
const NOTE_LIBRARY_MAX_ITEMS: usize = 300;
const NOTE_ITEM_MAX: usize = 120;

/// 内置备注常用语（用户没改过时使用）。
pub(crate) const NOTE_LIBRARY_BUILTIN: &[&str] = &[
    "施工方质保",
    "集中采购",
    "已当场恢复",
    "已修复",
    "已修复并加固",
];

/// 解析备注库：兼容 `["a","b"]` 与 `{"notes":[...]}` 两种格式；去重、去空、限长。
fn parse_note_library(v: &Value) -> Vec<String> {
    let arr = if let Some(arr) = v.as_array() {
        arr
    } else if let Some(arr) = v.get("notes").and_then(|x| x.as_array()) {
        arr
    } else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for item in arr.iter().take(NOTE_LIBRARY_MAX_ITEMS) {
        let s = item.as_str().unwrap_or("").trim();
        if s.is_empty() || s.chars().count() > NOTE_ITEM_MAX {
            continue;
        }
        if out.iter().any(|x| x == s) {
            continue;
        }
        out.push(s.to_string());
    }
    out
}

/// 读取当前生效的备注库：用户保存过就用用户版本，否则用内置版本。
pub(crate) fn load_note_library(st: &AppState) -> Vec<String> {
    let p = st.data_dir().join(NOTE_LIBRARY_FILE);
    if let Ok(text) = std::fs::read_to_string(&p) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            return parse_note_library(&v);
        }
    }
    NOTE_LIBRARY_BUILTIN.iter().map(|s| s.to_string()).collect()
}

/// 保存备注库。返回规范化后的完整列表，便于前端立即刷新。空库允许（用户可能清空重来）。
pub(crate) fn save_note_library(st: &AppState, value: &Value) -> Result<Vec<String>, String> {
    let raw_len = value
        .as_array()
        .or_else(|| value.get("notes").and_then(|x| x.as_array()))
        .map(|x| x.len())
        .unwrap_or(0);
    if raw_len > NOTE_LIBRARY_MAX_ITEMS {
        return Err(format!("备注常用语最多 {NOTE_LIBRARY_MAX_ITEMS} 条"));
    }
    let items = parse_note_library(value);
    let p = st.data_dir().join(NOTE_LIBRARY_FILE);
    let value = Value::Array(items.iter().map(|s| json!(s)).collect());
    AppState::write_json_atomic(&p, &value).map_err(|e| format!("保存失败：{e}"))?;
    Ok(items)
}

/// 与前端 TENANT_ADVICE_RULES 完全一致：pattern / advice / group / priority。
struct AdviceRule {
    pattern: &'static str,
    advice: &'static str,
    group: &'static str,
    priority: u8,
}

const ADVICE_RULES: &[AdviceRule] = &[
    AdviceRule {
        pattern: r#"安全出口灯具|出口灯.*(故障|损坏|脱落|不亮)|缺少安全出口灯"#,
        advice: "维修、更换或补装安全出口灯具，确保断电后正常点亮。",
        group: "exit-light",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"疏散指示|指示灯具|应急照明|应急灯"#,
        advice: "维修或更换疏散指示、应急照明灯具，并测试应急点亮功能。",
        group: "emergency-light",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"手报|消报|手动报警|消火栓按钮|声光报警|消防广播"#,
        advice: "维修或更换手报、消报、声光报警等报警设备，测试报警信号和联动功能。",
        group: "alarm",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火卷帘"#,
        advice: "维修防火卷帘并测试手动、自动和联动降落功能。",
        group: "rollup",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火封堵|未封堵|孔洞|空洞"#,
        advice: "对强电间、管道井等孔洞进行防火封堵，恢复防火分隔完整性。",
        group: "firestop",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"线缆杂乱|线路杂乱|私拉乱接|未穿管"#,
        advice: "整理电气线路，拆除私拉乱接，规范穿管敷设。",
        group: "electrical",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"缺少水带|水带.*(丢失|缺失|损坏)|水带连接头"#,
        advice: "补齐消防水带及连接头，规范盘放并定期检查接口。",
        group: "hydrant-hose",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"水枪头|缺少水枪|卷盘水枪"#,
        advice: "补齐消火栓水枪头，检查接口和箱内附件完好。",
        group: "hydrant-nozzle",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"消火栓.*(堵塞|遮挡|柜门|箱门|堆放|存放|违规存放)"#,
        advice: "清理消火栓箱门及箱内违规存放物品，确保箱门可正常开启、器材可取用。",
        group: "hydrant-obstruction",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"消火栓.*(无水|压力不足)"#,
        advice: "检查管网阀门、水泵和供水，恢复正常压力并试水验证。",
        group: "hydrant-water",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"灭火器.*(过期|失压|压力不足|失效|收走|未配置)"#,
        advice: "立即更换、充装或补配灭火器，确保压力指针在绿区，并建立月度检查记录。",
        group: "extinguisher",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"已通知|负责人.*更换"#,
        advice: "跟踪灭火器更换或充装结果，完成后留存照片和检查记录。",
        group: "followup",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"状态卡.*(缺失|缺少|没有)|缺少.*状态卡"#,
        advice: "补齐消火栓检查状态卡，如实记录检查日期和检查结果。",
        group: "record-card",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"状态卡.*(日期|超出|提前)|检查卡.*日期"#,
        advice: "核对并更新检查状态卡，日期应与当月实际检查日期一致，严禁提前填写。",
        group: "record-card",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"未整改"#,
        advice: "对上次检查发现的问题限期完成整改，整改完成后由监督管理部门复查并留存记录。",
        group: "rectification",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"疏散通道.*(杂物|堆放|堵塞|占用)|楼梯.*(杂物|堆放)|疏散楼梯口"#,
        advice: "立即清理疏散通道和楼梯间，保持畅通并纳入日常巡查。",
        group: "evacuation",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"安全出口.*(锁闭|封堵)|锁闭.*安全出口"#,
        advice: "立即解除锁闭和封堵，确保营业期间安全出口畅通。",
        group: "evacuation",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"防火门|闭门器|顺序器|常闭防火门"#,
        advice: "维修闭门器、顺序器并保持常闭防火门关闭。",
        group: "fire-door",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"火灾探测器|探测器.*(故障|遮挡|拆除|误报)"#,
        advice: "维修或更换火灾探测器，清除遮挡并测试报警联动。",
        group: "detector",
        priority: 3,
    },
    AdviceRule {
        pattern: r#"不会使用|培训|演练|员工|疏散路线"#,
        advice: "组织消防培训和实操演练，确保员工会报警、会灭火、会疏散。",
        group: "training",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防器材"#,
        advice: "追回并归位消防器材，落实责任人和检查记录。",
        group: "equipment",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防设施.*故障|故障.*消防设施|报修"#,
        advice: "登记故障并联系维保单位限期修复，修复前加强巡查。",
        group: "facility-fault",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"灭火器"#,
        advice: "立即检查灭火器配置、压力和有效期，缺失或失效的及时补足、充装或更换。",
        group: "extinguisher",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"疏散通道|安全出口|疏散楼梯|疏散走道|疏散门|疏散条件"#,
        advice: "立即清理、开启或修复疏散设施，保持通道和安全出口畅通。",
        group: "evacuation",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"应急照明|疏散指示"#,
        advice: "更换损坏灯具并测试应急点亮时间，确保断电后有效。",
        group: "emergency-light",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消火栓"#,
        advice: "检查消火栓箱、水带、水枪和供水压力，确保随时可用。",
        group: "hydrant",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防火门|闭门器|顺序器"#,
        advice: "维修闭门器、顺序器并保持常闭防火门关闭。",
        group: "fire-door",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防火卷帘"#,
        advice: "清理卷帘下方障碍物并测试手动、自动和联动降落功能。",
        group: "rollup",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"探测器|报警按钮|消防广播|声光报警"#,
        advice: "维修或更换报警设备，清除遮挡并测试报警联动。",
        group: "alarm",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"电气|电线|插座|配电箱|大功率|线路"#,
        advice: "规范电气线路敷设，更换老化线路，核定用电负荷。",
        group: "electrical",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"电动自行车|锂电池|电池"#,
        advice: "禁止室内停放充电，设置符合要求的集中充电区域。",
        group: "ebike",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"燃气"#,
        advice: "检查燃气软管、阀门和灶具，发现泄漏立即关阀通风并报修。",
        group: "gas",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"油烟|厨房"#,
        advice: "清洗油烟管道和净化器，配齐厨房灭火器材。",
        group: "kitchen",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"违规住人|夹层住人"#,
        advice: "立即搬离住宿人员，恢复经营或仓储用途。",
        group: "residence",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"易燃易爆|危险品"#,
        advice: "清理违规存放物品，设置专用库房并控制存量。",
        group: "flammable",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"装修材料|阻燃|保温材料"#,
        advice: "更换符合阻燃要求的材料并留存检测证明。",
        group: "material",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"动火"#,
        advice: "停止违规动火，办理审批并落实监护和灭火措施。",
        group: "hot-work",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防设施.*停用|擅自停用"#,
        advice: "立即恢复消防设施，落实停用审批和替代防范措施。",
        group: "facility-stop",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"维保|台账|记录|制度|责任人|巡查"#,
        advice: "完善消防管理制度和记录，明确责任人并闭环整改。",
        group: "records",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"消防车通道|消防通道"#,
        advice: "清理占用车辆和物品，施划标线并设置禁停标识。",
        group: "fire-lane",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"防盗窗|广告牌|逃生窗"#,
        advice: "开设或恢复逃生口，移除遮挡物。",
        group: "escape-window",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"仓库|冷库|堆垛"#,
        advice: "控制堆垛高度和间距，完善防火分隔和电气防火措施。",
        group: "warehouse",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"水泵|水箱|水池|稳压|接合器|消防电源"#,
        advice: "检查消防水源、水泵、稳压设施和主备电源，恢复正常运行。",
        group: "water-supply",
        priority: 1,
    },
    AdviceRule {
        pattern: r#"标志|标识"#,
        advice: "补齐或更换消防标识，确保清晰可见。",
        group: "signs",
        priority: 1,
    },
];

/// 编译后的规则：只在首次使用时编译一次，导出/预览沿用同一套正则。
struct CompiledAdviceRule {
    regex: regex::Regex,
    advice: &'static str,
    group: &'static str,
    priority: u8,
}

fn compiled_advice_rules() -> &'static [CompiledAdviceRule] {
    static RULES: std::sync::OnceLock<Vec<CompiledAdviceRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| {
        ADVICE_RULES
            .iter()
            .map(|r| CompiledAdviceRule {
                regex: regex::Regex::new(r.pattern).expect("内置整改建议规则正则必须有效"),
                advice: r.advice,
                group: r.group,
                priority: r.priority,
            })
            .collect()
    })
}

fn exact_advice<'a>(text: &str, library: &'a [(String, String)]) -> Option<&'a str> {
    library
        .iter()
        .find(|(name, _)| name == text)
        .map(|(_, advice)| advice.as_str())
}

/// 拆分“1. 正文”形式的编号行；不是编号行时返回 None。
fn split_numbered_line(line: &str) -> Option<(&str, &str)> {
    let (num, body) = line.split_once(". ")?;
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, body))
    } else {
        None
    }
}
/// 去掉自动建议里的 “1. ” 前缀，避免和项目符号重复。
pub(crate) fn strip_leading_number(line: &str) -> &str {
    split_numbered_line(line)
        .map(|(_, body)| body)
        .unwrap_or(line)
}

/// 单个 run；可控制字号、加粗和颜色。
fn run_xml(text: &str, size: u32, bold: bool, color: &str) -> String {
    let b = if bold { "<w:b/>" } else { "" };
    let c = if color.is_empty() {
        String::new()
    } else {
        format!(r#"<w:color w:val="{color}"/>"#)
    };
    format!(
        r#"<w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/>{b}{c}<w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr><w:t xml:space="preserve">{text}</w:t></w:r>"#,
        f = FONT,
        text = esc(text)
    )
}
/// 每条问题/建议单独一段：· 内容，悬挂缩进，换行后与正文左对齐。
/// “标签：正文”段，标签加粗。
fn labeled_text_paragraph(label: &str, text: &str, size: u32, color: &str, after: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:spacing w:before="0" w:after="{after}" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{label_run}{text_run}</w:p>"#,
        after = after,
        label_run = run_xml(label, size, true, color),
        text_run = run_xml(text, size, false, color)
    )
}

/// 标签单独一行，下面每条内容各占一段，使用 · 项目符号。
fn labeled_items_section(label: &str, items: &[String], size: u32, color: &str) -> String {
    // 与汇总表保持同一规则：标签和第一条同排，条目文字相对标签缩进 2 字符。
    let tab = size * 70; // 圆点列：5 字标签 + 2 字空档
    let ind = size * 80; // 条目正文列
    let hang = ind - tab; // 后续行首行缩进 = 正文列 - 圆点列
    let label_run = run_xml(label, size, true, color);
    if items.is_empty() {
        return format!(
            r#"<w:p><w:pPr><w:spacing w:before="30" w:after="10" w:line="240" w:lineRule="auto"/><w:jc w:val="left"/></w:pPr>{label_run}</w:p>"#
        );
    }
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        let bullet = run_xml("· ", size, false, "6B7280");
        let text = run_xml(strip_leading_number(item), size, false, color);
        if i == 0 {
            out.push_str(&format!(
                r#"<w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="{tab}"/></w:tabs><w:spacing w:before="30" w:after="20" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:hanging="{ind}"/><w:jc w:val="left"/></w:pPr>{label_run}<w:r><w:tab/></w:r>{bullet}{text}</w:p>"#
            ));
        } else {
            out.push_str(&format!(
                r#"<w:p><w:pPr><w:spacing w:before="20" w:after="20" w:line="240" w:lineRule="auto"/><w:ind w:left="{ind}" w:hanging="{hang}"/><w:jc w:val="left"/></w:pPr>{bullet}{text}</w:p>"#,
                ind = ind,
                hang = hang,
                bullet = bullet,
                text = text,
            ));
        }
    }
    out
}
/// 与前端 splitIssueClauses 保持一致：按句内分隔符逐句匹配，避免长句整段命中造成建议串味。
fn split_issue_clauses(text: &str) -> Vec<&str> {
    text.split(['、', '，', '。', '；', ';', ','])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn recommend_advice(problems: &[String], library: &[(String, String)]) -> String {
    let mut out: Vec<String> = Vec::new();
    let had_problem_text = problems.iter().any(|p| !clean_problem_text(p).is_empty());
    for p in problems {
        let text = clean_problem_text(p);
        if text.is_empty() {
            continue;
        }
        // 与前端 tenantAdviceFor 完全一致：整条命中高频隐患库时，先采用词库的默认建议。
        if let Some(exact) = exact_advice(&text, library) {
            if !out.iter().any(|x| x == exact) {
                out.push(exact.to_string());
            }
            continue;
        }
        let clauses = split_issue_clauses(&text);
        let mut last_hit: Option<usize> = None;
        for (ci, clause) in clauses.iter().enumerate() {
            let mut hits: Vec<&CompiledAdviceRule> = Vec::new();
            let mut max_priority: std::collections::HashMap<&str, u8> =
                std::collections::HashMap::new();
            for rule in compiled_advice_rules() {
                if !rule.regex.is_match(clause) {
                    continue;
                }
                hits.push(rule);
                let entry = max_priority.entry(rule.group).or_insert(0);
                if rule.priority > *entry {
                    *entry = rule.priority;
                }
            }
            // 与前端一致：后半句单独看没有主语时，回并到最近命中的句子再匹配一次。
            if hits.is_empty() {
                if let Some(start) = last_hit {
                    if ci > start {
                        let merged = clauses[start..=ci].join("，");
                        for rule in compiled_advice_rules() {
                            if !rule.regex.is_match(&merged) {
                                continue;
                            }
                            hits.push(rule);
                            let entry = max_priority.entry(rule.group).or_insert(0);
                            if rule.priority > *entry {
                                *entry = rule.priority;
                            }
                        }
                    }
                }
            }
            if hits.is_empty() {
                continue;
            }
            last_hit = Some(ci);
            // 这一句有具体规则时，不再补同类泛建议；同一分组只保留最高优先级规则。
            let has_specific = hits.iter().any(|r| r.priority >= 3);
            for rule in hits {
                if has_specific && rule.priority < 3 {
                    continue;
                }
                if max_priority.get(rule.group).copied().unwrap_or(0) != rule.priority {
                    continue;
                }
                if !out.iter().any(|x| x == rule.advice) {
                    out.push(rule.advice.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        if !had_problem_text {
            return String::new();
        }
        // 有问题项但确实一条规则都没命中时，才给通用兜底。
        out.push(ADVICE_FALLBACK.to_string());
    }
    out.iter()
        .enumerate()
        .map(|(i, a)| format!("{}. {a}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}
struct ReportStats {
    total: usize,
    removed: usize,
    checked: usize,
    normal: usize,
    abnormal: usize,
    problems: usize,
    photos: usize,
}

fn compute_stats(
    st: &AppState,
    project: &str,
    month: &str,
    tenants: &[String],
    recs: &std::collections::BTreeMap<String, Value>,
    include_photos: bool,
) -> ReportStats {
    let mut s = ReportStats {
        total: tenants.len(),
        removed: 0,
        checked: 0,
        normal: 0,
        abnormal: 0,
        problems: 0,
        photos: 0,
    };
    for name in tenants {
        let Some(rec) = recs.get(name) else { continue };
        let status = status_of(Some(rec));
        if status == "未检查" {
            continue;
        }
        s.checked += 1;
        match status {
            "正常" => s.normal += 1,
            "异常" => {
                s.abnormal += 1;
                s.problems += problems_of(rec).len();
            }
            _ => {}
        }
        if include_photos {
            for fname in st.list_tenant_photos(project, month, name) {
                if st
                    .tenant_fit_thumb(project, month, name, &fname, 2400)
                    .is_some()
                {
                    s.photos += 1;
                }
            }
        }
    }
    s
}

pub fn export_word(
    st: &AppState,
    project: &str,
    month: &str,
    sort_key: &str,
    task: Option<&str>,
) -> ApiResult {
    let _export_guard = st.lock_exports();
    st.export_task_report(task, 5, "正在读取承租单位与检查记录");
    if !docgen::valid_month(month) {
        return ApiResult::err("月份格式不正确（应为 YYYY-MM）");
    }
    let proj = match st.load_project(project) {
        Ok(p) => p,
        Err(e) => return ApiResult::err(e),
    };
    let base = match st.load_tenant_base(project) {
        Ok(v) => v,
        Err(e) => return ApiResult::err(e),
    };
    let recs = match st.load_tenant_record(project, month) {
        Ok(r) => r,
        Err(e) => return ApiResult::err(e),
    };
    if recs.is_empty() {
        return ApiResult::err("本月还没有录入承租单位检查数据");
    }

    // 顺序 = 基础信息里的承租单位顺序，再补记录里多出来的名称（已移除单位）。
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
    let had_any = !tenants.is_empty();
    // 该月已忽略的单位整体跳过：封面统计、逐户明细、整改建议和照片都不再包含。
    let ignored = crate::store::ignored_names(&base, crate::store::IGNORE_TENANTS, month);
    tenants.retain(|n| !ignored.iter().any(|x| x == n));
    if tenants.is_empty() {
        return ApiResult::err(if had_any {
            "本月需要统计的承租单位都已忽略，没有可导出的内容"
        } else {
            "还没有承租单位，请先在「基础信息管理」添加"
        });
    }
    // 工作台显示和 Word 导出共用同一个排序参数，避免两边顺序不一致。
    sort_tenants(
        &mut tenants,
        &configured,
        &recs,
        parse_tenant_sort(sort_key),
    );
    let removed = tenants
        .iter()
        .filter(|n| !configured.iter().any(|c| c == *n))
        .count();

    let template = match load_template_result(st, project) {
        Ok(t) => t,
        Err(e) => return ApiResult::err(e),
    };
    // 先并行生成照片缩略图，再统计有效照片数；否则首次导出会逐张串行解码。
    if template.include_photos {
        st.export_task_report(task, 25, "正在准备现场照片（首次较慢）");
        prepare_tenant_thumbnails(st, project, month, &tenants, &recs, task);
        st.export_task_report(task, 55, "照片准备完成，正在统计");
    }
    let mut stats = compute_stats(st, project, month, &tenants, &recs, template.include_photos);
    stats.removed = removed;
    let month_label = docgen::month_label(month);
    let pname = text_of(&proj, "项目名称");
    let pname = if pname.is_empty() { project } else { &pname };

    let unit = if template.unit.trim().is_empty() {
        text_of(&proj, "维保单位")
    } else {
        template.unit.clone()
    };
    let staff = if template.staff.trim().is_empty() {
        text_of(&proj, "维保人员")
    } else {
        template.staff.clone()
    };

    let problem_library = load_problem_library(st);

    let mut doc = DocBuilder::new();
    doc.media_base = month.to_string();
    let mut media: Vec<(String, PathBuf)> = Vec::new();

    build_cover(
        &mut doc,
        pname,
        &month_label,
        &unit,
        &staff,
        &template,
        &stats,
    );
    st.export_task_report(task, 60, "正在生成封面与汇总");
    build_summary(
        &mut doc,
        pname,
        &month_label,
        &unit,
        &template,
        &stats,
        &tenants,
        &configured,
        &recs,
    );
    // 只要有已检查的承租单位，明细段就要生成——问题项/整改建议不能因为没照片而整段消失。
    let has_checked = tenants.iter().any(|n| status_of(recs.get(n)) != "未检查");
    if has_checked {
        st.export_task_report(task, 68, "正在写入逐户检查明细");
        build_inspection_photos(
            &mut doc,
            st,
            project,
            month,
            &tenants,
            &configured,
            &recs,
            &template,
            &problem_library,
            &mut media,
        );
    }
    if !template.closing.trim().is_empty() {
        para(
            &mut doc,
            &template.closing,
            18,
            false,
            "center",
            FONT,
            "6B7280",
            360,
            0,
        );
    }

    let out_dir = st.outputs_dir();
    let mm = docgen::month_compact(month);
    let file_base = AppState::safe(pname);
    let out_path = out_dir.join(format!("{file_base}承租单位月检查报告{mm}.docx"));

    let header = tenant_header_xml(&month_label);
    st.export_task_report(task, 92, "正在打包 Word 文件");
    match docgen::write_package(&out_path, &doc, &media, &header, &docgen::footer_xml()) {
        Ok(_) => ApiResult::data(json!({
            "filename": out_path.file_name().map(|n| n.to_string_lossy().to_string()),
            "path": docgen::download_url(&out_path, &st.root),
            "size": std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
        })),
        Err(e) => ApiResult::err(format!("生成失败：{e}")),
    }
}

fn build_cover(
    doc: &mut DocBuilder,
    project_name: &str,
    month_label: &str,
    unit: &str,
    staff: &str,
    template: &TenantTemplate,
    stats: &ReportStats,
) {
    let count_text = if stats.removed > 0 {
        format!(
            "共 {} 家承租单位（含 {} 家已移除）",
            stats.total, stats.removed
        )
    } else {
        format!("共 {} 家承租单位", stats.total)
    };
    docgen::cover_shell(
        doc,
        &template.title,
        month_label,
        &count_text,
        &[
            ("项目名称", project_name),
            ("检查单位", unit),
            ("检查人员", staff),
            ("检查月份", month_label),
        ],
    );
}
fn auto_intro(project_name: &str, month_label: &str, unit: &str, stats: &ReportStats) -> String {
    let checker = if unit.trim().is_empty() {
        "我单位"
    } else {
        unit
    };
    let mut s = format!(
        "{month_label}，{checker}对{project_name}的{}家承租单位开展了消防安全月度检查。",
        stats.total
    );
    if stats.checked == 0 {
        s.push_str(&format!("本月尚未完成检查，共{}家未检查。", stats.total));
        return s;
    }
    s.push_str(&format!(
        "本次共检查{}家，其中正常{}家，发现问题{}家、问题{}项。",
        stats.checked, stats.normal, stats.abnormal, stats.problems
    ));
    if stats.checked < stats.total {
        s.push_str(&format!("另有{}家未检查。", stats.total - stats.checked));
    }
    if stats.removed > 0 {
        s.push_str(&format!(
            "其中{}家已从基础信息移除，历史记录一并列出。",
            stats.removed
        ));
    }
    if stats.photos > 0 {
        s.push_str(&format!("现场问题照片{}张附后。", stats.photos));
    }
    s
}

fn render_placeholders(text: &str, values: &[(&str, String)]) -> String {
    let mut out = text.to_string();
    for (k, v) in values {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_summary(
    doc: &mut DocBuilder,
    project_name: &str,
    month_label: &str,
    unit: &str,
    template: &TenantTemplate,
    stats: &ReportStats,
    tenants: &[String],
    configured: &[String],
    recs: &std::collections::BTreeMap<String, Value>,
) {
    page_break(doc);
    section_title(doc, "检查情况汇总");

    let intro = if template.intro.trim().is_empty() {
        auto_intro(project_name, month_label, unit, stats)
    } else {
        render_placeholders(
            &template.intro,
            &[
                ("项目名称", project_name.to_string()),
                ("月份", month_label.to_string()),
                ("检查单位", unit.to_string()),
                ("承租单位数", stats.total.to_string()),
                ("检查数", stats.checked.to_string()),
                ("正常数", stats.normal.to_string()),
                ("异常数", stats.abnormal.to_string()),
                ("问题项数", stats.problems.to_string()),
                ("照片数", stats.photos.to_string()),
            ],
        )
    };
    para_first_line(doc, &intro, 21, "both", FONT, 420, 60, 120);

    // 统一汇总表：与实测记录报告完全同一套版式（用户要求两边模板一致）。
    // 首行三栏等宽：检查日期左对齐（与下方标签同起点），单位名称/结论居中。
    // 不设序号——用户明确要求去掉 01/02/03。
    let mut rows: Vec<crate::docgen::SummaryRow> = Vec::new();
    for name in tenants.iter() {
        let rec = recs.get(name);
        let status = status_of(rec);
        let problems = rec.map(problems_of).unwrap_or_default();
        let date = rec
            .and_then(|r| r.get("日期"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_removed = !configured.iter().any(|c| c == name);
        let date_text = if status == "未检查" || date.is_empty() {
            "—"
        } else {
            date
        };
        // 结论栏：与实测记录同一措辞体系
        let (verdict, color, icon, icon_color) = match status {
            "正常" => ("正常".to_string(), "067647", "✓", "067647"),
            "异常" => ("有异常".to_string(), "B42318", "·", "B42318"),
            _ => ("未检查".to_string(), "6B7280", "", "6B7280"),
        };
        // 标题三段：日期 | 单位 | 结论；日期在第一栏（用户要求「日期在前」）。
        // 序号 01/02/03 已按用户要求删除，不再出现在标题里。
        let header_date = if date_text == "—" {
            "—".to_string()
        } else {
            format!("检查日期：{date_text}")
        };
        rows.push(crate::docgen::SummaryRow {
            date: header_date,
            name: name.clone(),
            name_note: if is_removed {
                "（已移除）".to_string()
            } else {
                String::new()
            },
            date_note: String::new(),
            verdict,
            verdict_color: color,
            verdict_icon: icon,
            verdict_icon_color: icon_color,
            problems,
            problems_label: "发现问题：",
            handle: String::new(),
        });
    }
    crate::docgen::summary_table(doc, &rows);
}

fn prepare_tenant_thumbnails(
    st: &AppState,
    project: &str,
    month: &str,
    tenants: &[String],
    recs: &std::collections::BTreeMap<String, Value>,
    task: Option<&str>,
) {
    let mut jobs: Vec<(String, String)> = Vec::new();
    for name in tenants {
        if status_of(recs.get(name)) == "未检查" {
            continue;
        }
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
                    let _ = st.tenant_fit_thumb(project, month, tenant, fname, 2400);
                    let n = done_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n.is_multiple_of(5) || n == total {
                        let pct = 25 + (n * 28 / total.max(1)) as u8;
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

#[allow(clippy::too_many_arguments)]
fn build_inspection_photos(
    doc: &mut DocBuilder,
    st: &AppState,
    project: &str,
    month: &str,
    tenants: &[String],
    configured: &[String],
    recs: &std::collections::BTreeMap<String, Value>,
    template: &TenantTemplate,
    library: &[(String, String)],
    media: &mut Vec<(String, PathBuf)>,
) {
    page_break(doc);
    section_title(doc, "检查内容、现场照片及整改建议");
    let intro = if template.include_photos {
        "以下按承租单位列示检查内容、现场照片及整改建议；正常户照片用于留存检查记录。"
    } else {
        "以下按承租单位列示检查结果、发现问题及整改建议。"
    };
    para_first_line(doc, intro, 21, "left", FONT, 285, 0, 100);

    const PER_ROW: usize = 4;
    let cell_w = TABLE_W / PER_ROW as u32;
    let widths = [cell_w; PER_ROW];
    let mut emitted = false;
    let mut had_photo_files = false;

    for name in tenants {
        let Some(rec) = recs.get(name) else { continue };
        let status = status_of(Some(rec));
        if status == "未检查" {
            continue;
        }
        let photos = if template.include_photos {
            st.list_tenant_photos(project, month, name)
        } else {
            Vec::new()
        };
        if !photos.is_empty() {
            had_photo_files = true;
        }
        // 异常户即使没有照片也必须出现在报告里——有问题项不能因为缺照片被漏掉。
        let keep_without_photo = status == "异常";
        let problems = problems_of(rec);
        let advice = if status == "异常" {
            advice_of(rec, &template.default_advice, library)
        } else {
            String::new()
        };
        let mut meta_para = String::new();
        if status == "异常" {
            if problems.is_empty() {
                meta_para.push_str(&labeled_text_paragraph(
                    "发现问题：",
                    "（未填写具体问题）",
                    21,
                    "1F2328",
                    60,
                ));
            } else {
                meta_para.push_str(&labeled_items_section(
                    "发现问题：",
                    &problems,
                    21,
                    "1F2328",
                ));
            }
            if !advice.trim().is_empty() {
                let advice_items: Vec<String> = advice
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .map(|l| strip_leading_number(l).to_string())
                    .collect();
                if !advice_items.is_empty() {
                    meta_para.push_str(&labeled_items_section(
                        "整改建议：",
                        &advice_items,
                        21,
                        "1F2328",
                    ));
                }
            }
        } else {
            meta_para.push_str(&labeled_text_paragraph(
                "检查结果：",
                "正常",
                21,
                "1F2328",
                60,
            ));
        }

        // 只保留能成功生成缩略图的照片，避免出现空白格。
        let mut thumbs: Vec<(String, PathBuf)> = Vec::new();
        for fname in &photos {
            if let Some(thumb) = st.tenant_fit_thumb(project, month, name, fname, 2400) {
                thumbs.push((fname.clone(), thumb));
            }
        }
        if thumbs.is_empty() && !keep_without_photo {
            continue;
        }
        emitted = true;
        let total_chunks = thumbs.len().div_ceil(PER_ROW);
        let is_removed = !configured.iter().any(|c| c == name);
        let display_name = if is_removed {
            format!("{name}（已移除）")
        } else {
            name.clone()
        };
        let suffix = if status == "异常" {
            if !template.include_photos {
                format!("（问题 {} 项）", problems.len())
            } else if thumbs.is_empty() {
                format!("（问题 {} 项 · 未上传照片）", problems.len())
            } else {
                format!("（问题 {} 项 · 照片 {} 张）", problems.len(), thumbs.len())
            }
        } else if !template.include_photos {
            "（检查正常）".to_string()
        } else if thumbs.is_empty() {
            "（检查正常 · 未上传照片）".to_string()
        } else {
            format!("（检查正常 · 照片 {} 张）", thumbs.len())
        };
        let suffix_color = if status == "异常" {
            "B42318"
        } else {
            "067647"
        };
        table_start(doc, &widths, true);
        // 第一行只放标题，作为可重复表头；这样跨页时只重复“承租单位+张数”。
        row_start_keep(doc, 520, true, true);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{tw}" w:type="dxa"/><w:gridSpan w:val="{n}"/><w:shd w:val="clear" w:color="auto" w:fill="{bg}"/><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:keepNext/><w:spacing w:before="90" w:after="50" w:line="240" w:lineRule="auto"/><w:jc w:val="center"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:b/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{name}</w:t></w:r><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:b/><w:color w:val="{sc}"/><w:sz w:val="21"/><w:szCs w:val="21"/></w:rPr><w:t xml:space="preserve">{suffix}</w:t></w:r></w:p></w:tc>"#,
            tw = TABLE_W,
            n = PER_ROW,
            bg = HEAD_BG,
            f = FONT,
            name = esc(&display_name),
            sc = suffix_color,
            suffix = esc(&suffix)
        ));
        row_end(doc);
        // 第二行放发现问题/整改建议，不设为表头，跨页时不重复。
        row_start(doc, 260, false);
        doc.body.push_str(&format!(
            r#"<w:tc><w:tcPr><w:tcW w:w="{tw}" w:type="dxa"/><w:gridSpan w:val="{n}"/><w:vAlign w:val="top"/></w:tcPr>{meta_para}</w:tc>"#,
            tw = TABLE_W,
            n = PER_ROW,
            meta_para = meta_para
        ));
        row_end(doc);
        for (chunk_idx, chunk) in thumbs.chunks(PER_ROW).enumerate() {
            let is_last = chunk_idx + 1 == total_chunks;
            let spans = photo_spans(chunk.len(), PER_ROW, is_last);
            row_start(doc, 3180, false);
            for (i, (_, thumb)) in chunk.iter().enumerate() {
                let span = spans[i];
                let cw = cell_w * span as u32;
                let (iw, ih) = fitted_dims(thumb, 1440000, 1920000);
                let rid = media.len() + 1;
                let media_name = format!("timage{rid}.jpeg");
                media.push((media_name.clone(), thumb.clone()));
                doc.body.push_str(&format!(
                    r#"<w:tc><w:tcPr><w:tcW w:w="{cw}" w:type="dxa"/><w:gridSpan w:val="{span}"/><w:tcMar><w:top w:w="0" w:type="dxa"/><w:left w:w="28" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="28" w:type="dxa"/></w:tcMar><w:vAlign w:val="center"/></w:tcPr><w:p><w:pPr><w:spacing w:before="60" w:after="60"/><w:jc w:val="center"/></w:pPr><w:r><w:drawing><wp:inline distT="0" distB="0" distL="0" distR="0"><wp:extent cx="{iw}" cy="{ih}"/><wp:effectExtent l="0" t="0" r="0" b="0"/><wp:docPr id="{rid}" name="Picture {rid}"/><wp:cNvGraphicFramePr><a:graphicFrameLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/></wp:cNvGraphicFramePr><a:graphic xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:nvPicPr><pic:cNvPr id="{rid}" name="{media_name}"/><pic:cNvPicPr><a:picLocks noChangeAspect="1"/></pic:cNvPicPr></pic:nvPicPr><pic:blipFill><a:blip r:embed="rIdPic{rid}"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="{iw}" cy="{ih}"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:tc>"#,
                    cw = cw,
                    span = span,
                    iw = iw,
                    ih = ih,
                    rid = rid,
                    media_name = media_name
                ));
            }
            row_end(doc);
        }
        table_end(doc);
        // 相邻表格在 Word 中会合并，必须用空段隔开。
        para(doc, "", 6, false, "", FONT, "", 0, 0);
    }

    if !emitted {
        let msg = if !template.include_photos {
            "（本月没有需要列示的异常项）"
        } else if had_photo_files {
            "（本月现场照片无法读取，请重新上传有效的 JPG/PNG 图片）"
        } else {
            "（本月已检查的承租单位均正常，且未上传现场照片）"
        };
        para(doc, msg, 21, false, "center", FONT, "6B7280", 100, 100);
    }
}

/// 最后一行照片的列跨度：尽量均分整行，避免出现空单元格。
pub(crate) fn photo_spans(count: usize, per_row: usize, is_last: bool) -> Vec<usize> {
    if count == 0 {
        return Vec::new();
    }
    if !is_last {
        return vec![1; count];
    }
    let base = per_row / count;
    let rem = per_row % count;
    (0..count)
        .map(|i| base + usize::from(i >= count - rem))
        .collect()
}

/// 按原图比例缩放到指定 EMU 盒子内。
pub(crate) fn fitted_dims(path: &Path, box_w: u32, box_h: u32) -> (u32, u32) {
    match image::image_dimensions(path) {
        Ok((w, h)) if w > 0 && h > 0 => {
            let s = (box_w as f64 / w as f64).min(box_h as f64 / h as f64);
            (
                ((w as f64 * s).round() as u32).max(1),
                ((h as f64 * s).round() as u32).max(1),
            )
        }
        _ => (box_w, box_h),
    }
}

fn tenant_header_xml(label: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:pBdr><w:bottom w:val="single" w:sz="4" w:space="4" w:color="D6DCE4"/></w:pBdr><w:spacing w:after="0"/><w:jc w:val="right"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="{f}" w:eastAsia="{f}" w:hAnsi="{f}"/><w:sz w:val="18"/><w:color w:val="6B7280"/></w:rPr><w:t xml:space="preserve">承租单位消防安全月检查　｜　{label}</w:t></w:r></w:p>
</w:hdr>"#,
        f = FONT,
        label = esc(label)
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extinguisher_expiry_does_not_add_hydrant_storage_advice() {
        // “消火栓内 2 具灭火器过期”说的是灭火器过期，不是箱内违规存放。
        // 旧规则里的 消火栓.*内.*灭火器 会误命中，导致多出一条“清理箱门”的建议。
        let lib = builtin_problem_library();
        let advice = recommend_advice(&["1F东北角消火栓内2具灭火器过期".to_string()], &lib);
        assert!(advice.contains("灭火器"), "{advice}");
        assert!(
            !advice.contains("违规存放"),
            "不应串到箱内违规存放：{advice}"
        );
        assert!(!advice.contains("。；"), "建议里不应出现「。；」：{advice}");
    }

    #[test]
    fn hydrant_storage_advice_still_fires_for_real_storage() {
        let lib = builtin_problem_library();
        let advice = recommend_advice(&["1F消火栓内堆放灭火器".to_string()], &lib);
        assert!(advice.contains("违规存放"), "{advice}");
    }

    #[test]
    fn template_fields_merge_with_defaults() {
        let d = TenantTemplate::from_value(&json!({}));
        assert_eq!(d.title, DEFAULT_TITLE);
        assert_eq!(d.closing, DEFAULT_CLOSING);
        assert_eq!(d.unit, "");
        assert!(d.include_photos);

        let t = TenantTemplate::from_value(&json!({
            "报告标题": "  自定义标题  ",
            "检查单位": "测试单位",
            "检查人员": "张三",
            "报告说明": "{月份}检查{承租单位数}家",
            "结尾说明": "",
            "附现场照片": false,
        }));
        assert_eq!(t.title, "自定义标题");
        assert_eq!(t.unit, "测试单位");
        assert_eq!(t.staff, "张三");
        assert_eq!(t.intro, "{月份}检查{承租单位数}家");
        // 用户主动清空结尾说明时保持为空，不再回落默认值
        assert_eq!(t.closing, "");
        assert!(!t.include_photos);

        let t2 = TenantTemplate::from_value(&json!({
            "默认整改建议": "请限期整改并复查。",
        }));
        assert_eq!(t2.default_advice, "请限期整改并复查。");
    }

    #[test]
    fn status_and_problems_are_normalized() {
        let lib = builtin_problem_library();
        assert_eq!(status_of(None), "未检查");
        assert_eq!(status_of(Some(&json!({"状态": "正常"}))), "正常");
        assert_eq!(status_of(Some(&json!({"状态": "异常"}))), "异常");
        assert_eq!(status_of(Some(&json!({"状态": "有问题"}))), "异常");
        assert_eq!(status_of(Some(&json!({"状态": "未检查"}))), "未检查");
        assert_eq!(status_of(Some(&json!({"状态": "未知"}))), "未检查");

        let rec = json!({"问题项": [" 灭火器过期 ", "", 3, "疏散通道堵塞", "灭火器过期"]});
        // 空项、非字符串和重复项都应在读取时清掉
        assert_eq!(problems_of(&rec), vec!["灭火器过期", "疏散通道堵塞"]);

        // 连续标点合并、末尾标点清理
        assert_eq!(clean_problem_text("灭火器过期；；"), "灭火器过期");
        assert_eq!(clean_problem_text("水带连接头丢失、；"), "水带连接头丢失");
        assert_eq!(clean_problem_text("问题A；；问题B"), "问题A；问题B");

        // 自动建议但问题项已清空时，不能回退到旧保存的自动建议
        assert_eq!(
            advice_of(
                &json!({"整改建议": "1. 旧建议", "整改建议来源": "auto", "问题项": []}),
                "默认建议",
                &lib
            ),
            ""
        );

        let auto = recommend_advice(&["灭火器过期".to_string()], &lib);
        assert!(auto.contains("灭火器"));
        let train = recommend_advice(&["员工不会使用灭火器".to_string()], &lib);
        assert!(train.contains("培训"));
        assert_eq!(
            advice_of(&json!({"问题项": ["灭火器过期"]}), "默认建议", &lib),
            auto
        );
        // 有问题项时显式清空整改建议，尊重用户，不再自动补回
        assert_eq!(
            advice_of(
                &json!({"整改建议": "", "问题项": ["灭火器过期"]}),
                "默认建议",
                &lib
            ),
            ""
        );
        // 没有问题项时，空建议回落到模板默认建议
        assert_eq!(
            advice_of(&json!({"整改建议": ""}), "默认建议", &lib),
            "默认建议"
        );
        assert_eq!(
            advice_of(&json!({"整改建议": "手动建议"}), "默认建议", &lib),
            "手动建议"
        );
    }

    #[test]
    fn strip_numbered_advice_prefix() {
        assert_eq!(strip_leading_number("1. 立即整改"), "立即整改");
        assert_eq!(strip_leading_number("10. 复查"), "复查");
        assert_eq!(strip_leading_number("没有编号"), "没有编号");
    }

    #[test]
    fn advice_library_and_rules_match_frontend() {
        assert_eq!(compiled_advice_rules().len(), ADVICE_RULES.len());
        let lib = builtin_problem_library();
        for (name, advice) in &lib {
            assert_eq!(exact_advice(name, &lib), Some(advice.as_str()));
        }
        let a = recommend_advice(&["消火栓箱缺少检查状态卡、缺少水带".to_string()], &lib);
        assert!(a.contains("补齐消防水带及连接头"), "{a}");
        let b = recommend_advice(&["灭火器无检查记录".to_string()], &lib);
        assert!(b.contains("建立灭火器月度检查卡"), "{b}");
        let c = recommend_advice(&["灭火器过期2具已收走，未配置".to_string()], &lib);
        assert!(c.contains("立即更换、充装或补配灭火器"), "{c}");
    }

    #[test]
    fn advice_rules_cover_multi_issue_text() {
        let lib = builtin_problem_library();
        let a = recommend_advice(&[
            "一层西门安全出口灯具故障不点亮、东门缺少安全出口灯具、后厨走道疏散指示灯具、消防水带连接头丢失"
                .to_string(),
        ], &lib);
        assert!(a.contains("安全出口灯具"));
        assert!(a.contains("疏散指示"));
        assert!(a.contains("消防水带"));

        let b = recommend_advice(
            &["灭火器过期已通知负责人更换、状态卡日期超出当月".to_string()],
            &lib,
        );
        assert!(b.contains("灭火器"));
        assert!(b.contains("跟踪"));
        assert!(b.contains("状态卡"));

        let c = recommend_advice(&["上月检查未整改".to_string()], &lib);
        assert!(c.contains("监督管理部门"));

        // 后半句没有主语时，回并上一句再匹配，不能漏“未配置”
        let e = recommend_advice(&["灭火器过期2具已收走，未配置".to_string()], &lib);
        assert!(e.contains("立即更换、充装或补配灭火器"), "{e}");
        assert!(!e.contains("建议限期整改"), "{e}");

        let d = recommend_advice(&["一个没有关键词的特殊隐患".to_string()], &lib);
        assert!(d.contains("监督管理部门"));
        assert!(!d.contains("物业"));
        assert!(!d.contains("维保单位"));
    }

    #[test]
    fn tenant_sort_modes_and_removed_last() {
        let configured = vec![
            "A".to_string(),
            "B".to_string(),
            "C".to_string(),
            "D".to_string(),
        ];
        let mut recs = std::collections::BTreeMap::new();
        recs.insert(
            "A".to_string(),
            json!({"状态": "异常", "日期": "2026-11-05", "问题项": ["问题1", "问题2"]}),
        );
        recs.insert(
            "B".to_string(),
            json!({"状态": "正常", "日期": "2026-11-10", "问题项": []}),
        );
        recs.insert(
            "D".to_string(),
            json!({"状态": "异常", "日期": "2026-11-01", "问题项": ["1", "2", "3", "4", "5"]}),
        );
        recs.insert(
            "E".to_string(),
            json!({"状态": "异常", "日期": "2026-11-20", "问题项": ["x"]}),
        );

        let ordered = |sort| {
            let mut v: Vec<String> = configured.clone();
            v.push("E".to_string());
            sort_tenants(&mut v, &configured, &recs, sort);
            v
        };
        assert_eq!(ordered(TenantSort::Base), vec!["A", "B", "C", "D", "E"]);
        assert_eq!(ordered(TenantSort::Abnormal), vec!["A", "D", "B", "C", "E"]);
        assert_eq!(
            ordered(TenantSort::Unchecked),
            vec!["C", "A", "D", "B", "E"]
        );
        assert_eq!(ordered(TenantSort::Problems), vec!["D", "A", "B", "C", "E"]);
        assert_eq!(ordered(TenantSort::Date), vec!["B", "A", "D", "C", "E"]);
    }

    #[test]
    fn photo_spans_distribute_without_empty_cells() {
        assert_eq!(photo_spans(4, 4, false), vec![1, 1, 1, 1]);
        assert_eq!(photo_spans(3, 4, true), vec![1, 1, 2]);
        assert_eq!(photo_spans(2, 4, true), vec![2, 2]);
        assert_eq!(photo_spans(1, 4, true), vec![4]);
        assert!(photo_spans(0, 4, true).is_empty());
    }

    #[test]
    fn template_is_per_project_and_corrupt_is_not_overwritten() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("wb_tenant_tpl_{}_{}", std::process::id(), stamp));
        let _ = std::fs::remove_dir_all(&dir);
        let st = AppState::new(dir.clone());

        save_template(&st, "甲项目", &json!({"报告标题": "甲标题"})).unwrap();
        save_template(&st, "乙项目", &json!({"报告标题": "乙标题"})).unwrap();
        assert_eq!(
            load_template_json(&st, "甲项目").unwrap()["报告标题"],
            "甲标题"
        );
        assert_eq!(
            load_template_json(&st, "乙项目").unwrap()["报告标题"],
            "乙标题"
        );
        assert_eq!(
            load_template_json(&st, "丙项目").unwrap()["报告标题"],
            DEFAULT_TITLE
        );

        // 损坏文件：读取报错，保存拒绝覆盖
        let p = st.tenant_template_path("甲项目");
        std::fs::write(&p, "{bad json").unwrap();
        assert!(load_template_json(&st, "甲项目").is_err());
        assert!(save_template(&st, "甲项目", &json!({})).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn placeholders_are_replaced() {
        let out = render_placeholders(
            "{月份}检查{检查数}家，正常{正常数}家。",
            &[
                ("月份", "2026年11月".to_string()),
                ("检查数", "4".to_string()),
                ("正常数", "3".to_string()),
            ],
        );
        assert_eq!(out, "2026年11月检查4家，正常3家。");
    }
}
