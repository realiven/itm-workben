//! 承租整改建议自动生成（与旧版 tenant_docgen::recommend_advice 一致）。

use regex::Regex;
use std::sync::OnceLock;

pub const ADVICE_FALLBACK: &str =
    "建议限期整改，整改完成后由监督管理部门复查，并留存整改前后照片。";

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

struct CompiledAdviceRule {
    regex: Regex,
    advice: &'static str,
    group: &'static str,
    priority: u8,
}

fn compiled_advice_rules() -> &'static [CompiledAdviceRule] {
    static RULES: OnceLock<Vec<CompiledAdviceRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        ADVICE_RULES
            .iter()
            .map(|r| CompiledAdviceRule {
                regex: Regex::new(r.pattern).expect("内置整改建议规则正则必须有效"),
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

fn split_issue_clauses(text: &str) -> Vec<&str> {
    text.split(['、', '，', '。', '；', ';', ','])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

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

/// 按当前词库与规则生成整改建议（每条问题一行编号）。
pub fn recommend_advice(problems: &[String], library: &[(String, String)]) -> String {
    let mut out: Vec<String> = Vec::new();
    let had_problem_text = problems.iter().any(|p| !clean_problem_text(p).is_empty());
    for p in problems {
        let text = clean_problem_text(p);
        if text.is_empty() {
            continue;
        }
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
            let mut max_priority: std::collections::HashMap<&str, u8> = std::collections::HashMap::new();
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
        out.push(ADVICE_FALLBACK.to_string());
    }
    out.iter()
        .enumerate()
        .map(|(i, a)| format!("{}. {a}", i + 1))
        .collect::<Vec<_>>()
        .join("
")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_library_match_used() {
        let lib = vec![("灭火器过期或压力不足".to_string(), "立即更换或充装灭火器。".to_string())];
        let out = recommend_advice(&["灭火器过期或压力不足".to_string()], &lib);
        assert_eq!(out, "1. 立即更换或充装灭火器。");
    }

    #[test]
    fn rule_match_when_not_in_library() {
        let out = recommend_advice(&["安全出口锁闭".to_string()], &[]);
        assert!(out.contains("安全出口"), "应命中安全出口规则: {out}");
        assert!(out.starts_with("1. "), "应编号: {out}");
    }

    #[test]
    fn fallback_when_no_rule_matches() {
        let out = recommend_advice(&["某个完全不匹配的问题".to_string()], &[]);
        assert_eq!(out, format!("1. {}", ADVICE_FALLBACK));
    }

    #[test]
    fn empty_problems_returns_empty() {
        assert_eq!(recommend_advice(&[], &[]), "");
        assert_eq!(recommend_advice(&["  ".to_string()], &[]), "");
    }
}
