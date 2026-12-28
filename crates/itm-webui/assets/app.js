/* itm-workben - 前端（原生 JS，无构建） */
'use strict';

// ==================== 状态 ====================

const S = {
  page: localStorage.getItem('wb_page') || 'home',
  project: localStorage.getItem('wb_project') || '',
  month: localStorage.getItem('wb_month') || '',
  tenantMonth: localStorage.getItem('wb_tenant_month') || '',
  tenantDate: localStorage.getItem('wb_tenant_date') || '',
  tenantSort: localStorage.getItem('wb_tenant_sort') || 'base',
  dailyDate: localStorage.getItem('wb_daily_date') || '',
  monthPicked: false,  // 用户是否在本会话里手动选过月份
  editing: null,       // {building, draft}
  projects: [],
  records: {},
  standard: {},
};
// 支持 ?page=rules 这类直达链接；正常打开时不传参数，不改变原有记忆。
(() => {
  const p = new URLSearchParams(location.search).get('page');
  if (p && ['home', 'fire', 'tenant', 'daily', 'ledger', 'baseinfo', 'rules', 'data'].includes(p)) S.page = p;
})();

// ==================== 主题 ====================
// 跟随 Windows「应用模式」；侧栏右上角小图标可循环切换 跟随系统 / 深色 / 浅色，存本机 localStorage。
const THEME_KEY = 'itm-workben.theme';
const THEME_LABELS = { auto: '跟随系统', dark: '深色', light: '浅色' };
const THEME_ICONS = { auto: '🖥️', dark: '🌙', light: '☀️' };
function themeMode() {
  try { return localStorage.getItem(THEME_KEY) || 'auto'; } catch (_) { return 'auto'; }
}
function updateThemeToggle() {
  const btn = document.getElementById('themeToggle');
  if (!btn) return;
  const mode = themeMode();
  const label = THEME_LABELS[mode] || THEME_LABELS.auto;
  btn.textContent = THEME_ICONS[mode] || THEME_ICONS.auto;
  btn.title = `外观：${label}（点击切换）`;
  btn.setAttribute('aria-label', `外观：${label}，点击切换`);
}
function applyTheme() {
  const mode = themeMode();
  const light = window.matchMedia('(prefers-color-scheme: light)').matches;
  const dark = mode === 'dark' || (mode !== 'light' && !light);
  document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  updateThemeToggle();
}
function cycleThemeMode() {
  const order = ['auto', 'dark', 'light'];
  const next = order[(order.indexOf(themeMode()) + 1) % order.length];
  try { localStorage.setItem(THEME_KEY, next); } catch (_) { /* 忽略 */ }
  applyTheme();
  toast(`外观已切换：${THEME_LABELS[next]}`);
}
window.matchMedia('(prefers-color-scheme: light)').addEventListener('change', () => {
  if (themeMode() === 'auto') applyTheme();
});

// ==================== 工具 ====================
const $ = (sel) => document.querySelector(sel);
const esc = (s) => String(s == null ? '' : s)
  .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
  .replace(/"/g, '&quot;');
// 楼栋等名称排序：与 Windows 资源管理器“按名称”一致（数字按数值、中文按系统习惯）。
// 后端 store::name_cmp 用的也是系统比较函数，两边顺序保持一致。
const NAME_COLLATOR = new Intl.Collator('zh-Hans-CN', { numeric: true, sensitivity: 'base' });
const nameCmp = (a, b) => NAME_COLLATOR.compare(String(a), String(b));

/// 汉字转拼音首字母（电信 -> dx）。数据由 /pinyin.js 提供，缺数据时退回原文匹配。
function pinyinInitials(text) {
  const map = window.__PY_INITIALS__;
  if (!map) return '';
  let out = '';
  for (const ch of String(text == null ? '' : text)) {
    const py = map.get(ch);
    if (py) out += py;
    else if (/[A-Za-z0-9]/.test(ch)) out += ch.toLowerCase();
    // 空格、标点直接忽略，方便「1#公寓」用 gy 也能搜到
  }
  return out;
}

/// 全局搜索/筛选的统一匹配器：
/// 1) 原文不区分大小写包含；2) 汉字拼音首字母包含（dx -> 电信）；
/// 3) 多个关键词用空格分开时，要求每个词都命中。
/// 以后新增搜索框、筛选条件一律调这个函数，不要再用 includes。
function textSearchMatch(text, query) {
  const q = String(query == null ? '' : query).trim().toLowerCase();
  if (!q) return true;
  const t = String(text == null ? '' : text).toLowerCase();
  if (t.includes(q)) return true;
  const terms = q.split(/\s+/).filter(Boolean);
  if (terms.length > 1) return terms.every((term) => textSearchMatch(t, term));
  const clean = q.replace(/[\s\-_/·,，.。;；:：、]+/g, '');
  if (!clean) return true;
  return pinyinInitials(t).includes(clean);
}

function todayStr() {
  const now = new Date();
  return `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}-${String(now.getDate()).padStart(2, '0')}`;
}

/// 标签文字 + 标记：4 字以内的标签统一占 4 个字宽，2/3 字的自动两端对齐，
/// 这样「备注 选填」和「楼宇名称 必填」的标记能上下对齐。
function fieldLabelHtml(text, badgeHtml) {
  const t = String(text == null ? '' : text);
  const short = [...t].length <= 4 ? ' is-4em' : '';
  return `<span class="field-label"><span class="field-label-text${short}">${esc(t)}</span>${badgeHtml}</span>`;
}
/// 生成带红色「必填」标识的字段标签 HTML（替代原来的 `*` 角标）。
/// 用法：`<label class="field">${reqLabel('发现日期')}<input ...></label>`
function reqLabel(text) {
  return fieldLabelHtml(text, '<span class="req-badge">必填</span>');
}
/// 非必填字段用绿色「选填」标识，和「必填」同宽同高，保证上下输入框起点对齐。
function optLabel(text) {
  return fieldLabelHtml(text, '<span class="req-badge is-optional">选填</span>');
}
/// 自定义短标记（如销号日期的「销号」），同样占 2 个字，颜色走绿色。
function tagLabel(text, badge) {
  return fieldLabelHtml(text, `<span class="req-badge is-optional">${esc(badge)}</span>`);
}

/// 统一必填校验：传入 [{ el, label }]，把为空/未匹配的字段加红框，
/// 聚焦第一条并 toast 提示「请填写：A、B」。全部通过返回 true。
/// 以后新增表单校验都走这里，不要各写各的 toast。
function validateRequired(fields) {
  const missing = [];
  let firstEl = null;
  for (const f of fields || []) {
    const el = typeof f.el === 'string' ? $(f.el) : f.el;
    if (!el) continue;
    const val = String(el.value == null ? '' : el.value).trim();
    const ok = f.test ? f.test(val) : !!val;
    if (!ok) {
      el.classList.add('field-missing');
      if (!firstEl) firstEl = el;
      missing.push(f.label || '');
    } else {
      el.classList.remove('field-missing');
    }
  }
  if (missing.length) {
    if (firstEl) {
      // 校验聚焦不能顺手把可搜索下拉展开：列表会盖住下面的红框/提示。
      // 给输入框打一个一次性标记，onfocus 里跳过展开；用户主动再点/输入才展开。
      firstEl._suppressComboOpen = true;
      firstEl.focus();
      setTimeout(() => { firstEl._suppressComboOpen = false; }, 300);
      try { firstEl.scrollIntoView({ block: 'center', behavior: 'smooth' }); } catch (e) { /* 老内核忽略 */ }
    }
    toast('请填写：' + missing.filter(Boolean).join('、'), true);
    return false;
  }
  return true;
}

/// 把普通输入框升级为「可搜索、必须匹配」的下拉（实体类字段专用：楼栋 / 承租单位 / 整改人…）。
/// - source: 候选名称数组（每次展开时会重新取，支持数据变化）。
/// - strict: 默认 true，值不在候选内即视为未填；保存时按必填拦截。
/// - allowAdd: 允许输入库里没有的新值（如整改人可临时新增）。
/// - onChange(value): 选值或失焦后回调。
/// 搜索走全局 textSearchMatch（含拼音首字母），和搜索框一致。
function attachCombo(input, opts) {
  if (!input) return null;
  const o = Object.assign({ strict: true, allowAdd: false, source: [], onChange: null, emptyText: '', extraValid: null }, opts || {});
  const wrap = document.createElement('div');
  wrap.className = 'combo-wrap';
  input.parentNode.insertBefore(wrap, input);
  wrap.appendChild(input);
  const list = document.createElement('div');
  list.className = 'combo-list';
  list.hidden = true;
  wrap.appendChild(list);
  let items = [];
  let active = -1;

  const src = () => (typeof o.source === 'function' ? o.source() : o.source) || [];
  /// 下拉展开方向/高度：始终给弹窗底部的「取消 / 保存」留出空间，
  /// 下方不够时向上展开，避免盖住按钮。
  const fitList = () => {
    const r = input.getBoundingClientRect();
    let below = window.innerHeight - r.bottom - 10;
    let above = r.top - 10;
    const modal = input.closest('.modal');
    if (modal) {
      const mr = modal.getBoundingClientRect();
      below = Math.min(below, mr.bottom - r.bottom - 8);
      above = Math.min(above, r.top - mr.top - 8);
      // 向上展开也不能盖住弹窗标题。
      const h3 = modal.querySelector('h3');
      if (h3) {
        const hr = h3.getBoundingClientRect();
        if (hr.bottom <= r.top) above = Math.min(above, r.top - hr.bottom - 6);
      }
      const toolbar = modal.querySelector('.toolbar:last-child');
      if (toolbar) {
        const tr = toolbar.getBoundingClientRect();
        if (tr.top >= r.bottom) below = Math.min(below, tr.top - r.bottom - 6);
        else if (tr.bottom <= r.top) above = Math.min(above, r.top - tr.bottom - 6);
      }
    }
    const want = Math.min(220, Math.max(72, items.length * 31 + 10));
    const openUp = below < Math.min(want, 150) && above > below;
    const avail = Math.max(64, openUp ? above : below);
    list.classList.toggle('combo-up', openUp);
    list.style.maxHeight = Math.min(220, avail) + 'px';
  };
  const renderList = () => {
    const q = String(input.value || '').trim();
    const pool = src();
    items = (q ? pool.filter((x) => textSearchMatch(x, q)) : pool).slice(0, 50);
    if (!items.length) {
      list.innerHTML = `<div class="combo-empty">${o.emptyText || (o.allowAdd && q ? '没有匹配项，可直接按回车新增「' + esc(q) + '」' : '没有匹配项（必须从列表中选择）')}</div>`;
    } else {
      list.innerHTML = items.map((x, i) => `<div class="combo-item${i === active ? ' active' : ''}" data-ci="${i}">${esc(x)}</div>`).join('');
      list.querySelectorAll('[data-ci]').forEach((el) => {
        el.onmousedown = (e) => { e.preventDefault(); pick(Number(el.dataset.ci)); };
      });
    }
    list.hidden = false;
    fitList();
  };
  const hide = () => { list.hidden = true; active = -1; };
  const pick = (i) => {
    if (i < 0 || i >= items.length) return;
    input.value = items[i];
    input.classList.remove('field-missing');
    hide();
    if (o.onChange) o.onChange(input.value);
    input.dispatchEvent(new Event('change', { bubbles: true }));
  };
  const commit = () => {
    const v = String(input.value || '').trim();
    if (o.strict && v && !src().includes(v) && !(o.allowAdd && v) && !(typeof o.extraValid === 'function' && o.extraValid(v))) {
      // 不匹配：按未填处理，交由 validateRequired 在保存时拦截。
      input.classList.add('field-missing');
    } else {
      input.classList.remove('field-missing');
    }
    if (o.onChange) o.onChange(v);
  };
  input.setAttribute('autocomplete', 'off');
  input.oninput = () => { active = -1; input.classList.remove('field-missing'); renderList(); };
  input.onfocus = () => { if (!input._suppressComboOpen) renderList(); };
  // 校验失败时焦点已经被程序放进输入框，用户再点不会触发 focus；
  // 这里补一次点击展开，避免“必填报错后点下拉没反应”。
  input.onclick = () => { if (list.hidden) renderList(); };
  input.onblur = () => setTimeout(() => { hide(); commit(); }, 120);
  input.onkeydown = (e) => {
    // A17：中文输入法组合态方向键/回车/Esc 属于选候选字，不截走。
    if (e.isComposing || e.keyCode === 229) return;
    if (list.hidden && (e.key === 'ArrowDown')) { renderList(); return; }
    if (e.key === 'ArrowDown') { e.preventDefault(); active = Math.min(items.length - 1, active + 1); renderList(); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); active = Math.max(0, active - 1); renderList(); }
    else if (e.key === 'Enter') {
      if (!list.hidden && active >= 0) { e.preventDefault(); pick(active); }
      else { hide(); commit(); }
    } else if (e.key === 'Escape' && !list.hidden) { e.preventDefault(); e.stopPropagation(); hide(); }
  };
  return {
    el: input,
    isValid: () => { const v = String(input.value || '').trim(); return !o.strict || (!!v && (src().includes(v) || (typeof o.extraValid === 'function' && o.extraValid(v)))); },
    value: () => String(input.value || '').trim(),
    destroy: () => { if (wrap.parentNode) wrap.parentNode.replaceChild(input, wrap); },
  };
}

// 选中历史月份时，默认检查日期落在该月，而不是永远落在今天。
function defaultDateForMonth(month) {
  const now = new Date();
  const cur = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
  return month === cur ? todayStr() : `${month}-01`;
}

// 承租单位高频隐患库：每项配一条默认整改建议，录入问题后自动预填。
// 内容按商铺、餐饮、超市、培训机构等承租场所常见消防检查问题整理。
let TENANT_PROBLEM_LIBRARY = [
  ['灭火器过期或压力不足', '立即更换或充装灭火器，确保压力指针在绿区，并建立月度检查记录。'],
  ['灭火器被遮挡或挪用', '立即移开遮挡物并归位，设置标识，禁止挪用。'],
  ['灭火器数量不足', '按配置标准补足灭火器，合理设置取用点。'],
  ['灭火器无检查记录', '建立灭火器月度检查卡，记录压力、铅封、瓶体等情况。'],
  ['疏散通道堆放杂物', '立即清理疏散通道，保持畅通，设置禁堆标识并纳入日常巡查。'],
  ['安全出口锁闭或封堵', '立即解除锁闭和封堵，确保营业期间安全出口畅通。'],
  ['安全出口标志缺失或损坏', '补齐或更换安全出口标志，确保断电后仍清晰可见。'],
  ['疏散指示标志损坏或不亮', '更换损坏的疏散指示标志，并测试应急点亮功能。'],
  ['应急照明灯具损坏或不亮', '更换损坏灯具，测试应急照明持续点亮时间。'],
  ['应急照明测试时间不足', '检查电池和应急电源，确保应急点亮时间满足规范要求。'],
  ['室内消火栓被遮挡', '清理消火栓箱前遮挡物，划设警戒线，确保箱门可正常开启。'],
  ['消火栓箱门损坏或无法开启', '维修或更换箱门，确保紧急情况下能快速开启。'],
  ['消火栓无水或压力不足', '检查管网阀门、水泵和供水，恢复正常压力并试水验证。'],
  ['水带水枪缺失或损坏', '补齐水带、水枪并规范盘放，定期检查接口完好。'],
  ['消火栓按钮故障', '维修或更换按钮，测试报警和启泵联动功能。'],
  ['防火门常开', '保持常闭防火门关闭，安装闭门器并张贴常闭标识。'],
  ['防火门闭门器损坏', '更换或维修闭门器，确保门扇自动关闭严密。'],
  ['防火门顺序器损坏', '维修或更换顺序器，确保双扇门按顺序闭合。'],
  ['防火卷帘下方堆放杂物', '清理卷帘下方及两侧障碍物，划定禁放区域。'],
  ['防火卷帘故障', '联系专业单位维修，测试手动、自动和联动降落功能。'],
  ['火灾探测器被遮挡或拆除', '恢复探测器安装，清除遮挡物，测试报警功能。'],
  ['火灾探测器故障或误报', '清洗、维修或更换探测器，排查灰尘、蒸汽等干扰源。'],
  ['手动报警按钮被遮挡或损坏', '清除遮挡物，维修或更换按钮，测试报警信号。'],
  ['消防广播不响或声音不足', '检修广播线路和扬声器，测试分区广播音量。'],
  ['消防控制室无人值班', '落实24小时值班制度，值班人员持证上岗并做好记录。'],
  ['消防控制室值班记录不全', '规范填写值班、报警、故障和交接班记录。'],
  ['电气线路私拉乱接', '拆除临时线路，规范敷设并由持证电工整改。'],
  ['电线未穿管保护', '对明敷线路穿管保护，避免与可燃物直接接触。'],
  ['插座超负荷使用', '减少大功率设备同时使用，更换合格插座并分路供电。'],
  ['配电箱周围堆放可燃物', '清理配电箱周围可燃物，保持安全距离并设置警示标识。'],
  ['配电箱门缺失或损坏', '修复或更换配电箱门，保持箱体封闭完好。'],
  ['电气线路老化或发热', '更换老化线路，检测接头和负载，消除发热隐患。'],
  ['违规使用大功率电器', '停止使用违规电器，核定用电负荷并规范取电。'],
  ['电动自行车室内停放', '立即移出室内，设置室外集中停放区域。'],
  ['电动自行车室内充电', '禁止室内充电，设置符合要求的集中充电设施。'],
  ['锂电池充电区域不符合要求', '独立设置充电区域，配置灭火器材和断电保护。'],
  ['燃气软管老化或未固定', '更换合格燃气软管并固定，定期检漏。'],
  ['燃气软管穿墙或超长', '规范燃气软管敷设，避免穿墙、超长和接头过多。'],
  ['燃气阀门未关闭或泄漏', '立即关闭阀门、通风并报修，严禁明火和电气操作。'],
  ['燃气灶具无熄火保护', '更换带熄火保护装置的灶具。'],
  ['油烟管道未定期清洗', '委托专业单位清洗油烟管道并留存记录。'],
  ['油烟净化器积油', '清洗或更换净化器滤芯，防止油污积聚。'],
  ['厨房灭火毯或灭火器缺失', '配齐灭火毯和适用的灭火器，放置在便于取用处。'],
  ['厨房与餐厅防火分隔损坏', '修复防火隔墙、防火门和封堵孔洞。'],
  ['违规住人', '立即搬离住宿人员，恢复经营用途。'],
  ['存放易燃易爆物品', '清理违规存放物品，设置专用库房并控制存量。'],
  ['装修材料不符合阻燃要求', '更换符合阻燃要求的装修材料，留存检测证明。'],
  ['施工动火未审批', '停止动火作业，办理动火审批并落实监护措施。'],
  ['动火作业无监护', '安排专人监护，清理周边可燃物并配备灭火器材。'],
  ['消防设施被擅自停用', '立即恢复消防设施，落实停用审批和替代防范措施。'],
  ['消防设施故障未报修', '登记故障并联系维保单位限期修复，修复前加强巡查。'],
  ['消防设施维保记录缺失', '建立消防设施维保台账，保存检测、维修和维保记录。'],
  ['员工不会使用灭火器', '组织灭火器使用培训和实操演练。'],
  ['员工不熟悉疏散路线', '组织疏散路线培训和应急演练。'],
  ['未开展消防培训或演练', '制定年度培训演练计划并留存签到、照片和记录。'],
  ['消防安全责任人未明确', '明确消防安全责任人和管理人，张贴职责分工。'],
  ['每日防火巡查记录缺失', '建立每日防火巡查制度，如实记录并闭环整改。'],
  ['室外消防通道被占用', '清理占用车辆和物品，保持消防车通道畅通。'],
  ['消防车通道标识缺失', '施划消防车通道标线并设置禁停标识。'],
  ['消防车通道被私家车占用', '劝离车辆，设置隔离设施并加强巡查。'],
  ['疏散楼梯间堆放杂物', '清理楼梯间杂物，保持疏散楼梯畅通。'],
  ['常闭式防火门未保持关闭', '加装闭门器、顺序器，张贴常闭标识并纳入巡查。'],
  ['防盗窗未设逃生口', '开设符合要求的逃生口，确保紧急情况下可开启。'],
  ['广告牌遮挡逃生窗', '拆除或调整广告牌，保证逃生窗和救援口可用。'],
  ['店铺夹层违规住人', '停止夹层住人，恢复经营或储物用途。'],
  ['店铺夹层疏散条件不足', '增设独立疏散通道和应急照明，确保夹层人员可安全疏散。'],
  ['仓库货物堆放过高', '控制堆垛高度和间距，保持喷淋、灯具和通道净空。'],
  ['仓库与经营区未分隔', '设置防火分隔，控制火灾蔓延。'],
  ['冷库保温材料不符合要求', '更换符合阻燃要求的保温材料，完善电气防火措施。'],
  ['消防水池或水箱水位不足', '补充水源，检查补水阀和液位报警。'],
  ['消防水泵未处于自动状态', '将消防水泵切换至自动，检查控制柜和电源。'],
  ['稳压设施故障', '维修稳压泵和气压罐，确保系统压力稳定。'],
  ['水泵接合器损坏或被埋压', '修复接合器并清理周边，设置明显标识。'],
  ['消防电源或备用电源失效', '检修主备电源，测试切换功能。'],
  ['声光报警器故障', '维修或更换声光报警器，测试报警效果。'],
  ['重点部位无防火标识', '设置禁烟、禁火、疏散等警示标识。'],
  ['消防器材被挪用', '追回并归位消防器材，落实责任人和检查记录。'],
  ['安全出口数量不足', '按规范增设安全出口，不得以锁闭方式替代管理。'],
  ['疏散门开启方向错误', '调整为向疏散方向开启，确保紧急情况下快速逃生。'],
  ['疏散走道宽度不足', '清理占道物品，恢复疏散走道净宽。'],
  ['安全出口灯具故障', '维修、更换或补装安全出口灯具，确保断电后正常点亮。'],
  ['缺少安全出口灯具', '按规范补装安全出口灯具，确保疏散出口清晰可见。'],
  ['疏散指示灯具故障', '维修或更换疏散指示灯具，并测试应急点亮功能。'],
  ['手报或消报故障', '维修或更换手报、消报按钮，测试报警信号和联动功能。'],
  ['防火卷帘不能正常工作', '维修防火卷帘并测试手动、自动和联动降落功能。'],
  ['强电间未做防火封堵', '对强电间、管道井等孔洞进行防火封堵，恢复防火分隔完整性。'],
  ['线缆杂乱', '整理电气线路，拆除私拉乱接，规范穿管敷设。'],
  ['消火栓柜门被堵塞', '清理消火栓箱门及周边障碍物，确保箱门可正常开启。'],
  ['消火栓缺少水枪头', '补齐消火栓水枪头，检查接口和箱内附件完好。'],
  ['消防水带连接头丢失', '补齐消防水带及连接头，规范盘放并定期检查接口。'],
  ['上月检查未整改', '对上次检查发现的问题限期完成整改，整改完成后由监督管理部门复查并留存记录。'],
  ['状态卡日期超出当月', '核对并更新检查状态卡，日期应与当月实际检查日期一致，严禁提前填写。'],
  ['消火栓缺少检查状态卡', '补齐消火栓检查状态卡，如实记录检查日期和检查结果。'],
  ['消火栓内堆放灭火器', '清理消火栓箱内违规存放的灭火器，确保箱门可正常开启、器材可取用。'],
  ['灭火器已收走未配置', '立即补配灭火器，确保配置数量满足要求并建立检查记录。'],
];
const TENANT_BUILTIN_LIBRARY = TENANT_PROBLEM_LIBRARY.map((x) => x.slice());
let TENANT_PROBLEM_PRESET = TENANT_PROBLEM_LIBRARY.map((x) => x[0]);
let TENANT_ADVICE_MAP = Object.fromEntries(TENANT_PROBLEM_LIBRARY);

// 用服务端保存的词库替换内置词库；没有保存过时服务端会返回内置版本。
function applyTenantLibrary(items) {
  if (!Array.isArray(items)) return false;
  const clean = [];
  const seen = new Set();
  for (const item of items) {
    const phrase = String(Array.isArray(item) ? item[0] : (item && item['短语']) || '').trim();
    const advice = String(Array.isArray(item) ? item[1] : (item && item['建议']) || '').trim();
    if (!phrase || !advice || seen.has(phrase)) continue;
    seen.add(phrase);
    clean.push([phrase, advice]);
  }
  // 空数组是合法的「清空词库」：必须照样更新全局库，否则界面还显示旧词库。
  // 只有传了内容却一条都解析不出来才算无效输入，保持原样。
  if (!clean.length && items.length) return false;
  TENANT_PROBLEM_LIBRARY = clean;
  TENANT_PROBLEM_PRESET = clean.map((x) => x[0]);
  TENANT_ADVICE_MAP = Object.fromEntries(clean);
  return true;
}
const TENANT_ADVICE_RULES = [
  // ===== 具体规则（priority 3）：同一句命中具体规则时，不再补同类泛建议 =====
  [/安全出口灯具|出口灯.*(故障|损坏|脱落|不亮)|缺少安全出口灯/, '维修、更换或补装安全出口灯具，确保断电后正常点亮。', 'exit-light', 3],
  [/疏散指示|指示灯具|应急照明|应急灯/, '维修或更换疏散指示、应急照明灯具，并测试应急点亮功能。', 'emergency-light', 3],
  [/手报|消报|手动报警|消火栓按钮|声光报警|消防广播/, '维修或更换手报、消报、声光报警等报警设备，测试报警信号和联动功能。', 'alarm', 3],
  [/防火卷帘/, '维修防火卷帘并测试手动、自动和联动降落功能。', 'rollup', 3],
  [/防火封堵|未封堵|孔洞|空洞/, '对强电间、管道井等孔洞进行防火封堵，恢复防火分隔完整性。', 'firestop', 3],
  [/线缆杂乱|线路杂乱|私拉乱接|未穿管/, '整理电气线路，拆除私拉乱接，规范穿管敷设。', 'electrical', 3],
  [/缺少水带|水带.*(丢失|缺失|损坏)|水带连接头/, '补齐消防水带及连接头，规范盘放并定期检查接口。', 'hydrant-hose', 3],
  [/水枪头|缺少水枪|卷盘水枪/, '补齐消火栓水枪头，检查接口和箱内附件完好。', 'hydrant-nozzle', 3],
  [/消火栓.*(堵塞|遮挡|柜门|箱门|堆放|存放|违规存放)/, '清理消火栓箱门及箱内违规存放物品，确保箱门可正常开启、器材可取用。', 'hydrant-obstruction', 3],
  [/消火栓.*(无水|压力不足)/, '检查管网阀门、水泵和供水，恢复正常压力并试水验证。', 'hydrant-water', 3],
  [/灭火器.*(过期|失压|压力不足|失效|收走|未配置)/, '立即更换、充装或补配灭火器，确保压力指针在绿区，并建立月度检查记录。', 'extinguisher', 3],
  [/已通知|负责人.*更换/, '跟踪灭火器更换或充装结果，完成后留存照片和检查记录。', 'followup', 3],
  [/状态卡.*(缺失|缺少|没有)|缺少.*状态卡/, '补齐消火栓检查状态卡，如实记录检查日期和检查结果。', 'record-card', 3],
  [/状态卡.*(日期|超出|提前)|检查卡.*日期/, '核对并更新检查状态卡，日期应与当月实际检查日期一致，严禁提前填写。', 'record-card', 3],
  [/未整改/, '对上次检查发现的问题限期完成整改，整改完成后由监督管理部门复查并留存记录。', 'rectification', 3],
  [/疏散通道.*(杂物|堆放|堵塞|占用)|楼梯.*(杂物|堆放)|疏散楼梯口/, '立即清理疏散通道和楼梯间，保持畅通并纳入日常巡查。', 'evacuation', 3],
  [/安全出口.*(锁闭|封堵)|锁闭.*安全出口/, '立即解除锁闭和封堵，确保营业期间安全出口畅通。', 'evacuation', 3],
  [/防火门|闭门器|顺序器|常闭防火门/, '维修闭门器、顺序器并保持常闭防火门关闭。', 'fire-door', 3],
  [/火灾探测器|探测器.*(故障|遮挡|拆除|误报)/, '维修或更换火灾探测器，清除遮挡并测试报警联动。', 'detector', 3],

  // ===== 通用规则（priority 1）：只在该句没有具体规则命中时使用 =====
  [/不会使用|培训|演练|员工|疏散路线/, '组织消防培训和实操演练，确保员工会报警、会灭火、会疏散。', 'training', 1],
  [/消防器材/, '追回并归位消防器材，落实责任人和检查记录。', 'equipment', 1],
  [/消防设施.*故障|故障.*消防设施|报修/, '登记故障并联系维保单位限期修复，修复前加强巡查。', 'facility-fault', 1],
  [/灭火器/, '立即检查灭火器配置、压力和有效期，缺失或失效的及时补足、充装或更换。', 'extinguisher', 1],
  [/疏散通道|安全出口|疏散楼梯|疏散走道|疏散门|疏散条件/, '立即清理、开启或修复疏散设施，保持通道和安全出口畅通。', 'evacuation', 1],
  [/应急照明|疏散指示/, '更换损坏灯具并测试应急点亮时间，确保断电后有效。', 'emergency-light', 1],
  [/消火栓/, '检查消火栓箱、水带、水枪和供水压力，确保随时可用。', 'hydrant', 1],
  [/防火门|闭门器|顺序器/, '维修闭门器、顺序器并保持常闭防火门关闭。', 'fire-door', 1],
  [/防火卷帘/, '清理卷帘下方障碍物并测试手动、自动和联动降落功能。', 'rollup', 1],
  [/探测器|报警按钮|消防广播|声光报警/, '维修或更换报警设备，清除遮挡并测试报警联动。', 'alarm', 1],
  [/电气|电线|插座|配电箱|大功率|线路/, '规范电气线路敷设，更换老化线路，核定用电负荷。', 'electrical', 1],
  [/电动自行车|锂电池|电池/, '禁止室内停放充电，设置符合要求的集中充电区域。', 'ebike', 1],
  [/燃气/, '检查燃气软管、阀门和灶具，发现泄漏立即关阀通风并报修。', 'gas', 1],
  [/油烟|厨房/, '清洗油烟管道和净化器，配齐厨房灭火器材。', 'kitchen', 1],
  [/违规住人|夹层住人/, '立即搬离住宿人员，恢复经营或仓储用途。', 'residence', 1],
  [/易燃易爆|危险品/, '清理违规存放物品，设置专用库房并控制存量。', 'flammable', 1],
  [/装修材料|阻燃|保温材料/, '更换符合阻燃要求的材料并留存检测证明。', 'material', 1],
  [/动火/, '停止违规动火，办理审批并落实监护和灭火措施。', 'hot-work', 1],
  [/消防设施.*停用|擅自停用/, '立即恢复消防设施，落实停用审批和替代防范措施。', 'facility-stop', 1],
  [/维保|台账|记录|制度|责任人|巡查/, '完善消防管理制度和记录，明确责任人并闭环整改。', 'records', 1],
  [/消防车通道|消防通道/, '清理占用车辆和物品，施划标线并设置禁停标识。', 'fire-lane', 1],
  [/防盗窗|广告牌|逃生窗/, '开设或恢复逃生口，移除遮挡物。', 'escape-window', 1],
  [/仓库|冷库|堆垛/, '控制堆垛高度和间距，完善防火分隔和电气防火措施。', 'warehouse', 1],
  [/水泵|水箱|水池|稳压|接合器|消防电源/, '检查消防水源、水泵、稳压设施和主备电源，恢复正常运行。', 'water-supply', 1],
  [/标志|标识/, '补齐或更换消防标识，确保清晰可见。', 'signs', 1],
];

const ADVICE_FALLBACK = '建议限期整改，整改完成后由监督管理部门复查，并留存整改前后照片。';

function looksLikeAutoAdvice(text) {
  const t = String(text || '').trim();
  if (!t) return false;
  if (t.includes('监督管理部门') || t.includes('建议限期整改')) return true;
  const lines = t.split('\n').map((x) => x.trim()).filter(Boolean);
  return lines.length > 0 && lines.every((x) => /^\d+\.\s/.test(x));
}

function cleanProblemText(text) {
  return String(text || '')
    .trim()
    .replace(/[、，,；;。.]{2,}/g, '；')
    .replace(/[、，,；;。.]$/g, '')
    .trim();
}
// ===== 长段隐患自动拆分 =====
// 目标：只在语义边界处分段，不改写原文；拆出的每一条都要能独立表达一个隐患。
// 保守策略：遇到“后厨走道疏散指示灯具、安全出口灯具故障不亮”这类共用谓语的并列，
// 不会把前半句拆成没有问题的裸名词。
const TENANT_HAZARD_STATE_WORDS = [
  '故障', '损坏', '缺失', '缺少', '丢失', '过期', '失压', '压力不足', '失效', '收走', '未配置',
  '不亮', '不能', '无法', '不动作', '不正常', '未整改', '未做', '未封堵', '未穿管', '私拉乱接',
  '乱接', '杂乱', '裸露', '老化', '发热', '超负荷', '违规', '住人', '停用', '挪用', '遮挡',
  '堵塞', '封堵', '锁闭', '上锁', '堆放', '占用', '积水', '积油', '泄漏', '未关闭', '未固定', '穿墙',
  '超长', '无熄火', '未清洗', '未明确', '未开展', '无人值班', '记录不全', '不全', '未设置',
  '不符合', '不足', '脱落', '松动', '被埋压', '不响', '声音不足', '误报', '被拆除', '无水', '不会使用', '不熟悉', '不掌握', '不懂得',
  '没有', '未保持', '未按', '未落实', '未建立', '未填', '未填写', '未记录',
  '超出', '提前', '超期', '不一致', '不达标', '不规范', '不完整', '不清晰', '不灵敏',
  '变形', '锈蚀', '腐蚀', '破损', '破裂', '破碎', '爆裂', '开裂', '掉落', '倾斜', '下沉', '结冰', '未年检',
  '未检测', '未维保', '未保养', '未验收',
];
const TENANT_HAZARD_NOUNS = [
  '灭火器', '消火栓', '消防栓', '消火栓箱', '消防栓箱', '水带', '水枪', '手报', '消报', '报警按钮', '疏散指示', '应急照明',
  '安全出口', '出口灯', '防火门', '防火卷帘', '探测器', '消防广播', '声光报警', '状态卡',
  '检查卡', '电线', '线路', '插座', '配电箱', '燃气', '油烟', '通道', '楼梯', '走道', '出口',
  '标志', '标识', '消防器材', '消防设施', '灭火毯', '消防水源', '水泵', '水箱', '稳压',
  '接合器', '消防电源', '仓库', '冷库', '堆垛', '电动车', '电池', '防盗窗', '广告牌', '逃生窗',
  '装修材料', '保温材料', '危险品', '易燃易爆', '动火', '孔洞', '线缆', '强电间', '管道井',
  '疏散门', '疏散条件',
];

// 楼层写法统一：一层→1F、二层→2F、地下一层→B1、地下室二层→B2。
function cnNumberToArabic(s) {
  if (/^\d+$/.test(s)) return parseInt(s, 10);
  const d = { 一: 1, 二: 2, 两: 2, 三: 3, 四: 4, 五: 5, 六: 6, 七: 7, 八: 8, 九: 9 };
  if (s === '十') return 10;
  if (s.startsWith('十')) return 10 + (d[s[1]] || 0);
  if (s.includes('十')) {
    const [a, b] = s.split('十');
    return (d[a] || 0) * 10 + (b ? (d[b] || 0) : 0);
  }
  return d[s] || 0;
}

function normalizeFloorText(text) {
  let t = String(text || '');
  // 地下室一层 / 地下一层 / 负一层 → B1
  t = t.replace(/(?:地下室|地下|负)\s*第?([一二三四五六七八九十\d]+)\s*层/g, (m, n) => {
    const v = cnNumberToArabic(n);
    return v ? `B${v}` : m;
  });
  // B1层 / b1 → B1
  t = t.replace(/\bB\s*(\d+)\s*层?/gi, (m, n) => `B${n}`);
  // 1F层 / 1f → 1F
  t = t.replace(/\b(\d+)\s*F\s*层?/gi, (m, n) => `${n}F`);
  // 地上二层 / 第2层 / 2层 / 二层 → 2F
  t = t.replace(/(?:地上)?\s*第?([一二三四五六七八九十\d]+)\s*层/g, (m, n) => {
    const v = cnNumberToArabic(n);
    return v ? `${v}F` : m;
  });
  // 一楼 / 二楼 / 三楼 … / 负一楼 → 1F / 2F / 3F / B1。
  // 注意：「X号楼」是楼栋编号不是楼层（排除「号楼」）；「两楼之间」是两栋楼的
  // 间距描述（数量词），也不是楼层。但「二楼与三楼之间」里的楼层仍要转，
  // 只有「两楼之间」这种整词才保留原样。
  t = t.replace(/(地下室|地下|负)?\s*第?([一二两三四五六七八九十\d]+)\s*楼(?!号)/g, (m, prefix, n, offset, whole) => {
    if (!prefix && n === '两' && /^\s*之间/.test(whole.slice(offset + m.length))) return m;
    const v = cnNumberToArabic(n);
    if (!v) return m;
    return prefix ? `B${v}` : `${v}F`;
  });
  t = t.replace(/首层/g, '1F');
  return t;
}

// 楼层/区域上下文：长段拆分后，后面只写“东门/北走道/中间位置”的条目要继承前面的楼层。
const TENANT_FLOOR_RE = /^(地下室|B\d+|第?\d+F)/i;
// 这些本身不归属某一层：管理/培训/台账/上月遗留/室外/全楼/本层等。
// 除这些之外，只要前面已经出现楼层，后续条目一律继承该楼层（含强电间、后厨、摊位名等）。
const TENANT_NO_FLOOR_CONTEXT_RE = /^(员工|培训|消防培训|演练|消防演练|未开展|未组织|制度|台账|维保|巡查|责任人|管理人|消防安全|消防档案|应急预案|值班记录|控制室值班|微型消防站|四个能力|三提示|上月|上次|之前|历史|遗留|室外|屋顶|屋面|外墙|院内|店外|楼外|整栋|全楼|公共区域|各层|本层|该层|消防车通道|室外消防通道|消防控制室|每日|防火巡查|消防设施.*(维保|台账|记录|制度|未报修|停用|擅自)|消防.*(管理制度|培训|演练|巡查记录|值班记录))/;

function addTenantFloorContext(item, state) {
  const t = normalizeFloorText(cleanProblemText(item));
  if (!t) return t;
  const fm = t.match(TENANT_FLOOR_RE);
  if (fm) {
    state.floor = fm[1];
    return t;
  }
  if (!state.floor) return t;
  if (TENANT_NO_FLOOR_CONTEXT_RE.test(t)) return t;
  if (t.startsWith(state.floor)) return t;
  return state.floor + t;
}

function hasAnyHazardWord(text, words) {
  return words.some((w) => text.includes(w));
}

const TENANT_PREDICATE_ONLY_RE = /^(未配置|未整改|未设置|未安装|未封堵|未穿管|未清洗|未固定|未关闭|未保持|未落实|未建立|未记录|未填写|没有|无|不能|无法|不亮|不响|不足|不符合|超出|损坏|故障|过期|失效|丢失|堵塞|遮挡|堆放|占用|锁闭|封堵|脱落|松动|老化|发热|超负荷|违规|停用|挪用|收走|积油|泄漏|穿墙|超长|已通知|已整改|已更换)/;

function isSelfContainedTenantProblem(text) {
  const t = cleanProblemText(text);
  if (!t) return false;
  // “未配置”“不能正常工作”这类只有谓语、没有设备/对象，不能独立成条；
  // 必须并回上一句，避免“灭火器过期已收走，未配置”被拆成两个残句。
  if (TENANT_PREDICATE_ONLY_RE.test(t) && !hasAnyHazardWord(t, TENANT_HAZARD_NOUNS)) {
    return false;
  }
  if (hasAnyHazardWord(t, TENANT_HAZARD_STATE_WORDS)) return true;
  // “消火栓内2具灭火器”这类没有显式谓语、但带数量的隐患，也可独立成条。
  return hasAnyHazardWord(t, TENANT_HAZARD_NOUNS)
    && /\d+\s*(具|个|台|处|张|只|瓶|件|套|组|块|根|条|米|m)/i.test(t);
}
/// 取一句末尾的“状态谓语”（如「…灭火器过期」里的「过期」）。
/// 只有最后一个隐患名词之后、长度不超过 8 字且含状态词时才算，
/// 避免把「东门缺少安全出口灯具」这种谓语在中间的句子误判。
function trailingHazardPredicate(text) {
  const t = cleanProblemText(text);
  if (!t) return null;
  let end = -1;
  let noun = '';
  for (const n of TENANT_HAZARD_NOUNS) {
    const i = t.lastIndexOf(n);
    if (i >= 0 && i + n.length > end) {
      end = i + n.length;
      noun = n;
    }
  }
  if (end < 0) return null;
  const tail = t.slice(end).trim();
  if (!tail || tail.length > 8) return null;
  if (!TENANT_HAZARD_STATE_WORDS.some((w) => tail.includes(w))) return null;
  return { noun, tail };
}

function splitTenantProblemInput(text, sharedFloorState) {
  const raw = String(text || '').trim();
  if (!raw) return [];
  const strong = raw.split(/[\n\r；;。|]+/).map((s) => s.trim()).filter(Boolean);
  const out = [];
  const segments = [];
  for (const seg of strong) {
    const segStart = out.length;
    const parts = [];
    const delims = [];
    let last = 0;
    const re = /([、，,])/g;
    let m;
    while ((m = re.exec(seg))) {
      parts.push(seg.slice(last, m.index).trim());
      delims.push(m[1]);
      last = re.lastIndex;
    }
    parts.push(seg.slice(last).trim());

    let i = 0;
    while (i < parts.length) {
      if (!parts[i]) { i += 1; continue; }
      if (isSelfContainedTenantProblem(parts[i])) {
        out.push(parts[i]);
        i += 1;
        continue;
      }
      // 裸名词/片段：向后合并，直到遇到能独立成条的隐患。
      let j = i;
      let frag = parts[j];
      while (j + 1 < parts.length && !isSelfContainedTenantProblem(parts[j + 1])) {
        frag += delims[j] + parts[j + 1];
        j += 1;
      }
      if (j + 1 < parts.length) {
        frag += delims[j] + parts[j + 1];
        j += 1;
      } else if (out.length > segStart) {
        // 段尾片段通常是在补充上一条，合并回去最安全。
        out[out.length - 1] += (i > 0 ? delims[i - 1] : '、') + frag;
        i = j + 1;
        continue;
      }
      out.push(frag);
      i = j + 1;
    }
    segments.push({ start: segStart, end: out.length });
  }
  // 并列项共享末尾谓语：如「A 2具灭火器、B 1具灭火器、C 1具灭火器过期」，
  // 前面几项只有设备数量、没有状态词，默认会被当成独立条，读起来看不出隐患。
  // 这里把末尾的状态短语回填到同段前面缺谓语的同类项上。
  for (const seg of segments) {
    if (seg.end - seg.start < 2) continue;
    const pred = trailingHazardPredicate(out[seg.end - 1]);
    if (!pred) continue;
    for (let k = seg.start; k < seg.end - 1; k += 1) {
      const item = out[k];
      if (hasAnyHazardWord(item, TENANT_HAZARD_STATE_WORDS)) continue;
      if (!item.includes(pred.noun)) continue;
      if (item.includes(pred.tail)) continue;
      out[k] = item + pred.tail;
    }
  }
  const seen = new Set();
  const result = [];
  const floorState = sharedFloorState || { floor: '' };
  for (const item of out) {
    const clean = cleanProblemText(item);
    if (!clean) continue;
    const contextual = addTenantFloorContext(clean, floorState);
    if (seen.has(contextual)) continue;
    seen.add(contextual);
    result.push(contextual);
  }
  return result;
}

function tenantProblemPreviewHtml(value) {
  const items = splitTenantProblemInput(value);
  if (!items.length) return '';
  // 和台账新增保持同一种预览：每条隐患都显示具体内容，不只报数量。
  const note = items.length > 1
    ? '（已自动拆分）'
    : (items[0] !== cleanProblemText(value) ? '（已清理首尾符号）' : '');
  return `<div class="ledger-preview" style="margin:4px 0 0">
    <div class="ledger-preview-head">将添加 ${items.length} 条隐患${note}</div>
    <div class="ledger-preview-list">${items.map((p, i) => `<div class="ledger-preview-item">
      <span class="lpi-index">${i + 1}</span>
      <div class="lpi-main"><div class="lpi-desc">${esc(p)}</div></div>
    </div>`).join('')}</div>
  </div>`;
}

function splitIssueClauses(text) {
  return String(text || '')
    .split(/[、，。；;,]/)
    .map((x) => cleanProblemText(x))
    .filter(Boolean);
}

function tenantRuleMatches(clause) {
  const hits = [];
  const seenGroups = new Set();
  for (const [re, advice, group, priority] of TENANT_ADVICE_RULES) {
    if (!re.test(clause)) continue;
    if (seenGroups.has(group)) continue;
    seenGroups.add(group);
    hits.push({ pattern: re.source, advice, group, priority });
  }
  if (!hits.length) return [];
  const specific = hits.filter((h) => h.priority >= 3);
  // 一句里有具体问题就不再补同类泛建议，避免一条话刷出多条相似内容
  return specific.length ? specific : hits;
}

function adviceForClause(clause) {
  return tenantRuleMatches(clause).map((h) => h.advice);
}

const TENANT_GROUP_LABELS = {
  'exit-light': '安全出口灯具',
  'emergency-light': '疏散/应急照明',
  'alarm': '报警设备',
  'rollup': '防火卷帘',
  'firestop': '防火封堵',
  'electrical': '电气线路',
  'hydrant-hose': '水带/连接头',
  'hydrant-nozzle': '水枪头',
  'hydrant-obstruction': '消火栓箱/遮挡',
  'hydrant-water': '消火栓供水',
  'extinguisher': '灭火器',
  'followup': '整改跟踪',
  'record-card': '检查状态卡',
  'rectification': '上月未整改',
  'evacuation': '疏散通道/出口',
  'fire-door': '防火门',
  'detector': '火灾探测器',
  'training': '培训演练',
  'equipment': '消防器材',
  'facility-fault': '设施故障',
  'hydrant': '消火栓',
  'ebike': '电动自行车',
  'gas': '燃气',
  'kitchen': '厨房油烟',
  'residence': '违规住人',
  'flammable': '易燃易爆',
  'material': '装修材料',
  'hot-work': '动火作业',
  'facility-stop': '设施停用',
  'records': '制度台账',
  'fire-lane': '消防车通道',
  'escape-window': '防盗窗/逃生窗',
  'warehouse': '仓库冷库',
  'water-supply': '消防水源',
  'signs': '消防标识',
};

function tenantAdviceFor(problems) {
  const out = [];
  const push = (advice) => {
    if (advice && !out.includes(advice)) out.push(advice);
  };
  let matched = false;
  for (const raw of problems || []) {
    const p = cleanProblemText(raw);
    if (!p) continue;
    const exact = TENANT_ADVICE_MAP[p];
    if (exact) {
      matched = true;
      push(exact);
      continue;
    }
    const clauses = splitIssueClauses(p);
    let lastHit = -1;
    for (let ci = 0; ci < clauses.length; ci += 1) {
      let hits = tenantRuleMatches(clauses[ci]);
      // “灭火器过期已收走，未配置”“消火栓内缺少水带，压力不足”这类后半句
      // 单独看没有主语；回并到最近一个命中的句子再匹配，避免丢语义。
      if (!hits.length && lastHit >= 0 && ci > lastHit) {
        hits = tenantRuleMatches(clauses.slice(lastHit, ci + 1).join('，'));
      }
      if (!hits.length) continue;
      lastHit = ci;
      for (const hit of hits) {
        push(hit.advice);
        matched = true;
      }
    }

  }
  // 有问题项但确实没匹配到规则时才给通用兜底；
  // 完全没有问题项时返回空，避免“未填写问题”的异常户凭空出现整改建议。
  const hadProblemText = (problems || []).some((x) => cleanProblemText(x));
  if (hadProblemText && !matched) push(ADVICE_FALLBACK);
  return out.length ? out.map((a, i) => `${i + 1}. ${a}`).join('\n') : '';
}

function isImageFile(file) {
  const name = String((file && file.name) || '');
  const type = String((file && file.type) || '');
  return /\.(jpe?g|png|bmp)$/i.test(name) || /^image\/(jpeg|png|bmp)$/i.test(type);
}

// 照片旋转/上传后递增，强制刷新缩略图；平时保持不变，避免普通重绘反复下载图片。
let _photoCacheVersion = Date.now();
function photoThumbSrc(url) {
  return `${url}${url.includes('?') ? '&' : '?'}v=${_photoCacheVersion}`;
}

function fileToBase64(file) {
  return new Promise((resolve, reject) => {
    const rd = new FileReader();
    rd.onload = () => resolve(String(rd.result || '').split(',')[1] || '');
    rd.onerror = () => reject(rd.error || new Error('读取图片失败'));
    rd.readAsDataURL(file);
  });
}

/**
 * 逐张上传/粘贴照片：每张一个请求，实时进度条 + 新增/重复跳过/失败数量统计。
 * @param {string} prefix 标题前缀（如「粘贴照片到「老食堂」」）
 * @param {Array} items 浏览器 File 对象，或 { name, stagedBatch, stagedId }（后端剪贴板暂存项）
 * @param {string} endpoint 上传接口路径
 * @param {Function} buildBody (extra) => body（把 {name,data} 或 {staged_batch,...} 展开进固定参数）
 * @param {object} [opts] { actionLabel, extraFailed, nonImageSkip, onBatchCleanup }
 */
async function uploadPhotosWithProgress(prefix, items, endpoint, buildBody, opts) {
  const o = opts || {};
  const actionLabel = o.actionLabel || '上传';
  const all = Array.from(items || []);
  const tasks = [];
  let skippedUnsupported = Number(o.nonImageSkip) || 0;
  for (const item of all) {
    if (!item) continue;
    if (item.stagedBatch && item.stagedId) {
      tasks.push({ kind: 'staged', label: item.name || '剪贴板照片', batch: item.stagedBatch, id: item.stagedId });
    } else if (isImageFile(item)) {
      tasks.push({ kind: 'file', label: item.name || 'photo.jpg', file: item });
    } else if (item.name && isImageFile({ name: item.name })) {
      tasks.push({ kind: 'file', label: item.name, file: item.file || item });
    } else {
      skippedUnsupported += 1;
    }
  }
  const parseFailure = (item, fallbackName) => {
    if (item && typeof item === 'object') {
      return {
        name: String(item.name || fallbackName || '照片'),
        reason: String(item.error || item.reason || '上传失败'),
      };
    }
    const text = String(item == null ? '' : item);
    const sep = text.indexOf('：');
    if (sep > 0) return { name: text.slice(0, sep), reason: text.slice(sep + 1) || '上传失败' };
    const sep2 = text.indexOf(': ');
    if (sep2 > 0) return { name: text.slice(0, sep2), reason: text.slice(sep2 + 2) || '上传失败' };
    return { name: fallbackName || text || '照片', reason: text || '上传失败' };
  };

  const failedList = [];
  (Array.isArray(o.extraFailed) ? o.extraFailed : []).forEach((x) => failedList.push(parseFailure(x, '照片')));
  const duplicateDetails = [];
  const names = [];
  const total = tasks.length + (Array.isArray(o.extraFailed) ? o.extraFailed.length : 0);
  let saved = 0;
  let duplicates = 0;
  let processed = 0;
  let cancelled = false;

  const progressPhase = () => `已处理 ${processed}/${total} 张 · 新增 ${saved} 张 · 重复跳过 ${duplicates} 张 · 失败 ${failedList.length} 张`;
  const progressPct = () => (total > 0 ? Math.round(processed / total * 100) : 100);
  const op = beginOperation(`${prefix}：0 / ${total} 张`);
  op.set(progressPhase(), 0);
  if (typeof op.onCancel === 'function') op.onCancel(() => {}); // 标记取消请求，循环顶部统一检查

  for (let i = 0; i < tasks.length; i++) {
    if (typeof op.isCancelRequested === 'function' && op.isCancelRequested()) {
      cancelled = true;
      break;
    }
    const t = tasks[i];
    op.setTitle(`${prefix}：${i + 1} / ${total} 张`);
    op.set(`正在处理第 ${i + 1} 张：${t.label}`, progressPct());
    let r;
    try {
      if (t.kind === 'staged') {
        r = await api(endpoint, buildBody({
          staged_batch: t.batch, staged_id: t.id, staged_name: t.label,
        }));
      } else {
        const data = await fileToBase64(t.file);
        r = await api(endpoint, buildBody({ files: [{ name: t.label, data }] }));
      }
    } catch (err) {
      r = { ok: false, error: err && err.message ? err.message : String(err) };
    }
    // 若后端返回整请求失败但带 batch 尚未清（理论上 run_photo_upload 恒返回 ok），清理由结尾兜底做。
    processed += 1;
    if (r && r.ok && r.data) {
      const d = r.data;
      const batchNames = Array.isArray(d.names) ? d.names : [];
      const savedNow = Number(d.saved) || batchNames.length || 0;
      const dupNow = Number(d.duplicates) || 0;
      const rawFailed = Array.isArray(d.failed) ? d.failed : [];
      names.push(...batchNames);
      saved += savedNow;
      duplicates += dupNow;
      const itemFailed = rawFailed.map((x) => parseFailure(x, t.label));
      itemFailed.forEach((x) => failedList.push(x));
      op.setTitle(`${prefix}：${processed} / ${total} 张`);
      op.set(progressPhase(), progressPct());
      if (dupNow > 0) {
        const dupExisting = Array.isArray(d.duplicate_names) && d.duplicate_names.length ? d.duplicate_names[0] : '';
        const dupLine = dupExisting && dupExisting !== t.label
          ? `↷ 重复跳过：${t.label}（与已有「${dupExisting}」内容相同）`
          : `↷ 重复跳过：${t.label}（已有相同内容的照片）`;
        duplicateDetails.push(dupLine);
        op.set(undefined, undefined, dupLine);
      }
      if (savedNow > 0) {
        op.set(undefined, undefined, `✓ 已加入：${batchNames[0] || t.label}`);
      }
      if (itemFailed.length) {
        itemFailed.forEach((x) => op.set(undefined, undefined, `✗ ${x.name}：${x.reason}`));
      } else if (savedNow === 0 && dupNow === 0) {
        const reason = '后端未写入该照片';
        failedList.push({ name: t.label, reason });
        op.set(progressPhase(), progressPct());
        op.set(undefined, undefined, `✗ ${t.label}：${reason}`);
      }
    } else {
      const reason = (r && r.error) ? String(r.error) : '上传失败';
      failedList.push({ name: t.label, reason });
      op.setTitle(`${prefix}：${processed} / ${total} 张`);
      op.set(progressPhase(), progressPct());
      op.set(undefined, undefined, `✗ ${t.label}：${reason}`);
    }
  }

  if (typeof o.onBatchCleanup === 'function') {
    try { await o.onBatchCleanup(); } catch (_) { /* 临时目录清理失败不影响上传结果 */ }
  }

  const failedCount = failedList.length;
  const parts = [`新增 ${saved} 张`];
  if (duplicates > 0) parts.push(`重复跳过 ${duplicates} 张`);
  if (failedCount > 0) parts.push(`失败 ${failedCount} 张`);
  if (cancelled) parts.push('已取消剩余');
  const summaryTitle = `${actionLabel}结果：${parts.join('，')}`;
  const summaryLines = [
    total > 0 ? `共 ${total} 张待处理：已处理 ${processed} 张` : '剪贴板中没有可上传的照片文件',
    `新增加入 ${saved} 张，重复跳过 ${duplicates} 张，失败 ${failedCount} 张`,
  ];
  if (duplicates > 0) summaryLines.push('—— 重复跳过的照片 ——', ...duplicateDetails);
  if (failedCount > 0) summaryLines.push('—— 失败明细与原因 ——', ...failedList.map((x) => `✗ ${x.name}：${x.reason}`));
  if (cancelled) summaryLines.push(`已手动取消：剩余 ${Math.max(0, total - processed)} 张未继续处理（已加入的照片保留）`);
  if (skippedUnsupported > 0) summaryLines.push(`· 另有 ${skippedUnsupported} 个非图片文件已跳过（支持 JPG/PNG/BMP）`);

  // 保留过程中逐张记录的 ✓ 已加入 / ↷ 重复跳过 / ✗ 失败明细不覆盖，在末尾追加汇总统计，
  // 让用户既能看清每一张照片去了哪，又能一眼看到新增/重复/失败总数。
  op.setTitle(summaryTitle);
  op.set('处理结束（明细与统计见下方）', 100);
  summaryLines.forEach((line, idx) => {
    if (line.startsWith('——')) return;
    // 前两条是汇总统计，放到末尾统一展示；其余分组标题在逐张明细里已按顺序体现，无需重复罗列
    if (idx === 1) op.set(undefined, undefined, `—— 汇总：新增加入 ${saved} 张，重复跳过 ${duplicates} 张，失败 ${failedCount} 张 ——`);
    else if (idx >= 2 && (line.startsWith('已手动取消') || line.startsWith('· 另有'))) op.set(undefined, undefined, line);
  });
  const needManual = failedCount > 0 || duplicates > 0 || cancelled || skippedUnsupported > 0 || saved === 0;
  if (needManual) {
    const hint = failedCount > 0
      ? `处理结束：新增 ${saved} 张，重复跳过 ${duplicates} 张，失败 ${failedCount} 张（请核对失败原因）`
      : (duplicates > 0 ? `处理结束：其中 ${duplicates} 张因已存在相同照片而跳过` : '处理结束（点「知道了」关闭）');
    op.finishManual(summaryTitle, hint);
  } else {
    await new Promise(res => setTimeout(res, 900));
    op.done();
  }

  if (failedCount > 0 || duplicates > 0 || cancelled || skippedUnsupported > 0) {
    toast(summaryTitle, failedCount > 0, { duration: failedCount > 0 ? 8000 : 6000 });
  } else {
    toast(`${actionLabel}成功：新增 ${saved} 张照片`);
  }
  return {
    saved,
    duplicates,
    failed: failedList.map((x) => `${x.name}：${x.reason}`),
    failedDetails: failedList,
    names,
    cancelled,
    skippedUnsupported,
  };
}

const PHOTO_PASTE_HINT = '复制照片文件或截图后，点「粘贴照片」直接加入（也可按 Ctrl+V）；已粘贴过的重复照片会自动跳过';

// 防连点重入：正在读取剪贴板/上传时再次点击粘贴只提示不并发。
let _clipboardPasteRunning = false;
let _tenantEditorPhotoRefresh = null;
let _fireEditorPhotoRefresh = null;

/**
 * 一键从系统剪贴板粘贴照片：点一次按钮即读取剪贴板（支持多选文件、截图），
 * 自动去重跳过已存在照片，逐张显示进度与成功/重复/失败统计。
 * @param {{prefix:string, endpoint:string, buildBody:Function, onSaved?:Function}} cfg
 */
async function pastePhotosFromSystemClipboard(cfg) {
  if (_clipboardPasteRunning) {
    toast('正在粘贴照片，请稍候…');
    return null;
  }
  _clipboardPasteRunning = true;
  let batchId = '';
  let keepClipboardBatch = false;
  try {
    const allowVideo = !!cfg.allowVideo;
    const prep = await api('/api/clipboard/prepare', allowVideo ? { allow_video: true } : {});
    if (!prep || !prep.ok) {
      toast((prep && prep.error) ? prep.error : '读取剪贴板失败，请稍后再试', true);
      return null;
    }
    const d = prep.data || {};
    batchId = String(d.batch_id || '');
    const stagedItems = Array.isArray(d.items) ? d.items : [];
    const clipVideos = allowVideo && Array.isArray(d.videos) ? d.videos : [];
    const nonImg = Number(d.non_image_count) || 0;
    const preFailed = Array.isArray(d.pre_failed) ? d.pre_failed : [];
    if (!stagedItems.length && !clipVideos.length && !preFailed.length) {
      toast(nonImg > 0
        ? (allowVideo
            ? `剪贴板里没有可粘贴的照片或视频（已跳过 ${nonImg} 个其他文件）。请复制 JPG/PNG/BMP 图片或 MP4/MOV 视频`
            : `剪贴板里没有照片（已跳过 ${nonImg} 个非图片文件）。请先复制 JPG/PNG/BMP 图片文件或截图`)
        : (allowVideo ? '剪贴板里没有照片或视频，请先复制照片/视频文件或截图' : '剪贴板里没有照片，请先复制照片文件或截图后再点「粘贴照片」'), true);
      if (batchId) { try { await api('/api/clipboard/cleanup', { batch_id: batchId }); } catch (_) {} batchId = ''; }
      return { saved: 0, duplicates: 0, failed: [], names: [], empty: true };
    }

    // 每日巡检混合粘贴：若识别到视频，先凭 token 让后端流式直接入库视频，再接着走下方原图片上传流程。
    let clipVideoOut = null;
    if (clipVideos.length && typeof window.uploadDailyClipVideos === 'function') {
      const fb = (typeof cfg.buildBody === 'function' ? cfg.buildBody({}) : {}) || {};
      clipVideoOut = await window.uploadDailyClipVideos(
        clipVideos.map((v) => ({ name: v.name, size: v.size, srcToken: v.token })),
        fb.project || S.project, fb.date || ''
      );
      if (!stagedItems.length) {
        if (batchId) { try { await api('/api/clipboard/cleanup', { batch_id: batchId }); } catch (_) {} batchId = ''; }
        const seenV = new Set();
        const mergedFailedV = [].concat(clipVideoOut.failed || [], preFailed).map((x) => formatUploadFailText(x)).filter((s) => {
          if (!s || seenV.has(s)) return false;
          seenV.add(s);
          return true;
        });
        const mergedOnlyV = Object.assign({ duplicates: 0, failed: [] }, clipVideoOut, {
          saved: 0, saved_items: [], names: [], photos: [],
          videoSaved: Number(clipVideoOut.videoSaved != null ? clipVideoOut.videoSaved : clipVideoOut.saved) || 0,
          videoSavedItems: Array.isArray(clipVideoOut.videoSavedItems) ? clipVideoOut.videoSavedItems : [],
          duplicates: Number(clipVideoOut.duplicates) || 0,
          nonImageSkipped: nonImg,
          skippedUnsupported: nonImg,
        });
        mergedOnlyV.failed = mergedFailedV;
        mergedOnlyV.failed_count_total = mergedFailedV.length;
        if (cfg.onSaved) cfg.onSaved(mergedOnlyV);
        return mergedOnlyV;
      }
    }
    const items = stagedItems.map((it) => ({ name: it.name, stagedBatch: batchId, stagedId: it.id }));
    const r = await uploadPhotosWithProgress(
      cfg.prefix,
      items,
      cfg.endpoint,
      cfg.buildBody,
      {
        actionLabel: '粘贴',
        extraFailed: preFailed,
        nonImageSkip: nonImg,
        onBatchCleanup: async (info) => {
          if (!batchId) return;
          // add-staged 未成功的剪贴板暂存文件尚未拷入批次目录，整批 cleanup 会把它们一并删掉；
          // 成功项后端已逐个删除，因此只有失败暂存或明确需保留时跳过整批清理。
          const failedIds = info && Array.isArray(info.failedStagedIds) ? info.failedStagedIds : [];
          if ((info && info.keepClipboardBatch) || failedIds.length > 0) { keepClipboardBatch = true; return; }
          if (batchId) await api('/api/clipboard/cleanup', { batch_id: batchId });
          batchId = '';
        },
      },
    );
    // cleanup 已在 onBatchCleanup 按结果处理（失败暂存保留时 batchId 保持非空由 keepClipboardBatch 保护）
    let rMerged = r;
    if (clipVideoOut && r) {
      const seenM = new Set();
      const mFailed = [].concat(r.failed || [], clipVideoOut.failed || []).map((x) => formatUploadFailText(x)).filter((s) => {
        if (!s || seenM.has(s)) return false;
        seenM.add(s);
        return true;
      });
      rMerged = Object.assign({}, r, {
        videoSaved: Number(clipVideoOut.videoSaved != null ? clipVideoOut.videoSaved : clipVideoOut.saved) || 0,
        videoSavedItems: Array.isArray(clipVideoOut.videoSavedItems) ? clipVideoOut.videoSavedItems : [],
        duplicates: (Number(r.duplicates) || 0) + (Number(clipVideoOut.duplicates) || 0),
        failed: mFailed,
        failed_count_total: mFailed.length,
        cancelled: !!(r.cancelled || clipVideoOut.cancelled),
      });
    }
    if (cfg.onSaved) cfg.onSaved(rMerged);
    return rMerged;
  } catch (err) {
    toast(err && err.message ? err.message : '粘贴照片失败', true);
    return null;
  } finally {
    _clipboardPasteRunning = false;
    if (batchId && !keepClipboardBatch) {
      try { await api('/api/clipboard/cleanup', { batch_id: batchId }); } catch (_) {}
    }
  }
}

// 当前页面/弹窗里唯一确定的照片落点：Ctrl+V 时直接把剪贴板照片加到这里
// （消防录入=当前楼栋，承租编辑=当前弹窗里的单位）。列表页落点不唯一不注册。
let photoPasteFallback = null;
let _activeDraftFlush = null;

function setPhotoPasteFallback(target, handler, isActive) {
  photoPasteFallback = target && handler ? { target, handler, isActive } : null;
}

function clearPhotoPasteFallback() {
  photoPasteFallback = null;
}

// ---- 未保存内容草稿（本机 localStorage，不写业务数据、不进同步）----
// 输入后自动暂存；切月份/切楼栋/意外关闭都能回来恢复，避免白填一场。
const DRAFT_PREFIX = 'wb_draft_v1_';
function saveDraftJson(key, data) {
  try {
    localStorage.setItem(key, JSON.stringify({ t: Date.now(), data }));
  } catch (_) { /* 本地存储满/被禁用时静默放弃，不影响正常录入 */ }
}
function readDraftJson(key) {
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return null;
    const o = JSON.parse(raw);
    if (!o || typeof o !== 'object' || !o.data) return null;
    // 超过 14 天的草稿不再提示，避免很久以后突然恢复一份过期内容。
    if (!o.t || Date.now() - o.t > 14 * 24 * 3600 * 1000) {
      localStorage.removeItem(key);
      return null;
    }
    return o;
  } catch (_) { return null; }
}
function clearDraftKey(key) {
  try { localStorage.removeItem(key); } catch (_) { /* 忽略 */ }
}

// ---- 上传结果汇总提示与「撤销本次照片」共享工具（实测/承租/每日三页共用同一口径）----
function formatUploadFailText(x) {
  if (x && typeof x === 'object') {
    const nm = String(x.name || '文件');
    const rs = String(x.reason || x.error || '未成功');
    return rs.indexOf(nm + '：') === 0 ? rs : `${nm}：${rs}`;
  }
  return String(x == null ? '' : x).trim();
}

// 撤销项严格只取照片 saved_items（含 name/hash）；saved_items 为空才回退 names，hash 留空。
function photoUndoItemsFromResult(r) {
  if (!r) return [];
  if (Array.isArray(r.saved_items) && r.saved_items.length) {
    return r.saved_items.map((it) => {
      if (it && typeof it === 'object') return { name: String(it.name || ''), hash: it.hash ? String(it.hash) : '' };
      return { name: String(it || ''), hash: '' };
    }).filter((it) => !!it.name);
  }
  const names = Array.isArray(r.names) && r.names.length ? r.names : (Array.isArray(r.photos) ? r.photos : []);
  return names.map((n) => ({ name: String((n && n.name) || n || ''), hash: '' })).filter((it) => !!it.name);
}

// 逐张带 expect_hash 删除并核对返回值，统计 undone；绝不谎报成功，也不误删同名新图。
async function runUndoPhotosWithHash(items, endpoint, makeBaseBody, isDaily, onAfterUndo) {
  const list = (Array.isArray(items) ? items : []).filter((it) => it && it.name);
  if (!list.length) return;
  let undone = 0;
  for (const it of list) {
    try {
      const body = Object.assign({}, makeBaseBody(it), { filename: it.name, expect_hash: it.hash || '' });
      const res = await api(endpoint, body);
      const ok = isDaily
        ? !!(res && res.ok !== false && ((res.data && Number(res.data.deleted || 0) > 0 && !(res.data.failed || []).length) || (res.deleted !== undefined && Number(res.deleted) > 0)))
        : !!(res && res.ok !== false && (res.deleted === undefined || Number(res.deleted) > 0));
      if (ok) undone += 1;
    } catch (_) { /* 单张异常继续处理其余，最后如实汇报数量 */ }
  }
  if (onAfterUndo) { try { await onAfterUndo(undone); } catch (_) {} }
  const notDel = list.length - undone;
  if (notDel <= 0) toast(`已撤销本次上传的 ${undone} 张照片`, false, { duration: 5000 });
  else toast(`已撤销 ${undone} 张，${notDel} 张因内容已修改或被占用未删除`, true, { duration: 6500 });
}

function showUploadFailReasonsDialog(failList) {
  const lines = (failList || []).map((s) => '· ' + s);
  const pr = askConfirm(lines.length ? lines.join('\n') : '暂无明细', { title: '未成功与跳过原因明细', okText: '知道了' });
  // askConfirm 独立于 #modalMask（.confirm-mask），不会顶掉承租/实测编辑弹窗；只留一个「知道了」按钮。
  try {
    const masks = document.querySelectorAll('.confirm-mask');
    const m = masks[masks.length - 1];
    if (m && m.querySelector) {
      const noBtn = m.querySelector('[data-no]');
      if (noBtn && noBtn.style) noBtn.style.display = 'none';
    }
  } catch (_) {}
  return pr;
}

// 只要本次有任何处理发生就弹一条清晰汇总 toast（绝不因 skippedUnsupported/failed 非零而吞掉），
// 列出前 3 条具体文件名与原因 + 「查看原因」看全部；有成功照片即可撤销（不动视频）。
function notifyUploadResultSummary(r, undoSpec) {
  if (!r) return;
  const photoSavedN = Number(r.saved) || 0;
  const videoSavedN = Number(r.videoSaved) || 0;
  const dupCount = Number(r.duplicates) || 0;
  const failList = (Array.isArray(r.failed) ? r.failed : []).map(formatUploadFailText).filter(Boolean);
  const failCount = Math.max(failList.length, Number(r.failed_count_total) || 0);
  const nonImgSkip = Number(r.nonImageSkipped) || 0;
  if (photoSavedN + videoSavedN + dupCount + failCount + nonImgSkip === 0 && !r.cancelled) return;

  const addParts = [];
  if (photoSavedN > 0) addParts.push(`${photoSavedN} 张照片`);
  if (videoSavedN > 0) addParts.push(`${videoSavedN} 个视频`);
  let headline = addParts.length ? `已加入 ${addParts.join('、')}` : '本次未新增照片或视频';
  const notes = [];
  if (dupCount > 0) notes.push(`重复跳过 ${dupCount} 个`);
  if (failCount > 0) notes.push(`未成功或已跳过 ${failCount} 个`);
  if (nonImgSkip > 0) notes.push(`另跳过 ${nonImgSkip} 个不支持文件`);
  if (r.cancelled) notes.push('已取消剩余，已传部分保留');
  if (notes.length) headline += `（${notes.join('，')}）`;
  let text = headline;
  if (failList.length) {
    const preview = failList.slice(0, 3).map((s) => (s.length > 46 ? s.slice(0, 46) + '…' : s));
    text += '；原因：' + preview.join('；') + (failCount > preview.length ? ' 等（点「查看原因」看全部）' : '');
  }

  const addedItems = photoUndoItemsFromResult(r);
  const canUndo = !!(undoSpec && photoSavedN > 0 && addedItems.length > 0);
  const actions = [];
  if (canUndo) {
    actions.push({
      label: videoSavedN > 0 ? '撤销照片（不动视频）' : '撤销',
      primary: true,
      onClick: () => runUndoPhotosWithHash(addedItems, undoSpec.endpoint, undoSpec.makeBaseBody, !!undoSpec.isDaily, undoSpec.onAfterUndo),
    });
  }
  if (failList.length || failCount > 0) {
    actions.push({ label: '查看原因', onClick: () => showUploadFailReasonsDialog(failList) });
  }
  const opts = { duration: failCount > 0 ? 12000 : 6500 };
  if (actions.length) opts.actions = actions;
  toast(text, photoSavedN + videoSavedN === 0 && failCount > 0, opts);
}

// 全局拖拽上传总闸门与落点状态机：统一集中在文件后部「全局拖拽上传状态机」区块注册实现。
// 所有 dragenter/dragover/drop 一律 preventDefault，绝不漏给浏览器默认打开文件/导航行为。

// 下载链接的提示。内嵌窗口没有浏览器的下载栏，点完文件会静默存到
// 程序目录下的 downloads 文件夹，不提示的话用户会以为没反应、反复点。
document.addEventListener('click', (e) => {
  const a = e.target.closest('a[download]');
  if (!a) return;
  const name = a.getAttribute('download') || '';
  toast('正在保存到程序目录的 downloads 文件夹' + (name ? '：' + name : ''));
}, true);

// Ctrl+V 直接粘贴到当前唯一落点（等价于点「粘贴照片」按钮，不需要先点按钮）。
// 只拦截剪贴板里确实带文件/图片的情况；粘贴纯文字到输入框一律放行不打扰。
document.addEventListener('paste', (e) => {
  // A16：确认框开着一律不粘照片到背景页；普通模态弹窗开着时只允许该弹窗自己注册的落点（如承租编辑本户）粘照片。
  const confirms = document.querySelectorAll('.confirm-mask');
  if (confirms.length) return;
  const dlPickMask = document.getElementById('dailyLinkMask');
  if (dlPickMask && !dlPickMask.classList.contains('hidden')) return;
  if (document.getElementById('photoLightboxMask')) return;
  const dt = e.clipboardData;
  const t = e.target;
  const isTextTarget = !!(t && (t.tagName === 'TEXTAREA' || t.isContentEditable
    || (t.tagName === 'INPUT' && !['file', 'checkbox', 'radio', 'button', 'date', 'number'].includes(String(t.type || '').toLowerCase()))));
  const textContent = dt ? String(dt.getData('text/plain') || '') : '';
  // 文本输入焦点且剪贴板含文本：放行原生文字粘贴，绝不吞字去传照片。
  if (isTextTarget && textContent.trim()) return;
  const mask = document.getElementById('modalMask');
  const modalOpen = !!(mask && !mask.classList.contains('hidden'));
  const fb = photoPasteFallback;
  if (!fb || (fb.isActive && !fb.isActive())) return;
  const fbKind = (fb && fb.target && fb.target.kind);
  if (modalOpen && fbKind !== 'tenant') return;
  if (fbKind === 'tenant') {
    // 防穿透：当前可见 #modalBox 里装的必须就是这个承租编辑器实例，且上方没有任务中心/进度浮层遮挡。
    const box = document.getElementById('modalBox');
    const rootEl = box && box.querySelector ? box.querySelector('#teEditorRoot') : null;
    if (!box || !rootEl || (box.contains && !box.contains(rootEl))) return;
    if (fb.target.editorInstance != null) {
      const instAttr = rootEl.getAttribute ? rootEl.getAttribute('data-editor-instance') : (rootEl.dataset && rootEl.dataset.editorInstance);
      if (String(instAttr || '') !== String(fb.target.editorInstance)) return;
    }
    const tcMask = document.getElementById('taskDetailMask');
    if (tcMask && !tcMask.classList.contains('hidden')) return;
    const progMask = document.getElementById('wbProgressMask');
    if (progMask && !progMask.classList.contains('hidden')) return;
  }
  const hasFiles = !!(dt && (
    (dt.files && dt.files.length > 0)
    || Array.from(dt.types || []).includes('Files')
  ));
  if (!hasFiles) return;
  e.preventDefault();
  Promise.resolve(fb.handler()).catch((err) => {
    toast(err && err.message ? err.message : '粘贴照片失败', true);
  });
});

// 可堆叠、可手动关闭的全局提示。相同文案合并去重；鼠标悬停时暂停倒计时（防止字没看完就消失）；
// 普通提示默认 3.2s，错误提示默认 8s。#toast 是 aria-live 容器，读屏能播报。
function layoutOverlays() {
  const t = $('#toast');
  if (!t) return;
  const bar = $('#updateBar');
  const visible = bar && !bar.classList.contains('hidden') && !bar.classList.contains('in-modal-flow');
  t.style.bottom = visible ? Math.round((bar.offsetHeight || 56) + 30) + 'px' : '';
}

function layoutSidebarOffset() {
  const sb = document.querySelector('.sidebar');
  let left = 252;
  if (sb) {
    const r = sb.getBoundingClientRect();
    // 左侧竖排栏：进度卡紧贴侧栏右缘；窄屏顶部横排栏：进度卡贴窗口左下角。
    left = (r.width > 0 && r.width < window.innerWidth * 0.5) ? Math.round(r.right + 16) : 12;
  }
  document.documentElement.style.setProperty('--sync-hud-left', left + 'px');
}

function initOverlayLayout() {
  layoutOverlays();
  layoutSidebarOffset();
  const bar = $('#updateBar');
  if (bar && typeof MutationObserver !== 'undefined') {
    const obs = new MutationObserver(() => layoutOverlays());
    obs.observe(bar, { attributes: true, childList: true, subtree: true, characterData: true });
  }
  const sb = document.querySelector('.sidebar');
  if (sb && typeof ResizeObserver !== 'undefined') {
    new ResizeObserver(() => layoutSidebarOffset()).observe(sb);
  }
  window.addEventListener('resize', () => { layoutOverlays(); layoutSidebarOffset(); });
}

function removeToastItem(el, instant) {
  if (!el || !el.parentNode) return;
  clearTimeout(el._timer);
  el._timer = null;
  const t = el.parentNode;
  const done = () => {
    el.remove();
    if (t && !t.querySelector('.toast-item')) t.classList.add('hidden');
  };
  if (instant) { done(); return; }
  el.classList.add('is-out');
  setTimeout(done, 240);
}

function toast(msg, isErr, opts) {
  if (isErr && typeof isErr === 'object') { opts = isErr; isErr = false; }
  const o = opts || {};
  const err = !!isErr;
  const textStr = String(msg == null ? '' : msg);
  const t = $('#toast');
  if (!t) return null;
  const holdMs = o.sticky ? 0 : (Number(o.duration) > 0 ? Number(o.duration) : (o.progress ? 0 : (o.actionLabel ? 10000 : (err ? 8000 : 3200))));
  const actList = Array.isArray(o.actions) ? o.actions.filter((a) => a && a.label) : (o.actionLabel && typeof o.action === 'function' ? [{ label: o.actionLabel, onClick: o.action }] : []);

  // key 去重更新：同一来源（如同一批后台任务的聚合提醒）原地更新文案与按钮，绝不重复堆叠。
  if (o.key) {
    for (const item of Array.from(t.children)) {
      if (item._toastKey === o.key) {
        clearTimeout(item._timer);
        item._timer = null;
        const oldMsg = item.querySelector('.toast-msg');
        if (oldMsg) oldMsg.textContent = textStr;
        item.classList.toggle('err', err);
        item.classList.toggle('sticky-err', !!o.sticky && o.level !== 'warn');
        item.classList.toggle('sticky-warn', !!o.sticky && o.level === 'warn');
        const oldActs = item.querySelector('.toast-actions');
        if (oldActs) oldActs.remove();
        if (actList.length) {
          const wrap = document.createElement('div');
          wrap.className = 'toast-actions';
          actList.forEach((a) => {
            const b = document.createElement('button');
            b.type = 'button';
            b.className = 'toast-action' + (a.primary ? ' primary' : '');
            b.textContent = a.label;
            b.onclick = async () => {
              if (!a.keepOpen) removeToastItem(item, true);
              try { if (a.onClick) await a.onClick(); } catch (_) { /* 动作内部自行提示 */ }
            };
            wrap.appendChild(b);
          });
          item.insertBefore(wrap, item.querySelector('.toast-close'));
          item.classList.add('has-actions');
        } else {
          item.classList.remove('has-actions');
        }
        item.classList.toggle('sticky-item', holdMs === 0);
        t.appendChild(item);
        t.classList.remove('hidden');
        item._remain = holdMs;
        item._startedAt = Date.now();
        if (holdMs > 0) item._timer = setTimeout(() => removeToastItem(item), holdMs);
        layoutOverlays();
        return item;
      }
    }
  }

  // 去重：已有相同文案同类型提示时，不再叠第二条，只把它挪到最上面并重置计时。
  for (const item of Array.from(t.children)) {
    if (o.key) break;
    // A02：带撤销等动作回调的提示绝不合并，避免新一批动作覆盖旧闭包或反之；纯文本提示照旧去重。
    if (item._msg === textStr && !!item._isErr === err && !item._actionable && !(o.actionLabel && typeof o.action === "function")) {
      clearTimeout(item._timer);
      item._remain = holdMs;
      item._startedAt = Date.now();
      item._timer = setTimeout(() => removeToastItem(item), holdMs);
      t.appendChild(item);
      item.classList.remove('is-repeat');
      void item.offsetWidth;
      item.classList.add('is-repeat');
      t.classList.remove('hidden');
      layoutOverlays();
      return item;
    }
  }

  const el = document.createElement('div');
  el.className = 'toast-item' + (err ? ' err' : '') + (o.progress ? ' progress-toast sticky-item' : '')
    + (o.sticky ? (o.level === 'warn' ? ' sticky-warn sticky-item' : ' sticky-err sticky-item') : '');
  el._msg = textStr;
  el._isErr = err;
  el._toastKey = o.key || '';
  el._actionable = !!(o.actionLabel && typeof o.action === "function") || actList.length > 0;
  el._remain = holdMs;
  if (err) {
    const ico = document.createElement('span');
    ico.className = 'toast-err-ico';
    ico.textContent = '!';
    el.appendChild(ico);
  }
  const text = document.createElement('span');
  text.className = 'toast-msg';
  text.textContent = textStr;
  el.appendChild(text);
  // 可执行动作（支持单个 actionLabel 或多个 actions）：点一下执行并收起（keepOpen 除外）。
  if (actList.length) {
    const wrap = document.createElement('div');
    wrap.className = 'toast-actions';
    actList.forEach((a) => {
      const b = document.createElement('button');
      b.type = 'button';
      b.className = 'toast-action' + (a.primary ? ' primary' : '');
      b.textContent = a.label;
      b.onclick = async () => {
        if (!a.keepOpen) removeToastItem(el, true);
        try { if (a.onClick) await a.onClick(); } catch (_) { /* 动作内部自行提示错误 */ }
      };
      wrap.appendChild(b);
    });
    el.classList.add('has-actions');
    el.appendChild(wrap);
  }
  const close = document.createElement('button');
  close.type = 'button';
  close.className = 'toast-close';
  close.textContent = '×';
  close.setAttribute('aria-label', '关闭提示');
  close.onclick = () => removeToastItem(el, true);
  el.appendChild(close);

  // 悬停暂停计时：读长错误原因时不再读到一半消失。
  el.addEventListener('mouseenter', () => {
    if (!el._timer) return;
    clearTimeout(el._timer);
    el._timer = null;
    el._remain = Math.max(600, el._remain - (Date.now() - (el._startedAt || Date.now())));
  });
  el.addEventListener('mouseleave', () => {
    if (el._timer || !el.isConnected || !holdMs) return;
    el._startedAt = Date.now();
    el._timer = setTimeout(() => removeToastItem(el), el._remain || holdMs);
  });

  t.appendChild(el);
  t.classList.remove('hidden');
  // 同时最多 4 条普通提示（不含常驻进度项），避免刷屏挡住界面。
  const items = Array.from(t.querySelectorAll('.toast-item:not(.sticky-item)'));
  while (items.length > 4 && items[0]) { removeToastItem(items.shift(), true); }
  el._startedAt = Date.now();
  if (holdMs > 0) el._timer = setTimeout(() => removeToastItem(el), holdMs);
  layoutOverlays();
  return el;
}

/**
 * 带状态的保存调用：按钮禁用 + 文案切换 + 明确的失败原因。
 *
 * 之前每个保存按钮各自 `await api(...)`，保存期间界面毫无变化，
 * 用户会重复点；失败时只弹一句「保存失败」，不知道卡在哪一步。
 * 统一走这里：点下即变「保存中…」，成功后恢复原文案并提示，失败给出服务端原因。
 *
 * @param {HTMLElement|null} btn 触发保存的按钮（可为空，那就只做提示）
 * @param {string} path 接口路径
 * @param {object} body 请求体
 * @param {object} [opts] { okText, failText, done }
 * @returns {Promise<boolean>} 是否成功
 */
async function saveWithStatus(btn, path, body, opts = {}) {
  const okText = opts.okText || '已保存';
  const failText = opts.failText || '保存失败';
  const original = btn ? btn.textContent : '';
  if (btn) {
    btn.disabled = true;
    btn.textContent = '保存中…';
  }
  try {
    const r = await api(path, body);
    if (!r.ok) {
      // need_login 已由 api() 统一跳登录页，这里不再重复弹错
      if (!r.silent) toast(failText + '：' + (r.error || '未知错误'), true);
      return false;
    }
    flash(okText);
    if (typeof opts.done === 'function') opts.done(r);
    return true;
  } catch (e) {
    toast(failText + '：' + (e && e.message ? e.message : e), true);
    return false;
  } finally {
    if (btn) {
      btn.disabled = false;
      btn.textContent = original;
    }
  }
}

function showLoadError(main, title, prefix, resp) {
  const detail = (resp && resp.error) ? resp.error : '未知错误';
  main.innerHTML = `<h1 class="page-title">${esc(title)}</h1>
    <div class="alert err">${esc(prefix)}：${esc(detail)}</div>
    <div class="alert warn">为避免覆盖损坏数据，页面已停止加载。请先恢复备份或联系维护人员。</div>`;
}

// 会话令牌：登录成功后存在 localStorage，所有请求自动带上
function sessionToken() { return localStorage.getItem('wb_session') || ''; }
function setSession(token) { localStorage.setItem('wb_session', token || ''); }

// “记住密码”只保存服务端签发的随机持久令牌（不是明文密码），
// 同时记住上次用户名，下次打开可自动登录。
const REMEMBER_KEY = 'wb_remember';
const LAST_USER_KEY = 'wb_last_user';
function rememberPref() { return localStorage.getItem(REMEMBER_KEY) === '1'; }
function setRememberPref(on) { localStorage.setItem(REMEMBER_KEY, on ? '1' : '0'); }
function lastUser() { return localStorage.getItem(LAST_USER_KEY) || ''; }
function setLastUser(name) { localStorage.setItem(LAST_USER_KEY, name || ''); }

// 带超时的请求：刚升级/刚重启时服务端可能还在迁移数据，
// 没有超时的 fetch 会一直挂着，用户看到的就是“登录卡半天”。
async function fetchWithTimeout(url, opts, timeoutMs) {
  // 普通接口给足 3 分钟：备份打包、导出报告这类请求本来就可能跑很久，
  // 不能因为加了超时把正常的大任务掐断。启动探测和登录单独传更短的值。
  const ms = timeoutMs || 180000;
  const ctrl = typeof AbortController !== 'undefined' ? new AbortController() : null;
  const timer = ctrl ? setTimeout(() => ctrl.abort(), ms) : null;
  try {
    return await fetch(url, ctrl ? Object.assign({}, opts, { signal: ctrl.signal }) : opts);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

// 探测当前会话是否仍有效（/api/auth/status 免登录，但带令牌时会告知状态）。
// 没有令牌、或服务端不认这个令牌，都视为需要重新登录。
let loginPrompted = false;
let _earlyProjectsResp = null; // 会话探测时已拉到的项目列表直接复用，不再重复请求一次
async function ensureSession() {
  const tok = sessionToken();
  if (!tok) return false;
  try {
    const r = await fetchWithTimeout('/api/projects', { headers: { 'X-Session': tok } }, 4000);
    if (r.status === 401) { setSession(''); return false; }
    if (r.ok) {
      try { _earlyProjectsResp = await r.json(); } catch (_) { _earlyProjectsResp = null; }
    }
    return r.ok;
  } catch (e) {
    // 连不上服务说明还没就绪，交给 boot 重试；不能当成“已登录”继续加载，
    // 否则会把项目列表读成空、让用户以为数据没了。
    return false;
  }
}

async function api(path, body, authAttempt, timeoutMs) {
  const attempt = authAttempt || 0;
  const usedToken = sessionToken();
  const opts = body === undefined
    ? { method: 'GET' }
    : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) };
  opts.headers = Object.assign({}, opts.headers, { 'X-Session': usedToken });
  try {
    const r = await fetchWithTimeout(path, opts, timeoutMs || 180000);
    const text = await r.text();
    const hdrRev = Number(r.headers.get('X-Data-Rev') || 0);
    if (hdrRev > _lastDataRev) _lastDataRev = hdrRev;
    let j;
    try { j = JSON.parse(text); } catch (e) {
      return { ok: false, error: r.ok ? '返回异常' : `请求失败（HTTP ${r.status}）` };
    }
    // 会话失效（如程序重启后旧标签页）：先本机自动登录再重试。
    // 并发请求会同时收到 401，autoLogin() 内部做了去重；这里只在令牌确实
    // 被别的请求换新时才继续重试，避免把刚登录的新令牌又清掉。
    if (r.status === 401 && j && j.need_login) {
      if (attempt < 2) {
        if (await autoLogin()) return api(path, body, attempt + 1);
        const now = sessionToken();
        if (now && now !== usedToken) return api(path, body, attempt + 1);
      }
      if (sessionToken() === usedToken) setSession('');
      if (!sessionToken()) toast('登录状态无法自动恢复，请重启工作台', true);
      return { ok: false, error: j.error || '未登录', need_login: true, silent: true };
    }
    if (!r.ok && j && typeof j.error === 'string' && j.error) {
      return Object.assign({}, j, { ok: false });
    }
    // 任何业务写请求成功后，前端内存中的台账快照即标记为可能过期，下次进台账自动拉新（平时回访零等待）。
    if (body !== undefined && j && j.ok && typeof path === 'string' && path.startsWith('/api/')
      && !path.startsWith('/api/sync2/') && !path.startsWith('/api/update/')
      && !path.startsWith('/api/clipboard/') && !path.startsWith('/api/progress')
      && !path.startsWith('/api/auth/') && !path.startsWith('/api/ledger/manual/similar')) {
      _ledgerFresh = false;
    }
    return j;
  } catch (e) {
    // 服务被关闭/网络中断时给出明确提示，而不是让按钮一直卡在禁用状态
    return { ok: false, error: '无法连接工作台：' + (e && e.message ? e.message : e) };
  }
}

// 本机自动登录：程序只监听 127.0.0.1，数据就在程序目录里，
// 再让用户记一个起不到保护作用的口令只剩麻烦。令牌仍然走正常会话机制。
// 并发 401 时只发一次请求；服务端会复用仍然有效的令牌，不再每次轮换。
let autoLoginPromise = null;
function autoLogin() {
  if (autoLoginPromise) return autoLoginPromise;
  autoLoginPromise = (async () => {
    try {
      const tok = sessionToken();
      const r = await fetchWithTimeout('/api/auth/auto', {
        method: 'POST',
        headers: tok ? { 'X-Session': tok } : {},
      }, 5000);
      if (!r.ok) return false;
      const j = await r.json();
      if (!j || !j.ok || !j.data || !j.data.token) return false;
      setSession(j.data.token);
      return true;
    } catch (e) {
      return false;
    }
  })().finally(() => { autoLoginPromise = null; });
  return autoLoginPromise;
}

function saveState() {
  localStorage.setItem('wb_page', S.page);
  localStorage.setItem('wb_project', S.project || '');
  localStorage.setItem('wb_month', S.month || '');
  localStorage.setItem('wb_tenant_month', S.tenantMonth || '');
  localStorage.setItem('wb_tenant_date', S.tenantDate || '');
  localStorage.setItem('wb_tenant_sort', S.tenantSort || 'base');
  localStorage.setItem('wb_daily_date', S.dailyDate || '');
}

// 各列表的搜索词 / 筛选条件 / 排序记到本机，刷新或下次打开还在。
// 只存纯数据（不存行引用），结构变了也不会把页面搞坏。
function wtSaveState(kind, st) {
  try {
    localStorage.setItem('wb_wt_' + kind, JSON.stringify({
      search: st.search || '', filters: st.filters || {}, sort: st.sort || null,
    }));
  } catch (_) { /* 隐私模式等禁写 localStorage 时静默降级 */ }
}
function wtLoadState(kind, st) {
  // B02：只在状态对象首次创建时从 localStorage 恢复一次，避免每次重绘把用户刚改/刚清的搜索与排序弹回旧值。
  if (st._wtLoaded) return;
  st._wtLoaded = true;
  try {
    const raw = localStorage.getItem('wb_wt_' + kind);
    if (!raw) return;
    const o = JSON.parse(raw);
    if (!o || typeof o !== 'object') return;
    st.search = o.search || '';
    st.filters = o.filters || {};
    if (o.sort) st.sort = o.sort;
  } catch (_) { /* 坏数据直接忽略，用默认状态 */ }
}

// ==================== 路由 ====================
async function confirmTenantLeave(msg) {
  if (!(T && T.dirty)) return true;
  return askConfirm(msg || '有未保存的检查数据，确定离开并丢弃？', { okText: '离开', danger: true });
}

// 全局刷新细条：加载超过 120ms 才出现，快速操作不会闪一下。
let _pageBusyTimer = null;
// 连续触发刷新时（例如切排序同时触发了表格重绘），只让最后一次收尾，
// 否则先完成的那次会把后一次的细条提前关掉。
let _renderSeq = 0;
function showPageBusy(text) {
  clearTimeout(_pageBusyTimer);
  _pageBusyTimer = setTimeout(() => {
    const el = $('#pageBusy');
    if (!el) return;
    const t = el.querySelector('.page-busy-text');
    if (t) t.textContent = text || '正在刷新…';
    el.classList.remove('hidden');
  }, 120);
}
function hidePageBusy() {
  clearTimeout(_pageBusyTimer);
  const el = $('#pageBusy');
  if (el) el.classList.add('hidden');
}

// 全局「有未保存内容」标记：侧栏常驻 + 窗口标题前缀。
// 轮询而不是在几十处改代码里手动调用，状态永远不会漏。
const APP_TITLE = '联齐消防工作台';
let _baseinfoSavedSnapshot = null;
function baseinfoSnapshotValue() {
  const vals = ['pName', 'pComp', 'pStaff', 'pLeader'].map((id) => {
    const el = document.getElementById(id);
    return el ? String(el.value || '') : '';
  });
  const tags = Array.from(document.querySelectorAll('#staffLibList .tag'))
    .map((el) => String(el.textContent || '').replace(/×\s*$/, '').trim());
  vals.push(tags.join('|'));
  return JSON.stringify(vals);
}
function hasUnsavedWork() {
  // B01：承租编辑弹窗打开期间视为有在途编辑，同步自动刷新延后到保存/取消后，避免后台重排 T.rows。
  const teRoot = document.getElementById('teEditorRoot');
  const mm = document.getElementById('modalMask');
  if (teRoot && mm && !mm.classList.contains('hidden')) return true;
  if ((T && T.dirty) || (S.page === 'fire' && S.editing && S.editorDirty)) return true;
  // 基础信息页改了封面字段/整改人名单但还没点保存
  if (S.page === 'baseinfo' && _baseinfoSavedSnapshot !== null && document.getElementById('pName')) {
    if (baseinfoSnapshotValue() !== _baseinfoSavedSnapshot) return true;
  }
  // 台账页有已勾选待批量处理的行，防止自动刷新把勾选刷没
  if (S.page === 'ledger' && document.querySelector('.ledger-row-check:checked')) return true;
  return false;
}

// 每日巡检页「添加即写库」，不存在未落库的大表单，不点亮侧栏全局「有未保存内容」角标；
// 但正在输入未提交的隐患文本或勾选了批量行时，后台同步自动刷新要延后，避免冲掉输入或勾选。
let _dhImeComposing = false;
document.addEventListener('compositionstart', (e) => {
  const t = e.target;
  if (t && t.closest && t.closest('#dhProblem, #dhBuilding, #dhNote, #dhPhotoSearch, #dhHazardSearch')) _dhImeComposing = true;
}, true);
document.addEventListener('compositionend', () => { _dhImeComposing = false; }, true);
document.addEventListener('blur', (e) => {
  const t = e.target;
  if (t && t.id && ['dhProblem', 'dhBuilding', 'dhNote', 'dhPhotoSearch', 'dhHazardSearch'].includes(t.id)) {
    setTimeout(() => { _dhImeComposing = false; }, 0);
  }
}, true);
function dailyTypingInProgress() {
  if (S.page !== 'daily' || !D) return false;
  // A13/A14：输入法组合态、任一隐患/搜索输入框持有焦点、或勾选行未处理时延后同步自动刷新，
  // 避免重建 DOM 把光标拽走；失焦后未提交草稿已实时存进 D.draft*，重绘会恢复值且不会永久卡死刷新。
  if (_dhImeComposing) return true;
  if (D.selected && D.selected.size > 0) return true;
  const ae = document.activeElement;
  if (ae && ['dhProblem', 'dhBuilding', 'dhNote', 'dhPhotoSearch', 'dhHazardSearch'].includes(ae.id || '')) return true;
  const dhP = document.getElementById('dhProblem');
  return !!(dhP && dhP.value.trim());
}
function syncGlobalDirty() {
  // 窗口在后台时不用改标题/角标；切回前台后的下一次轮询会补上。
  if (document.hidden) return;
  const on = hasUnsavedWork();
  const flag = $('#globalDirty');
  if (flag) flag.classList.toggle('hidden', !on);
  if (document.title !== (on ? `● ${APP_TITLE}` : APP_TITLE)) {
    document.title = on ? `● ${APP_TITLE}` : APP_TITLE;
  }
}
// 未保存标记只是看两个内存标志，2 秒一次足够；1.2 秒属于无谓唤醒。
setInterval(syncGlobalDirty, 2000);
setTimeout(syncGlobalDirty, 0); // 等 T 等后置声明完成后再跑，避免初始化顺序问题

// 统一离开保护（路由切换、任务中心「去对应页面」、切换项目共用）：
// 1) 先把防抖草稿落盘（内部清 timer）；2) 再做真实口径的脏检查确认，返回 true 允许离开 / false 用户取消。
let _routeLeaveConfirming = false;
async function prepareRouteLeave(opts) {
  const o = opts || {};
  try { if (_activeDraftFlush) _activeDraftFlush(); } catch (_) { /* 草稿落盘异常不阻断导航确认 */ }
  if (_routeLeaveConfirming) return false;
  _routeLeaveConfirming = true;
  try {
    const verb = o.verb || '离开';
    if (S.page === 'tenant' && T && T.dirty) {
      const tMsg = verb === '切换项目' ? '切换项目会丢失未保存的检查数据，确定继续？' : '离开或刷新承租页会丢失未保存的检查数据，确定继续？';
      if (!(await confirmTenantLeave(tMsg))) return false;
    }
    if (S.page === 'fire' && S.editing && S.editorDirty) {
      const ok = await askConfirm(`楼栋实测还没保存，${verb}前会把未保存内容保留为本机草稿（下次进入可恢复），已上传照片保留。确定${verb}？`, { okText: verb });
      if (!ok) return false;
    }
    return true;
  } finally {
    _routeLeaveConfirming = false;
  }
}
window.prepareRouteLeave = prepareRouteLeave;

async function go(page, opts) {
  const skipCheck = !!(opts && opts.skipLeaveCheck);
  if (!skipCheck) {
    if (!(await prepareRouteLeave())) return false;
  } else {
    try { if (_activeDraftFlush) _activeDraftFlush(); } catch (_) {}
  }
  // 离开当前页时关闭悬浮灯箱并停止视频播放，避免灯箱盖在新页面上继续发声。
  if (document.getElementById('photoLightboxMask') && typeof closePhotoLightbox === 'function') closePhotoLightbox();
  if (page !== 'daily' && typeof invalidateDailyVideoCovers === 'function') invalidateDailyVideoCovers();
  // 编辑弹窗若开着（草稿已在上面落盘），随路由一起关闭，不残留在新页面上。
  const mm = document.getElementById('modalMask');
  if (mm && !mm.classList.contains('hidden') && typeof closeModal === 'function') closeModal();
  if (page !== 'tenant') T = null;
  // 保留每日巡检内存 D 供切回时立即呈现（切回后后台立即拉最新覆盖）；切项目时 renderDaily 自会按 project 重置。
  if (page !== 'daily') { _ledgerMetaOverride = null; }
  // 普通导航不保留「从台账跳过来」的返回上下文。
  S.returnTo = null;
  S.pendingFireEdit = null;
  S.pendingTenant = null;
  S.page = page;
  S.editing = null;
  S.editorDirty = false;
  saveState();
  render();
  return true;
}

// 每个页面/子视图记住滚动位置：编辑保存或返回时回到原来的地方，不跳回页顶。
const VIEW_SCROLL = new Map();
// 视图 DOM 缓存池：切离浏览页时把原 DOM 节点（连同事件监听、输入值、勾选状态）摘下暂存（非克隆），
// 切回时先查一次 /api/data/rev 版本号，与离开时完全一致才原样挂回（0 重绘、0 重绑事件）；
// 若数据发生过任何写入/同步变更 rev 必变，自动丢弃缓存走正常拉新。容量硬上限 5 个视图（先进先出淘汰）。
const _viewDomPool = new Map();
const DOM_CACHE_PAGES = new Set(['home', 'ledger', 'baseinfo', 'rules']);
let _lastRenderedPage = '';
let _lastDataRev = 0;
function _domCacheKey(page) {
  if (!DOM_CACHE_PAGES.has(page)) return null;
  return `${page}|${S.project || ''}`;
}
function currentViewKey() {
  if (S.page === 'fire') {
    return S.editing ? `fire:edit:${S.editing.building || ''}` : `fire:list:${S.month || ''}`;
  }
  if (S.page === 'tenant') return `tenant:${S.tenantMonth || ''}`;
  if (S.page === 'daily') return `daily:${S.project || ''}:${S.dailyDate || todayStr()}`;
  return S.page || '';
}

async function render() {
  const renderSeq = ++_renderSeq;
  // 同步完成时如果正在编辑，先记下待刷新；保存/取消后再次进入 render 时自动补刷新。
  if (_pendingSyncRefresh && !hasUnsavedWork() && !dailyTypingInProgress()) {
    _pendingSyncRefresh = false;
    _ledgerFresh = false;
    try { await reloadProjects(); } catch (e) { /* 忽略 */ }
  }
  clearPhotoPasteFallback();
  _activeDraftFlush = null;
  // 旧版本保存过「导出中心」页面状态：该入口已撤销，照片导出移到备份与恢复。
  if (S.page === 'export') S.page = 'data';
  const main = $('#main');
  const prevPage = _lastRenderedPage;
  const prevKey = main.dataset.viewKey || '';
  if (prevKey) VIEW_SCROLL.set(prevKey, main.scrollTop);
  const key = currentViewKey();
  const sameView = !!prevKey && prevKey === key;
  // 跨页离开时：把可缓存浏览页的真实 DOM 节点摘下存进有上限的缓存池（若该页无未保存草稿）。
  if (prevPage && prevPage !== S.page && !sameView && DOM_CACHE_PAGES.has(prevPage) && main && !main.querySelector(':scope > .loading')) {
    const prevBldDirty = prevPage === 'baseinfo' && _baseinfoSavedSnapshot !== null
      && document.getElementById('pName') && baseinfoSnapshotValue() !== _baseinfoSavedSnapshot;
    if (!prevBldDirty) {
      const pk = _domCacheKey(prevPage);
      const frag = document.createDocumentFragment();
      while (main.firstChild) frag.appendChild(main.firstChild);
      _viewDomPool.delete(pk);
      _viewDomPool.set(pk, { frag, scrollTop: VIEW_SCROLL.get(prevKey) || 0, rev: _lastDataRev });
      while (_viewDomPool.size > 5) {
        _viewDomPool.delete(_viewDomPool.keys().next().value);
      }
    }
  }
  main.dataset.viewKey = key;
  document.querySelectorAll('.nav-item').forEach((el) => {
    el.classList.toggle('active', el.dataset.page === S.page);
  });
  // 同页刷新（筛选/排序/保存后）保留旧内容并压暗，顶部细条提示正在刷新，
  // 不再整页闪白；换页才显示加载占位。
  showPageBusy(sameView ? '正在刷新…' : '加载中…');
  if (sameView) main.classList.add('is-refreshing');
  else main.innerHTML = '<div class="loading">加载中……</div>';
  try {
    // 尝试从 DOM 缓存池恢复目标页：先向后端查一次 rev（不占任何锁，亚毫秒级），版本一致则原节点直接归位。
    if (!sameView && DOM_CACHE_PAGES.has(S.page) && !S.pendingFireEdit && !S.pendingTenant && !S.returnTo) {
      const ck = _domCacheKey(S.page);
      const entry = ck ? _viewDomPool.get(ck) : null;
      if (entry) {
        const rv = await api('/api/data/rev?project=' + encodeURIComponent(S.project || ''));
        // 等待校验期间用户又切了页：直接交棒给最新 renderSeq，绝不覆盖新页面
        if (renderSeq !== _renderSeq) return;
        if (rv.ok && rv.data && rv.data.rev === entry.rev) {
          _viewDomPool.delete(ck);
          main.innerHTML = '';
          main.appendChild(entry.frag);
          // A01：DOM 缓存恢复时按当前 L.search/筛选同步一次表体，杜绝「搜索框有词、表格未筛、导出范围不一致」。
          if (S.page === 'ledger' && L) renderLedgerBody();
          main.scrollTop = entry.scrollTop;
          _lastRenderedPage = S.page;
          return;
        }
        // 数据版本已变：丢弃过期 DOM 缓存，走下方正常拉新渲染
        _viewDomPool.delete(ck);
      }
    }
    if (S.page === 'home') await renderHome(main, renderSeq);
    else if (S.page === 'fire') await renderFire(main, renderSeq);
    else if (S.page === 'tenant') await renderTenant(main, renderSeq);
    else if (S.page === 'daily') await renderDaily(main, renderSeq);
    else if (S.page === 'ledger') await renderLedger(main, renderSeq);
    else if (S.page === 'rules') await renderRules(main, renderSeq);
    else if (S.page === 'data') await renderDataPage(main, renderSeq);
    else await renderBaseinfo(main, renderSeq);
    // C16：写状态/滚动前再次核对代次，过期渲染绝不影响当前页面。
    if (renderSeq !== _renderSeq) return;
    main.scrollTop = VIEW_SCROLL.get(key) || 0;
    _lastRenderedPage = S.page;
  } catch (e) {
    if (renderSeq !== _renderSeq) return;
    main.innerHTML = `<div class="alert err">页面出错：${esc(e.message)}</div>`;
    _lastRenderedPage = S.page;
  } finally {
    if (renderSeq === _renderSeq) {
      main.classList.remove('is-refreshing');
      hidePageBusy();
      if (typeof window.onViewRendered === 'function') {
        try { window.onViewRendered(); } catch (_) { /* 原位进度徽标异常不影响页面 */ }
      }
    }
  }
}

// ==================== 首页看板 ====================
async function renderHome(main, renderSeq) {
  if (!S.projects.length) {
    main.innerHTML = `<h1 class="page-title">🏠 首页 · 数据看板</h1>
      <div class="card onboard-card">
        <div class="card-title">👋 欢迎使用联齐消防工作台</div>
        <div class="muted" style="margin:6px 0 14px">跟着下面 4 步走一遍就会用了。数据只存在本机，不用联网。</div>
        <ol class="onboard-steps">
          <li><b>第 1 步 · 建项目</b><span>先建一个项目，后面所有检查都归在它下面。</span><button class="btn sm" data-go="baseinfo">去建项目 →</button></li>
          <li><b>第 2 步 · 加楼栋和系统</b><span>在基础信息里加楼栋，点「编辑」勾选它包含的系统。</span><button class="btn sm" data-go="baseinfo">去配置 →</button></li>
          <li><b>第 3 步 · 录实测 / 承租检查</b><span>消防维保实测记录、承租单位月检查，逐栋逐户录。</span><button class="btn sm" data-go="fire">去录入 →</button></li>
          <li><b>第 4 步 · 导出报告、备份</b><span>导出 Word 报告，并到「备份与恢复」存一份备份。</span><button class="btn sm" data-go="data">去备份 →</button></li>
        </ol>
      </div>`;
    main.querySelectorAll('[data-go]').forEach((b) => { b.onclick = () => go(b.dataset.go); });
    return;
  }
  if (!S.project || !S.projects.includes(S.project)) S.project = S.projects[0];
  // 三个只读请求互不依赖，并行发出（替代原来一个接一个串行等待）。
  const [projResp, monthsResp, ovResp] = await Promise.all([
    api(`/api/project?name=${encodeURIComponent(S.project)}`),
    api(`/api/months?project=${encodeURIComponent(S.project)}`),
    api(`/api/records/overview?project=${encodeURIComponent(S.project)}`),
  ]);
  if (renderSeq !== _renderSeq) return;
  if (!projResp.ok) {
    showLoadError(main, '🏠 首页 · 数据看板', '读取项目失败', projResp);
    return;
  }
  if (!monthsResp.ok) {
    showLoadError(main, '🏠 首页 · 数据看板', '读取月份失败', monthsResp);
    return;
  }
  if (!ovResp.ok) {
    showLoadError(main, '🏠 首页 · 数据看板', '读取各月汇总失败', ovResp);
    return;
  }
  const proj = projResp.data || {};
  const buildings = proj['楼栋'] || [];
  const projectName = proj['项目名称'] || S.project;
  const months = monthsResp.data || [];

  let stats = [];
  // 一次拿到所有月份的汇总（异常数/照片数/按系统分布）。
  const overview = ovResp.data || {};
  for (const m of months) {
    const recs = overview[m] || {};
    let abn = 0, photos = 0, n = 0;
    // 只按“基础信息里仍在配置、且该月未被忽略的楼栋”统计：
    // 删过楼栋后残留的旧记录、后来才新增的楼栋都不该算进历史月份进度。
    const ignored = new Set(ignoredNamesFor(proj, '忽略楼栋', m));
    const active = buildings.filter(b => !ignored.has(b['名称']));
    for (const b of active) {
      const r = recs[b['名称']];
      if (!r) continue;
      n += 1;
      abn += Number(r.abn || 0);
      photos += Number(r.photos || 0);
    }
    stats.push({ m, n, abn, photos, recs, active: active.map(b => b['名称']) });
  }

  const latest = stats.length ? stats[stats.length - 1] : null;
  const total = latest ? latest.active.length : buildings.length;
  const done = latest ? latest.active.filter(n => latest.recs[n]).length : 0;
  const pct = total ? Math.round((done / total) * 100) : 0;
  // 本月异常按系统汇总，用于首页进度卡下方的小标签（数据来自 /api/records/overview）
  const abnTop = (() => {
    const map = {};
    if (latest) {
      for (const k of latest.active) {
        const r = latest.recs[k];
        if (!r) continue;
        for (const [name, c] of Object.entries(r.systems || {})) {
          const v = Number(c || 0);
          if (v) map[name] = (map[name] || 0) + v;
        }
      }
    }
    return Object.entries(map).sort((a, b) => b[1] - a[1]).slice(0, 4);
  })();

  main.innerHTML = `
    <div class="page-head sticky-head" title="项目总览、录入进度和历月记录">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('home')} 首页 · 数据看板</h1>
        <span class="page-bar-summary">${latest ? `${esc(latest.m)} · 已录 ${done}/${total} 栋 · 进度 ${pct}%` : '项目总览 · 暂无实测记录'}</span>
      </div>
    </div>

    <div class="hero">
      <div class="hero-main">
        <div class="hero-kicker">当前项目</div>
        <div class="hero-title">${esc(projectName)}</div>
        <div class="hero-chips">
          ${latest
            ? `<span>📅 ${esc(latest.m)}</span><span>🏢 已录 ${done}/${total} 栋</span><span>⚠️ ${latest.abn} 条异常</span><span>📷 ${latest.photos} 张照片</span>`
            : '<span>暂无实测记录</span>'}
        </div>
        ${latest
          ? `<div class="hero-bar"><i style="width:${pct}%"></i></div>
             <div class="hero-bar-label">${latest.m} 录入完成度 ${pct}%（${done}/${total} 栋）</div>`
          : ''}
      </div>
      <div class="hero-actions">
        <button class="btn hero-btn" id="goFire">${uiIco('doc')}开始录入实测</button>
      </div>
    </div>

    ${latest ? `
    ${statsBarHtml([
      { k: '已录楼栋', v: `${latest.n} / ${total}`, cls: 'is-ok' },
      { k: '异常条数', v: latest.abn, cls: 'is-warn' },
      { k: '照片张数', v: latest.photos },
      { k: '累计月份', v: months.length },
    ])}
      <div class="home-grid">
        <div class="card">
          <div class="card-row">
            <div class="card-title">${esc(latest.m)} 录入进度</div>
            <div class="spacer"></div>
            <div class="muted">${done} / ${total} 栋（${pct}%）</div>
          </div>
          <div class="progress-line">
            <div class="ring" style="--p:${pct * 3.6}deg"><div class="ring-in"><b>${pct}%</b></div></div>
            <div class="ring-side">
              ${done === total
                ? `<div class="alert ok" style="margin:0">✅ 全部 ${total} 栋楼都已录入，可以点消防页右上「导出 Word」生成报告了。</div>`
                : (() => {
                    const left = latest.active.filter(n => !latest.recs[n]);
                    return `<div class="alert warn" style="margin:0">⚠️ 还有 ${left.length} 栋未录入：${left.map(esc).join('、')}</div>`;
                  })()}
            </div>
          </div>
          <div style="margin-top:16px">
            <div class="muted" style="margin-bottom:6px">异常主要涉及</div>
            ${abnTop.length
              ? `<div class="tag-list">${abnTop.map(([n, c]) => `<span class="tag">${esc(n)} <b>${c}</b></span>`).join('')}</div>`
              : `<div class="muted">本月未发现异常</div>`}
          </div>
        </div>
        <div class="card quick-card">
          <div class="card-title">快捷操作</div>
          <button class="quick-item" data-go="fire">
            <span class="quick-ico">📝</span>
            <span><b>新增楼栋实测</b><small>选择楼栋，录入日期、照片和系统状态</small></span>
          </button>
          <button class="quick-item" data-go="fire" data-export="1">
            <span class="quick-ico">📄</span>
            <span><b>导出 Word</b><small>生成汇总、总览、明细和现场影像</small></span>
          </button>
          <button class="quick-item" data-go="tenant">
            <span class="quick-ico">🏬</span>
            <span><b>承租单位月检查</b><small>逐户登记正常/问题，再在页面右上「导出报告」生成</small></span>
          </button>
          <button class="quick-item" data-go="baseinfo">
            <span class="quick-ico">🗂️</span>
            <span><b>维护基础信息</b><small>管理项目、楼栋和系统清单</small></span>
          </button>
        </div>
      </div>

      <h2 class="section">各月明细 <span class="section-sub">共 ${months.length} 个月 · 点某一行直接去那个月补录</span></h2>
      <div class="table-wrap">
        <table class="tbl">
          <tr><th>月份</th><th>已录楼栋</th><th>未录楼栋</th><th>异常条数</th><th>照片</th></tr>
          ${stats.slice().reverse().map(s => {
            const miss = Math.max(0, s.active.length - s.n);
            return `<tr class="row-link" data-month="${esc(s.m)}" title="点这行去 ${esc(s.m)} 的消防维保记录">
              <td>${esc(s.m)}</td>
              <td>${s.n} / ${s.active.length}</td>
              <td>${miss ? `<b class="txt-warn">${miss}</b>` : '—'}</td>
              <td>${s.abn}</td>
              <td>${s.photos}</td></tr>`;
          }).join('')}
        </table>
      </div>
    ` : `<div class="alert info">该项目还没有任何实测记录，点击上方「开始录入实测」。</div>`}
  `;
  $('#goFire').onclick = () => go('fire');
  // 各月明细整行可点：直接切到消防页的那个月，省得自己再选一次月份。
  document.querySelectorAll('tr.row-link[data-month]').forEach(tr => {
    tr.onclick = async () => {
      S.month = tr.dataset.month;
      S.monthPicked = true;
      await go('fire');
    };
  });
  document.querySelectorAll('[data-go]').forEach(el => {
    el.onclick = async () => {
      await go(el.dataset.go);
      if (!el.dataset.export) return;
      // render() 是异步的：等消防页的导出按钮真正出现、且本月有记录再打开弹窗。
      for (let i = 0; i < 30; i++) {
        const b = $('#exportBtn');
        if (b) { if (!b.disabled) doExport(); return; }
        await new Promise((r) => setTimeout(r, 100));
      }
    };
  });
}

// ==================== 消防维保页 ====================
function monthOptions(months) {
  const now = new Date();
  const cur = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
  const set = new Set([...months, cur]);
  return Array.from(set).sort().reverse();
}

/// 按月忽略名单：项目「忽略楼栋」/ 承租基础「忽略单位」。
/// 只影响该月统计和导出，不动任何记录；恢复后立即回到正常口径。
function ignoredNamesFor(obj, field, month) {
  const list = obj && obj[field] && obj[field][month];
  return Array.isArray(list) ? list.map(x => String(x || '').trim()).filter(Boolean) : [];
}

async function renderFire(main, renderSeq) {
  if (!S.projects.length) {
    main.innerHTML = `<div class="page-head sticky-head"><div class="page-bar-left"><h1 class="page-title">${uiIco('flame')} 消防维保实测记录</h1></div></div>
      <div class="alert info">还没有项目。请先到「🗂️ 基础信息管理」创建项目。</div>`;
    return;
  }
  if (!S.project || !S.projects.includes(S.project)) S.project = S.projects[0];
  // 月份列表与项目详情并行拉取；拿到月份确定 S.month 后再拉当月记录。
  const [monthsResp, projResp] = await Promise.all([
    api(`/api/months?project=${encodeURIComponent(S.project)}`),
    api(`/api/project?name=${encodeURIComponent(S.project)}`),
  ]);
  if (renderSeq !== _renderSeq) return;
  if (!monthsResp.ok) {
    showLoadError(main, '🧯 消防维保实测记录', '读取月份失败', monthsResp);
    return;
  }
  const months = monthsResp.data || [];
  const opts = monthOptions(months);
  // 默认停在“最近一个有记录的月份”，而不是空白的当前月；
  // 如果用户在本会话里手动选过（比如想录新月份），则尊重用户选择。
  const latestWithData = months.length ? months[months.length - 1] : '';
  if (!opts.includes(S.month) || (!S.monthPicked && latestWithData && !months.includes(S.month))) {
    S.month = latestWithData || opts[0];
  }
  if (!projResp.ok) {
    showLoadError(main, '🧯 消防维保实测记录', '读取项目失败', projResp);
    return;
  }
  const proj = projResp.data || {};
  const buildings = proj['楼栋'] || [];

  if (S.editing) {
    await renderEditor(main, proj, buildings);
    return;
  }

  const recResp = await api(`/api/records?project=${encodeURIComponent(S.project)}&month=${encodeURIComponent(S.month)}`);
  if (renderSeq !== _renderSeq) return;
  if (!recResp.ok) {
    showLoadError(main, '🧯 消防维保实测记录', `读取 ${S.month} 记录失败`, recResp);
    return;
  }
  S.records = recResp.data || {};
  // 从台账「去实测记录修改」跳进来：直接打开对应楼栋的编辑态。
  if (S.pendingFireEdit && S.pendingFireEdit.month === S.month) {
    const target = S.pendingFireEdit.building;
    S.pendingFireEdit = null;
    S.editing = { building: target, draft: S.records[target] || null, isNew: !S.records[target] };
    await render();
    return;
  }
  // 该月忽略的楼栋不参与进度、列表和导出；记录本身照常留在磁盘上。
  const ignoredBld = ignoredNamesFor(proj, '忽略楼栋', S.month)
    .filter(n => buildings.some(b => b['名称'] === n) || !!S.records[n]);
  const ignoredBldSet = new Set(ignoredBld);
  const activeBuildings = buildings.filter(b => !ignoredBldSet.has(b['名称']));
  const order = buildings.map(b => b['名称']);
  // 配置里已经没有、但记录里还在的楼栋（基础信息里删过楼栋）。它们不在“已录 x/y”的进度里，
  // 但导出时会追加到末尾——必须让用户看得见，否则报告里会凭空多出一栋楼。
  const orphanNames = Object.keys(S.records).filter(n => !order.includes(n) && !ignoredBldSet.has(n));
  const recNames = Object.keys(S.records)
    .filter(n => !ignoredBldSet.has(n))
    .sort((a, b) => {
      const ia = order.indexOf(a), ib = order.indexOf(b);
      // 配置里没有的遗留楼栋排在末尾，彼此之间也按名称排
      if (ia < 0 && ib < 0) return nameCmp(a, b);
      return (ia < 0 ? 999 : ia) - (ib < 0 ? 999 : ib);
    });
  // 进度只按配置里、且本月未忽略的楼栋算（删除楼栋后残留的旧记录不算“已录”，否则会超过 100%）
  const doneCount = activeBuildings.filter(b => S.records[b['名称']]).length;
  const leftBuildings = activeBuildings.filter(b => !S.records[b['名称']]).map(b => b['名称']);

  main.innerHTML = `
    <div class="page-head sticky-head" title="逐楼栋录入日期、照片和系统状态；修改请点每行「编辑」。">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('flame')} 消防维保实测记录</h1>
        <span class="page-bar-summary" id="fInlineStat">已录 ${doneCount}/${activeBuildings.length} 栋 · 进度 ${activeBuildings.length ? Math.round(doneCount / activeBuildings.length * 100) : 0}%</span>
      </div>
      <div class="page-actions">
        <label class="field-inline"><span class="muted">月份</span>
          <select class="inp bar-sel-month" id="monthSel">
            ${opts.map(m => `<option value="${esc(m)}" ${m === S.month ? 'selected' : ''}>${esc(m)}</option>`).join('')}
          </select>
        </label>
        <label class="field-inline" title="导出 Word 报告的内容范围"><span class="muted">内容</span>
          <select class="inp bar-sel-sec" id="secSel">
            <option value="all">全套</option>
            <option value="summary">仅汇总</option>
            <option value="detail">仅明细</option>
          </select>
        </label>
        <button class="btn primary" id="exportBtn">${uiIco('doc')}导出 Word</button>
        <button class="btn" id="addBld">${uiIco('plus')}新增楼栋实测</button>
      </div>
    </div>

    ${statsBarHtml([
      { k: '楼栋总数', v: activeBuildings.length },
      { k: '已录入', v: `<span id="fMetricDone">${doneCount}</span>`, cls: 'is-ok' },
      { k: '未录入', v: `<span id="fMetricLeft">${activeBuildings.length - doneCount}</span>`, cls: 'is-warn' },
      ...(ignoredBld.length ? [{ k: '已忽略', v: `<span id="fMetricIgnored">${ignoredBld.length}</span>` }] : []),
      { k: '录入进度', v: `<span id="fMetricPct">${activeBuildings.length ? Math.round(doneCount / activeBuildings.length * 100) : 0}%</span>` },
    ])}

    ${leftBuildings.length ? `<div class="alert warn fire-missing-alert">
      <div class="fire-missing-head">⚠️ 还有 ${leftBuildings.length} 栋未录入<span class="muted">（点「忽略」后本月不再统计，记录和照片都保留，可随时恢复）</span></div>
      <div class="missing-bld-list">${leftBuildings.map(n => `<span class="missing-bld"><span class="missing-bld-name">${esc(n)}</span><button type="button" class="btn sm ignore-inline" data-ignorebld="${esc(n)}" title="只在 ${esc(S.month)} 月不统计这栋楼，记录和照片不受影响，可随时恢复">忽略</button></span>`).join('')}</div>
    </div>` : ''}
    ${ignoredBld.length ? `<div class="alert info ignore-panel">
      <div class="ignore-panel-head">🗂️ ${esc(S.month)} 已忽略 ${ignoredBld.length} 栋<span class="muted">（不参与进度统计和报告导出，可随时恢复）</span></div>
      <div class="ignore-chips">${ignoredBld.map(n => `<span class="ignore-chip">${esc(n)}${S.records[n] ? '<span class="muted">（已有记录）</span>' : ''}<button type="button" class="btn sm" data-unignorebld="${esc(n)}">恢复</button></span>`).join('')}</div>
    </div>` : ''}
    ${recNames.length === 0 ? (ignoredBld.length
      ? '<div class="alert info">本月可统计的楼栋都已忽略；恢复后记录会重新显示，记录和照片一直保留。</div>'
      : (leftBuildings.length ? '' : '<div class="alert info">本月还没有录入记录，点击右上角「新增楼栋实测」开始。</div>')) : ''}
    ${orphanNames.length ? `<div class="alert info">ℹ️ ${orphanNames.map(esc).join('、')} 已从楼栋名单移除（只影响以后新录入，不会再选到它）；它在本月的记录和照片<b>原样保留</b>，导出报告照常包含（排在末尾）。确认不要这份记录就点下方「删除」。</div>` : ''}
    ${(() => {
      if (!recNames.length) return '';
      // 通用筛选：与隐患台账同一套（搜索 + 漏斗 + 排序）。
      const allRows = recNames.map((name) => {
        const rec = S.records[name] || {};
        const sys = rec['系统'] || [];
        const abn = sys.filter(s => s['状态'] !== '正常').length;
        return {
          name,
          '楼栋': name,
          '检查日期': rec['日期'] || '',
          '补测': (Array.isArray(rec['补测日期']) && rec['补测日期'].filter(Boolean).length) ? '有补测' : '',
          '照片': (rec['_photos'] || []).length,
          '系统情况': abn ? `${abn} 个系统异常` : (sys.length ? '全部系统正常' : '未登记系统'),
          _wtText: [name, rec['日期'] || '', sys.map(s => s['名称'] || '').join(' ')].join(' '),
        };
      });
      if (!S.fireTable) S.fireTable = { search: '', filters: {}, sort: { key: '楼栋', dir: 'asc' } };
      const st = S.fireTable;
      wtLoadState('fire', st);
      st.fields = [
        { key: '楼栋', label: '楼栋' },
        { key: '检查日期', label: '检查日期', date: true },
        { key: '补测', label: '补测' },
        { key: '照片', label: '照片' },
        { key: '系统情况', label: '系统情况' },
      ];
      st.allRows = allRows;
      st.defaultSortKey = '楼栋'; st.defaultSortDir = 'asc';
      st.defaultSortHint = '默认按楼栋名称排序';
      const filtered = wtFilterRows(allRows, st);
      const shown = filtered.map(r => r.name);
      const sortNames = (names) => {
        // 与资源管理器一致的楼栋顺序（数字按数值），筛选/排序后再恢复该顺序。
        return names.slice().sort((a, b) => {
          const ia = parseInt(a, 10), ib = parseInt(b, 10);
          if (!isNaN(ia) && !isNaN(ib) && ia !== ib) return ia - ib;
          if (ia >= 0 !== ib >= 0) return ia >= 0 ? -1 : 1;
          if (ia >= 0) return a.length - b.length || a.localeCompare(b, 'zh');
          return nameCmp(a, b);
        });
      };
      const shownNames = (st.search || Object.keys(st.filters).length || !(st.sort.key === '楼栋' && st.sort.dir === 'asc'))
        ? shown : sortNames(shown);
      const orphanSet = new Set(orphanNames);
      S._fireShown = shownNames;
      return wtToolbarHtml(st, shownNames.length, allRows.length, '搜索楼栋、日期、系统…（可用首字母）', 'fire') +
        `<div class="table-wrap work-table-wrap" id="bldList">
      <table class="tbl work-tbl">
        <colgroup>
          <col style="width:180px"><col style="width:130px"><col style="width:80px">
          <col class="work-col-photos" style="width:80px"><col style="width:170px"><col style="width:190px">
        </colgroup>
        <thead><tr>
          ${wtHeadCells(st, [
            { key: '楼栋', label: '楼栋' },
            { key: '检查日期', label: '检查日期' },
            { key: '补测', label: '补测' },
            { key: '照片', label: '照片', cls: 'work-photos' },
            { key: '系统情况', label: '系统情况' },
            { label: '操作', cls: 'work-ops-col' },
          ])}
        </tr></thead>
        <tbody>${shownNames.length
          ? shownNames.map(name => bldRow(name, S.records[name], orphanSet.has(name))).join('')
          : `<tr><td colspan="99" class="ledger-empty">没有符合当前筛选条件的楼栋。可点上方「清除全部筛选」后再看。</td></tr>`}</tbody>
      </table>
    </div>`;
    })()}
  `;

  // 通用筛选交互（搜索框 + 漏斗 + 清除 chip）
  wtBind(main, S.fireTable || { filters: {} }, 'fire', () => renderFire(main));
  $('#monthSel').onchange = (e) => { S.month = e.target.value; S.monthPicked = true; saveState(); render(); };
  $('#addBld').onclick = () => {
    const left = activeBuildings.filter(b => !S.records[b['名称']]);
    if (!left.length) {
      toast(ignoredBld.length
        ? '本月可统计的楼栋都已录入（其余已忽略），可在上方忽略列表恢复'
        : '本月所有楼栋都已录入，请从上方列表点 ✏️ 编辑', true);
      return;
    }
    S.editing = { building: left[0]['名称'], draft: null, isNew: true };
    render();
  };
  const setBuildingIgnored = async (name, ignored) => {
    const r = await api('/api/ignore/set', {
      project: S.project, month: S.month, kind: 'building', name, ignored,
    });
    if (!r.ok) { toast(r.error || '操作失败', true); return; }
    toast(ignored ? `已忽略「${name}」（仅 ${S.month} 月）` : `已恢复「${name}」`);
    render();
  };
  main.querySelectorAll('[data-ignorebld]').forEach(el => {
    el.onclick = async () => {
      el.disabled = true;
      await setBuildingIgnored(el.dataset.ignorebld, true);
    };
  });
  main.querySelectorAll('[data-unignorebld]').forEach(el => {
    el.onclick = async () => {
      el.disabled = true;
      await setBuildingIgnored(el.dataset.unignorebld, false);
    };
  });
  document.querySelectorAll('[data-edit]').forEach(el => {
    el.onclick = () => {
      const name = el.dataset.edit;
      S.editing = { building: name, draft: S.records[name], isNew: false };
      render();
    };
  });
  document.querySelectorAll('[data-view]').forEach(el => {
    el.onclick = () => openFireRecordView(el.dataset.view);
  });
  document.querySelectorAll('[data-del]').forEach(el => {
    el.onclick = async () => {
      const name = el.dataset.del;
      const n = ((S.records[name] || {})._photos || []).length;
      const photoNote = n ? ` 该楼栋本月已归档的 ${n} 张照片不会被删除；如需一并删除，请先进入「编辑」用「清空本楼栋照片」。` : '';
      if (!(await askConfirm(`确定删除「${name}」的实测记录？${photoNote}`, { okText: '删除', danger: true }))) return;
      const r = await api('/api/record/delete', { project: S.project, month: S.month, building: name });
      if (r.ok) { flash('已删除'); render(); } else toast(r.error, true);
    };
  });
  const exportBtn = $('#exportBtn');
  if (exportBtn) exportBtn.onclick = () => doExport();
}

function bldRow(name, rec, orphan = false) {
  const sys = rec['系统'] || [];
  const abnCount = sys.filter(s => s['状态'] !== '正常').length;
  const photos = (rec['_photos'] || []).length;
  const extras = Array.isArray(rec['补测日期']) ? rec['补测日期'].filter(Boolean) : [];
  const dateMain = rec['日期'] ? esc(rec['日期']) : '<span class="muted">未填</span>';
  const extraCell = extras.length
    ? `<span class="pill pill-muted" title="${esc(extras.join('、'))}">+${extras.length}</span>`
    : '<span class="muted">—</span>';
  // 只显数量与状态，异常系统名明细点「查看」看。
  const sysText = sys.length
    ? (abnCount ? `<span class="work-sys-bad">${abnCount} 个系统异常</span>` : '<span class="work-sys-ok">全部系统正常</span>')
    : '<span class="muted">未登记系统</span>';
  const orphanTag = orphan
    ? ' <span class="pill pill-muted" title="已从楼栋名单移除，只影响以后新录入；本月记录和照片原样保留，导出照常包含">已从名单移除</span>'
    : '';
  // 和承租单位列表同一套最左侧状态条：红＝有系统异常，绿＝全部正常，灰＝未登记系统。
  const statusClass = abnCount ? 'is-bad' : (sys.length ? 'is-ok' : 'is-unchecked');
  return `<tr class="work-row ${statusClass} ${orphan ? 'is-orphan' : ''}" data-bld="${esc(name)}">
    <td class="work-name"><span class="work-idx">🏢</span>${esc(name)}${orphanTag}</td>
    <td>${dateMain}</td>
    <td>${extraCell}</td>
    <td><span class="work-photos">📷 ${photos}</span></td>
    <td>${sysText}</td>
    <td class="work-ops">
      <button class="btn sm" data-view="${esc(name)}">查看</button>
      <button class="btn sm" data-edit="${esc(name)}">编辑</button>
      <button class="btn sm danger" data-del="${esc(name)}">删除</button>
    </td>
  </tr>`;
}

/// 楼栋实测记录的只读详情。样式与隐患台账的「查看」保持一致。
function openFireRecordView(name) {
  const rec = S.records[name] || {};
  const sys = Array.isArray(rec['系统']) ? rec['系统'] : [];
  const photos = Array.isArray(rec['_photos']) ? rec['_photos'] : [];
  const extras = Array.isArray(rec['补测日期']) ? rec['补测日期'].filter(Boolean) : [];
  const anomalies = [];
  sys.forEach((s) => {
    (s['异常'] || []).forEach((a) => {
      const text = String(a['类型'] || a['描述'] || '').trim();
      if (text) anomalies.push({ system: s['名称'] || '', text });
    });
  });
  const sysHtml = sys.length
    ? sys.map((s) => {
      const list = (s['异常'] || []).map((a) => String(a['类型'] || a['描述'] || '').trim()).filter(Boolean);
      const ok = list.length === 0;
      return `<div class="detail-sys-row ${ok ? 'is-ok' : 'is-bad'}">
        <div class="detail-sys-name">${esc(s['名称'] || '')}</div>
        <span class="pill ${ok ? 'pill-ok' : 'pill-warn'}">${ok ? '正常' : `异常 ${list.length} 项`}</span>
        ${list.length ? `<ul class="detail-anomalies">${list.map((x) => `<li>${esc(x)}</li>`).join('')}</ul>` : ''}
      </div>`;
    }).join('')
    : '<div class="muted">这条记录还没有登记系统。</div>';
  showModal(`<div class="detail-view">
    <div class="detail-head">
      <div>
        <h3>楼栋实测记录</h3>
        <div class="muted">${esc(name)} · ${esc(S.month)}</div>
      </div>
      <div class="detail-head-state">
        ${anomalies.length ? `<span class="pill pill-warn">${anomalies.length} 条异常</span>` : '<span class="pill pill-ok">全部正常</span>'}
      </div>
    </div>
    <div class="detail-grid">
      ${ledgerDetailRow('检查日期', esc(rec['日期'] || '未填'))}
      ${ledgerDetailRow('补测日期', extras.length ? esc(extras.join('、')) : '')}
      ${ledgerDetailRow('现场照片', `${photos.length} 张`)}
      ${ledgerDetailRow('系统数', `${sys.length} 个`)}
    </div>
    <div class="detail-section-title">系统与异常</div>
    <div class="detail-sys-list">${sysHtml}</div>
    ${photos.length ? `<div class="detail-section-title">现场照片</div>
      <div class="photo-grid detail-photos">${photos.map((f, i) => `<div class="photo-item fv-lb-item" data-fv-lb="${i}"><img class="plb-zoomable" title="点击放大查看" loading="lazy" src="/thumb/${encodeURIComponent(S.project)}/${encodeURIComponent(S.month)}/${encodeURIComponent(name)}/${encodeURIComponent(f)}"></div>`).join('')}</div>` : ''}
    <div class="toolbar" style="margin-top:14px">
      <div class="spacer"></div>
      <button type="button" class="btn" id="fvClose">关闭</button>
      <button type="button" class="btn primary" id="fvEdit">✏️ 编辑</button>
    </div>
  </div>`);
  $('#modalBox').querySelectorAll('[data-fv-lb]').forEach((el) => {
    el.onclick = () => {
      const start = Number(el.dataset.fvLb) || 0;
      const items = photos.map((f) => ({
        src: photoThumbSrc(`/photo/${encodeURIComponent(S.project)}/${encodeURIComponent(S.month)}/${encodeURIComponent(name)}/${encodeURIComponent(f)}`),
        name: f,
        caption: `楼栋：${name} · 月份：${S.month}`,
      }));
      openPhotoLightbox(items, start);
    };
  });
  $('#fvClose').onclick = closeModal;
  $('#fvEdit').onclick = () => {
    closeModal();
    S.editing = { building: name, draft: rec, isNew: false };
    render();
  };
}

/// 导出中心与消防页共用：不再依赖页面上的下拉框，直接按传入的项目/月份生成。
/// 导出前检查：这个月还有哪些「已配置、没被忽略」的楼栋没录。
/// 返回 null 表示读取失败（不拦着用户导出），空数组表示录齐了。
async function fireMissingFor(project, month) {
  const [pr, rr] = await Promise.all([
    api(`/api/project?name=${encodeURIComponent(project)}`),
    api(`/api/records?project=${encodeURIComponent(project)}&month=${encodeURIComponent(month)}`),
  ]);
  if (!pr.ok || !pr.data) return null;
  const proj = pr.data;
  const recs = rr.ok ? (rr.data || {}) : {};
  const ignored = new Set(ignoredNamesFor(proj, '忽略楼栋', month));
  return (proj['楼栋'] || [])
    .map(b => b['名称'])
    .filter(n => n && !ignored.has(n) && !recs[n]);
}

function openFireWordExport(project, month, months, sec) {
  const secMap = { all: null, summary: ['summary', 'overview'], detail: ['detail', 'photos'] };
  const secLabel = { all: '全套（汇总 + 总览 + 明细 + 照片）', summary: '仅汇总', detail: '仅明细（含照片）' };
  const opts = (months && months.length ? months : [month]).filter(Boolean);
  const presetSec = sec || 'all';
  openExportDialog({
    icon: '📄',
    title: '导出消防维保 Word 报告',
    exportKind: 'fire-word',
    summary: `项目：${esc(project || '')}`,
    kind: 'docx',
    optionsHtml: `<div class="export-opts">
      <label class="field">月份
        <select class="inp" id="expMonth">${opts.map((m) => `<option value="${esc(m)}" ${m === month ? 'selected' : ''}>${esc(m)}</option>`).join('')}</select>
      </label>
      <label class="field">内容
        <select class="inp" id="expSec">${Object.entries(secLabel).map(([v, t]) => `<option value="${v}" ${v === presetSec ? 'selected' : ''}>${esc(t)}</option>`).join('')}</select>
      </label>
    </div>
    <div id="expWarn" class="alert warn hidden" style="margin:10px 0 0"></div>`,
    prepare: async () => {
      const m = $('#expMonth').value;
      // 没录齐时不偷偷导：先告诉用户缺哪几栋，让他自己决定「照样导出」还是「去补录」。
      const miss = await fireMissingFor(project, m);
      if (miss && miss.length) {
        const goAnyway = await askConfirm(
          `${m} 还有 ${miss.length} 栋没录：${miss.join('、')}。\n\n照样导出的话，报告里不会有这几栋。`,
          { title: '这个月还没录完', okText: '照样导出', cancelText: '去补录' }
        );
        if (!goAnyway) {
          // 选「去补录」：关掉导出弹窗，直接切到消防页这个月。
          closeModal();
          S.month = m;
          S.monthPicked = true;
          await go('fire');
          return false;
        }
      }
      return { month: m, sections: secMap[$('#expSec').value] };
    },
    run: (task, p) => api('/api/export/word', { project, month: p.month, sections: p.sections, task }),
  });
  // 弹窗里实时提示缺哪几栋：换月份也跟着刷新。
  const syncWarn = async () => {
    const m = $('#expMonth')?.value || month;
    const miss = await fireMissingFor(project, m);
    const box = $('#expWarn');
    if (!box) return;
    if (!miss || !miss.length) {
      box.classList.add('hidden');
      box.innerHTML = '';
      return;
    }
    box.classList.remove('hidden');
    box.innerHTML = `⚠️ <b>${esc(m)}</b> 还有 <b>${miss.length}</b> 栋没录：${miss.map(esc).join('、')}。现在导出的话，报告里不会有这几栋。`;
  };
  const monthSel = $('#expMonth');
  if (monthSel) monthSel.onchange = syncWarn;
  syncWarn();
}

/// 消防页原导出按钮：沿用页面上的月份/内容选择作为默认值。
async function doExport() {
  if (!S.project) return;
  const months = Array.from($('#monthSel')?.options || []).map((o) => o.value);
  const sec = $('#secSel')?.value || 'all';
  openFireWordExport(S.project, S.month, months, sec);
}

// ==================== 编辑楼栋 ====================
async function renderEditor(main, proj, buildings) {
  const editing = S.editing.building;
  const isNew = !!S.editing.isNew || editing === '__new__';
  const names = buildings.map(b => b['名称']);
  const bname = (isNew && (!editing || editing === '__new__')) ? (names[0] || '') : (editing || names[0] || '');
  if (!bname) {
    main.innerHTML = `<h1 class="page-title">📝 楼栋实测录入</h1>
      <div class="alert err">该项目还没有配置楼栋，请先到「🗂️ 基础信息管理」添加楼栋。</div>`;
    return;
  }
  const draft = isNew ? {} : (S.editing.draft || S.records[bname] || {});
  // 未保存标记：加了/改了异常项、动了日期或补测日期就算脏数据，
  // 离开录入页前提醒一次，避免辛苦录的条目被「返回/切换楼栋」静默丢掉。
  S.editorDirty = false;
  // 补测日期：一次没测完、过几天又去补测的记录有多个实测日期。
  // 「日期」仍是主日期（首次），「补测日期」是追加的日期列表；老记录没有这个字段就是没有补测。
  const extraDates = Array.isArray(draft['补测日期']) ? draft['补测日期'].filter(d => typeof d === 'string' && d) : [];
  // 楼栋下拉以名单为准；编辑“已从名单移除”的楼栋时，把它补进下拉，否则下拉会显示错误的名字
  const selNames = names.includes(bname) ? names : [bname, ...names];
  const binfo = buildings.find(b => b['名称'] === bname) || { 系统: [] };
  // 系统清单 = 配置的系统 + 固定的「其他」：不属于任何系统的隐患（如外墙、
  // 院区道路、非消防设施旁的杂物等）录到这里。「其他」不出现在基础信息配置里，
  // 保存时随记录一起写入；没登记异常时它就是正常，不产生噪音。
  const OTHER_SYS = '其他';
  // 编辑已有记录时，系统清单**只认记录里当时存下来的那份**，不再拿当前楼栋配置兜底。
  // 原因：基础信息里删掉/改名一个系统后，如果还用当前配置渲染历史月份的编辑页，
  // 记录里那个系统（连同它下面挂的异常条目）会从页面上消失，一点保存就真的丢了。
  // 每个月报告导出时读的也是记录里的系统，两边保持一致。
  // 只有「新建」记录（记录里还没有系统）时才用当前配置。
  const recSystems = Array.isArray(draft['系统']) ? draft['系统'] : null;
  const cfgSystems = (recSystems && recSystems.length)
    ? recSystems
    : (isNew ? (binfo['系统'] || []) : (recSystems || []));
  const systems = cfgSystems.some(s => s['名称'] === OTHER_SYS)
    ? cfgSystems
    : [...cfgSystems, { '名称': OTHER_SYS, '状态': '正常', '异常': [] }];
  const photos = draft['_photos'] || [];
  const firePhotoCardHtml = (f) => `
          <div class="photo-item" data-photo="${esc(f)}">
            <img class="plb-zoomable" title="点击放大查看" src="${photoThumbSrc(`/thumb/${encodeURIComponent(S.project)}/${encodeURIComponent(S.month)}/${encodeURIComponent(bname)}/${encodeURIComponent(f)}`)}" loading="lazy">
            <div class="cap"><span class="photo-cap-name" title="${esc(f)}">${esc(f.length > 18 ? f.slice(0, 18) + '…' : f)}</span>
              <span class="photo-cap-actions">
                <button type="button" data-rotphoto="left" data-photo-file="${esc(f)}" title="向左旋转90°" aria-label="向左旋转90°">↺</button>
                <button type="button" data-rotphoto="right" data-photo-file="${esc(f)}" title="向右旋转90°" aria-label="向右旋转90°">↻</button>
                <button type="button" data-delphoto="${esc(f)}" title="删除" aria-label="删除这张照片">🗑️</button>
              </span></div>
          </div>`;
  // 用本地日期：toISOString() 是 UTC，东八区凌晨会变成前一天
  const now = new Date();
  const today = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}-${String(now.getDate()).padStart(2, '0')}`;

  main.innerHTML = `
    <div class="page-head sticky-head" title="逐楼栋录入日期、照片和系统状态">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('edit')} 楼栋实测录入</h1>
        <span class="page-bar-summary">${esc(bname)} · ${esc(S.month)}</span>
      </div>
      <div class="page-actions">
        <button class="btn" id="cancelTop">返回列表</button>
      </div>
    </div>

    <div class="card">
      <div class="grid2">
        <div>
          <label class="field">楼栋<select class="inp" id="bldSel" ${isNew ? '' : 'disabled'}>
            ${selNames.map(n => `<option value="${esc(n)}" ${n === bname ? 'selected' : ''}>${esc(n)}${S.records[n] ? '（已录）' : ''}${names.includes(n) ? '' : '（已从名单移除）'}</option>`).join('')}
          </select></label>
          ${isNew ? '<div class="muted" style="margin-top:6px">切换楼栋会载入该楼栋的系统配置；已录楼栋会自动进入编辑模式。</div>' : ''}
        </div>
        <div>
          <label class="field">实测日期<input type="date" id="dateInput" class="inp" value="${esc(draft['日期'] || today)}"></label>
          <div id="extraDatesBox" class="extra-dates" style="margin-top:6px">
            ${extraDates.map((d, i) => `
              <span class="extra-date-chip">📅 ${esc(d)} <button type="button" data-rmextra="${i}" title="删除这个补测日期" aria-label="删除这个补测日期">✕</button></span>`).join('')}
          </div>
          <div style="margin-top:6px;display:flex;gap:6px;align-items:center">
            <input type="date" id="extraDateInput" style="width:auto">
            <button type="button" class="btn sm" id="addExtraDate">➕ 添加补测日期</button>
          </div>
          <div class="muted" style="margin-top:4px">一次没测完、过几天补测的，把补测那天也加上；报告里会一起显示。</div>
        </div>
      </div>
      <div class="muted" style="margin-top:8px" title="系统清单在录入时随记录一起保存，之后改基础信息不影响已录月份；导出报告以记录里存的为准">系统：<span id="sysNamesLine">${systems.map(s => esc(s['名称'])).join('、') || '（该楼栋未配置系统）'}</span>${!isNew && recSystems && recSystems.length ? '　<span class="muted">（本月录入时的系统清单）</span>' : ''}</div>
    </div>

    <h2 class="section">现场照片 <span class="section-sub" id="photoCount">已归档 ${photos.length} 张</span>
      <button type="button" class="btn sm danger" id="clearFirePhotos" ${photos.length ? '' : 'disabled'} title="删除本月本楼栋的全部照片（不影响其他楼栋、其他月份）">🗑️ 清空本楼栋照片</button>
    </h2>
    <div class="card">
      <div class="photo-uploader">
        <input type="file" id="photoFiles" multiple accept=".jpg,.jpeg,.png,.bmp" class="photo-file-input">
        <div class="photo-dropzone" id="firePhotoDrop" tabindex="0" role="button" aria-label="点击选择照片，或把照片拖到这里（仅支持 JPG、PNG、BMP 照片）">
          <span class="photo-drop-icon">📷</span>
          <span class="photo-drop-main"><b>点击选择照片，或把照片拖到这里</b><span class="muted">（支持 JPG、PNG、BMP；视频请去「每日消防巡检」）</span></span>
        </div>
        <div class="photo-upload-actions">
          <button type="button" class="btn" id="pasteFirePhotos">📋 粘贴照片</button>
          <button type="button" class="btn" id="linkDailyFirePhotos" title="从每日消防巡检已录入的照片里勾选一部分关联到本楼栋">🗂️ 从每日巡检选</button>
          <span class="photo-paste-hint" id="firePasteHint">${PHOTO_PASTE_HINT}</span>
        </div>
      </div>
      <div class="photo-grid" id="photoGrid">
        ${photos.map(firePhotoCardHtml).join('')}
      </div>
    </div>

    <h2 class="section">系统状态确认 <span class="section-sub">展开录入异常项；录了异常就是异常系统，没录就是正常</span>
      <button type="button" class="btn sm" id="manageSystems" style="margin-left:10px">⚙️ 管理系统</button>
    </h2>
    <div id="sysArea"></div>

    <div class="toolbar editor-actions">
      <button class="btn primary" id="saveBtn" style="flex:1">💾 保存本楼栋实测</button>
      <button class="btn" id="cancelBottom" style="flex:1">↩️ 取消返回</button>
    </div>
    <div id="editorMsg"></div>
  `;

  // 状态：systems 副本。_open 控制面板展开/收起；
  // 有没有异常只看「异常」数组——不再有勾选框，也就没有“勾一下全没了”的风险。
  // _editingIdx：正在行内编辑的异常条目下标（-1 = 无）。
  const state = systems.map(s => ({
    名称: s['名称'],
    异常: (s['异常'] || []).map(a => ({ ...a })),
    正常: (s['异常'] || []).length === 0,
    _open: (s['异常'] || []).length > 0,
    _editingIdx: -1,
    _desc: '',   // 录入中的异常项描述
  }));

  // 自动草稿：输入停手半秒就存本机（localStorage），切楼栋、切月份、
  // 意外关窗都不会白填；下次进入有明显提示可恢复，不偷偷覆盖已保存记录。
  const fireDraftKey = `${DRAFT_PREFIX}fire::${S.project}::${S.month}::${bname}`;
  let extraDatesLive = [...extraDates];
  let fireDraftTimer = null;
  // 闭包记住最近已知日期：关弹窗/切楼栋 DOM 移除后 flush 也绝不回退成 '' 覆盖好草稿。
  let lastDraftDate = ($('#dateInput') && $('#dateInput').value) || today || '';
  const fireEditorOwnsDom = () => !!(S.page === 'fire' && S.editing && S.editing.building === bname && $('#dateInput'));
  const snapshotFireDraft = () => {
    const dateEl = fireEditorOwnsDom() ? $('#dateInput') : null;
    return {
      date: (dateEl && dateEl.value) || lastDraftDate || '',
      extraDates: extraDatesLive.slice(),
      systems: state.map((s) => ({ 名称: s.名称, 异常: s.异常.map((a) => ({ ...a })) })),
      descs: state.map((s) => s._desc || ''),
    };
  };
  // 刚打开时的「已保存基线」快照：草稿只有跟它不一样才算真正的未保存改动。
  const baselineSnap = snapshotFireDraft();
  const sameFireSnap = (a, b) => {
    const norm = (d) => {
      const o = d || {};
      return {
        date: String(o.date || '').trim(),
        extraDates: (Array.isArray(o.extraDates) ? o.extraDates : []).map(x => String(x || '').trim()).filter(Boolean).slice().sort(),
        systems: (Array.isArray(o.systems) ? o.systems : []).map(s => ({
          n: String((s && s['名称']) || ''),
          f: (Array.isArray(s && s.异常) ? s.异常 : []).map(x => String((x && (x['描述'] || x['类型'])) || '').trim()).filter(Boolean),
        })),
        descs: (Array.isArray(o.descs) ? o.descs : []).map(x => String(x || '').trim()),
      };
    };
    return JSON.stringify(norm(a)) === JSON.stringify(norm(b));
  };
  const flushFireDraft = () => {
    clearTimeout(fireDraftTimer);
    fireDraftTimer = null;
    // 防误弹：内容与已保存记录一致（含用户改回原样、仅点取消/切页触发的自动 flush）时
    // 主动清掉残留草稿，绝不往 localStorage 写「伪草稿」。
    if (sameFireSnap(snapshotFireDraft(), baselineSnap)) {
      clearDraftKey(fireDraftKey);
      return;
    }
    saveDraftJson(fireDraftKey, snapshotFireDraft());
  };
  const markFireDirty = () => {
    S.editorDirty = true;
    clearTimeout(fireDraftTimer);
    fireDraftTimer = setTimeout(flushFireDraft, 500);
  };

  // 录入行：直接手写异常项描述 → 确认添加。
  // 和承租单位问题项、台账新增同一套：可整段粘贴，按换行/分号/顿号/逗号
  // 实时拆分成多条并在下方预览，确认后一次加入。
  // 设备层已移除：报告直接显示「系统：问题」，不再选设备/类型/楼层/位置。
  function entryRowHtml(si) {
    const s = state[si];
    return `
      <label class="field">异常项描述（必填，可整段粘贴，自动拆分）</label>
      <div class="entry-line">
        <div class="entry-grow">
          <textarea class="inp fire-abn-input" data-desc="${si}" rows="2" maxlength="4000" placeholder="写清具体问题，如：3F 东侧走廊消火栓箱门无法打开；多条可用换行、分号、顿号或逗号分开">${esc(s._desc)}</textarea>
          <div class="problem-split-preview" data-preview="${si}">${tenantProblemPreviewHtml(s._desc)}</div>
        </div>
        <button type="button" class="btn primary entry-add" data-addabn="${si}">✔ 确认添加异常项</button>
      </div>`;
  }

  // 重绘录入区前，先把已写的描述收进 state，避免重绘后丢失
  function snapshotEntry(si) {
    const area = $('#sysArea');
    const s = state[si];
    const desc = area.querySelector(`[data-desc="${si}"]`);
    if (desc) s._desc = desc.value;
  }

  // 异常条目行：展示态 / 编辑态
  function anomalyRowHtml(s, si, a, ai) {
    if (s._editingIdx === ai) {
      // 编辑态：只改异常项描述。旧条目的类型/楼层/位置不在这里改，
      // 保存时把原文字（类型、补充描述）合成一段描述，其他字段原样保留。
      const oldText = a['描述']
        ? (a['类型'] && a['描述'] !== a['类型'] ? `${a['类型']}：${a['描述']}` : a['描述'])
        : (a['类型'] || '');
      return `<div class="anomaly-row is-editing">
        <input type="text" class="inp" data-edit-desc="${si}:${ai}" value="${esc(a._editDraft != null ? a._editDraft : oldText)}" placeholder="异常项描述，如：3F 东侧走廊消火栓箱门无法打开">
        <div class="toolbar" style="margin-top:6px">
          <button type="button" class="btn sm primary" data-saveabn="${si}:${ai}">✔ 保存修改</button>
          <button type="button" class="btn sm" data-canceledit="${si}:${ai}">✖ 取消</button>
        </div>
      </div>`;
    }
    return `<div class="anomaly-row">
      <span class="grow">${esc(a['类型'] || a['描述'] || '')}${(a['描述'] && a['类型'] && a['描述'] !== a['类型']) ? `<span class="muted">（${esc(a['描述'])}）</span>` : ''}</span>
      <button type="button" class="btn sm" data-editabn="${si}:${ai}" title="编辑这条异常">✏️ 编辑</button>
      <button type="button" class="btn sm danger" data-rmabn="${si}:${ai}">删除</button>
    </div>`;
  }

  renderSystems();

  function renderSystems() {
    const area = $('#sysArea');
    area.innerHTML = state.map((s, si) => {
      const abnCount = s.异常.length;
      const ok = abnCount === 0;
      return `
      <div class="card system-card ${ok ? 'is-ok' : 'is-bad'}">
        <div class="system-head">
          <button type="button" class="system-toggle" data-toggle="${si}" aria-expanded="${s._open}" title="${s._open ? '收起' : '展开'}录入面板">${s._open ? '▾' : '▸'}</button>
          <span class="system-name">${esc(s.名称)}</span>
          <span class="pill ${ok ? 'pill-ok' : 'pill-warn'}">${ok ? '正常' : `异常 ${abnCount} 项`}</span>
        </div>
        ${s._open ? `
          <div class="anomaly-panel">
            ${entryRowHtml(si)}
            <div class="anomaly-list">
              ${s.异常.map((a, ai) => anomalyRowHtml(s, si, a, ai)).join('') || '<div class="muted">还没有登记异常；不登记就是「正常」。</div>'}
            </div>
          </div>` : ''}
      </div>`;
    }).join('');

    // 展开/收起：纯界面动作，不动异常数据
    area.querySelectorAll('[data-toggle]').forEach(el => {
      el.onclick = () => {
        const s = state[+el.dataset.toggle];
        s._open = !s._open;
        s._editingIdx = -1;
        renderSystems();
      };
    });
    // 录入框实时预览：输入/粘贴时立刻显示会拆成几条，确认前就能核对。
    area.querySelectorAll('[data-desc]').forEach(el => {
      const si = +el.dataset.desc;
      el.oninput = () => {
        state[si]._desc = el.value;
        markFireDirty();
        const preview = area.querySelector(`[data-preview="${si}"]`);
        if (preview) preview.innerHTML = tenantProblemPreviewHtml(el.value);
      };
    });
    area.querySelectorAll('[data-addabn]').forEach(el => {
      el.onclick = () => {
        const si = +el.dataset.addabn;
        snapshotEntry(si);
        const s = state[si];
        const desc = (s._desc || '').trim();
        if (!desc) { toast('请先写一下具体是什么异常', true); return; }
        const items = splitTenantProblemInput(desc);
        if (!items.length) { toast('请先写一下具体是什么异常', true); return; }
        const existing = new Set(s.异常.map(a => String(a['类型'] || a['描述'] || '').trim()).filter(Boolean));
        let added = 0;
        let dup = 0;
        for (const item of items) {
          if (existing.has(item)) { dup += 1; continue; }
          s.异常.push({ 描述: item });
          existing.add(item);
          added += 1;
        }
        if (!added) { toast(dup ? '这些异常项都已经登记过了' : '请先写一下具体是什么异常', true); return; }
        markFireDirty();
        s._desc = '';
        renderSystems();
        if (added > 1) toast(`已自动拆分为 ${added} 条异常${dup ? `，跳过 ${dup} 条重复` : ''}`);
      };
    });
    area.querySelectorAll('[data-rmabn]').forEach(el => {
      el.onclick = () => {
        const [si, ai] = el.dataset.rmabn.split(':').map(Number);
        state[si].异常.splice(ai, 1);
        markFireDirty();
        if (state[si]._editingIdx === ai) state[si]._editingIdx = -1;
        renderSystems();
      };
    });
    // 行内编辑
    area.querySelectorAll('[data-editabn]').forEach(el => {
      el.onclick = () => {
        const [si, ai] = el.dataset.editabn.split(':').map(Number);
        state[si]._open = true;
        state[si]._editingIdx = ai;
        renderSystems();
      };
    });
    // B06：行内编辑输入实时写进草稿缓存并标脏（不重绘，不丢焦点），折叠面板/切行重绘后再渲染也完整保留。
    area.querySelectorAll('[data-edit-desc]').forEach((inp) => {
      const [si, ai] = inp.dataset.editDesc.split(':').map(Number);
      inp.addEventListener('input', () => {
        if (state[si] && state[si].异常[ai]) {
          state[si].异常[ai]._editDraft = inp.value;
          markFireDirty();
        }
      });
    });
    area.querySelectorAll('[data-canceledit]').forEach(el => {
      el.onclick = () => {
        const [si] = el.dataset.canceledit.split(':').map(Number);
        const aiCancel = state[si] ? state[si]._editingIdx : -1;
        if (aiCancel >= 0 && state[si].异常[aiCancel]) delete state[si].异常[aiCancel]._editDraft;
        state[si]._editingIdx = -1;
        renderSystems();
      };
    });
    area.querySelectorAll('[data-saveabn]').forEach(el => {
      el.onclick = () => {
        const [si, ai] = el.dataset.saveabn.split(':').map(Number);
        const s = state[si];
        const descInp = area.querySelector(`[data-edit-desc="${si}:${ai}"]`);
        const desc = ((descInp && descInp.value) || '').trim();
        if (!desc) { toast('异常项描述不能为空', true); return; }
        // 旧条目可能还有类型/设备字段，编辑后统一折进描述并清掉冗余字段
        s.异常[ai] = {
          ...s.异常[ai],
          类型: '',
          描述: desc,
        };
        delete s.异常[ai]['设备'];
        delete s.异常[ai]._editDraft;
        s._editingIdx = -1;
        markFireDirty();
        renderSystems();
        toast('已修改这条异常');
      };
    });

    // 管理系统的增删要同步顶部“系统：…”说明，否则会显示旧的清单
    const namesLine = $('#sysNamesLine');
    if (namesLine) namesLine.textContent = state.map(s => s.名称).join('、') || '（该楼栋未配置系统）';
  }

  // 管理系统：录入页直接增删本楼栋系统。
  // 本月/以后月份：同步更新基础信息里的楼栋系统清单，之后新建的记录按新清单；
  // 历史月份：只改本月记录，基础信息不动（保护历史数据）。
  const currentMonth = () => {
    const d = new Date();
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
  };
  $('#manageSystems').onclick = () => {
    const syncBase = S.month >= currentMonth();
    const currentNames = state.filter(s => s.名称 !== OTHER_SYS).map(s => s.名称);
    const stdKeys = Object.keys(S.standard);
    const extra = currentNames.filter(n => !stdKeys.includes(n));
    const allKeys = [...stdKeys, ...extra];
    showModal(`
      <h3>⚙️ 管理本楼栋系统</h3>
      <div class="alert info">${syncBase
        ? `${esc(S.month)}（本月/以后）：增删会同步到基础信息的本楼栋系统清单，之后新建的记录按新清单生成。`
        : `${esc(S.month)} 是历史月份：这里的增删只影响本月记录，基础信息不动。`}</div>
      <div class="check-grid" id="sysPick">
        ${allKeys.map(k => `<label class="check-item"><input type="checkbox" data-pick="${esc(k)}" ${currentNames.includes(k) ? 'checked' : ''}><span>${esc(k)}</span></label>`).join('')}
      </div>
      <div class="card-row" style="margin-top:12px">
        <input type="text" class="inp grow" id="newSysName" maxlength="80" placeholder="没有要找的系统？输入名称新增">
        <button type="button" class="btn sm" id="addSysName">➕ 加入列表</button>
      </div>
      <div class="muted" style="margin-top:6px">「其他」固定显示，不需要勾选。删除已登记异常的系统会一并删除其异常项。</div>
      <div class="toolbar" style="margin-top:12px">
        <div class="spacer"></div>
        <button type="button" class="btn" id="sysPickCancel">取消</button>
        <button type="button" class="btn primary" id="sysPickOk">✔ 应用</button>
      </div>
    `);
    $('#sysPickCancel').onclick = closeModal;
    $('#addSysName').onclick = () => {
      const name = ($('#newSysName').value || '').trim();
      if (!name) { toast('请先输入系统名称', true); return; }
      if (allKeys.includes(name)) { toast('列表里已经有这个系统', true); return; }
      allKeys.push(name);
      $('#newSysName').value = '';
      const label = document.createElement('label');
      label.className = 'check-item';
      label.innerHTML = `<input type="checkbox" data-pick="${esc(name)}" checked><span>${esc(name)}</span>`;
      $('#sysPick').appendChild(label);
    };
    $('#sysPickOk').onclick = async () => {
      const picked = Array.from(document.querySelectorAll('#sysPick [data-pick]:checked')).map(el => el.dataset.pick);
      const removed = state.filter(s => s.名称 !== OTHER_SYS && !picked.includes(s.名称));
      if (removed.some(s => s.异常.length > 0)
          && !(await askConfirm('删除的系统里已经登记了异常项，继续会一并删除这些异常。确定吗？', { okText: '删除', danger: true }))) {
        return;
      }
      // 原有系统保持原顺序；新勾选的按列表顺序追加，最后固定「其他」
      const oldMap = new Map(state.map(s => [s.名称, s]));
      const next = state.filter(s => s.名称 !== OTHER_SYS && picked.includes(s.名称));
      for (const name of picked) {
        if (!oldMap.has(name)) {
          next.push({ 名称: name, 异常: [], 正常: true, _open: false, _editingIdx: -1, _desc: '' });
        }
      }
      const other = state.find(s => s.名称 === OTHER_SYS)
        || { 名称: OTHER_SYS, 异常: [], 正常: true, _open: false, _editingIdx: -1, _desc: '' };
      state.length = 0;
      state.push(...next, other);
      markFireDirty();
      closeModal();
      renderSystems();
      toast('系统清单已更新，保存本楼栋实测后生效');
    };
  };

  // 照片操作
  function bindFirePhotoCards() {
    const grid = $('#photoGrid');
    if (!grid) return;
    grid.querySelectorAll('.photo-item[data-photo]').forEach((card) => {
      card.onclick = (e) => {
        if (e.target.closest('button')) return;
        const cards = Array.from(grid.querySelectorAll('.photo-item[data-photo]'));
        const idx = cards.indexOf(card);
        const items = cards.map((c) => {
          const f = c.dataset.photo;
          const srcOf = () => photoThumbSrc(`/photo/${encodeURIComponent(S.project)}/${encodeURIComponent(S.month)}/${encodeURIComponent(bname)}/${encodeURIComponent(f)}`);
          return {
            src: srcOf(),
            name: f,
            caption: `楼栋：${bname} · 月份：${S.month}`,
            onRotate: async (direction) => {
              const r = await api('/api/photo/rotate', {
                project: S.project, month: S.month, building: bname, filename: f, direction,
              });
              if (!r.ok) throw new Error(r.error || '旋转失败');
              _photoCacheVersion = Date.now();
              await refreshPhotos();
              return srcOf();
            },
          };
        });
        if (idx >= 0) openPhotoLightbox(items, idx);
      };
    });
    grid.querySelectorAll('[data-delphoto]').forEach(el => {
      el.onclick = async (e) => {
        e.preventDefault();
        e.stopPropagation();
        if (el.disabled) return;
        const filename = el.dataset.delphoto;
        if (!(await askConfirm(`确定删除照片「${filename}」吗？`, { okText: '删除', danger: true }))) return;
        el.disabled = true;
        const r = await api('/api/photo/delete', { project: S.project, month: S.month, building: bname, filename });
        if (!r.ok) { el.disabled = false; toast(r.error || '删除失败', true); return; }
        _photoCacheVersion = Date.now();
        refreshPhotos();
      };
    });
    grid.querySelectorAll('[data-rotphoto]').forEach(el => {
      el.onclick = async (e) => {
        e.preventDefault();
        e.stopPropagation();
        if (el.disabled) return;
        const filename = el.dataset.photoFile || '';
        const direction = el.dataset.rotphoto === 'left' ? 'left' : 'right';
        el.disabled = true;
        const r = await api('/api/photo/rotate', {
          project: S.project, month: S.month, building: bname, filename, direction,
        });
        if (!r.ok) { el.disabled = false; toast(r.error || '旋转失败', true); return; }
        _photoCacheVersion = Date.now();
        await refreshPhotos();
      };
    });
  }

  async function refreshPhotos() {
    const wantProject = S.project;
    const wantMonth = S.month;
    const resp = await api(`/api/photos?project=${encodeURIComponent(wantProject)}&month=${encodeURIComponent(wantMonth)}&building=${encodeURIComponent(bname)}`);
    const list = (resp && resp.ok && Array.isArray(resp.data)) ? resp.data : [];
    const grid = $('#photoGrid');
    // 上传途中允许切项目/切月份/换楼栋：响应回来时上下文必须仍是发起刷新时的同一栋同一月同一项目
    if (!grid || S.page !== 'fire' || !S.editing || S.editing.building !== bname
      || S.project !== wantProject || S.month !== wantMonth) return;
    grid.innerHTML = list.map(firePhotoCardHtml).join('');
    $('#photoCount').textContent = `已归档 ${list.length} 张`;
    const clearBtn = $('#clearFirePhotos');
    if (clearBtn) clearBtn.disabled = !list.length;
    bindFirePhotoCards();
  }

  // 一键清空本月本楼栋的照片：选错楼栋时用。二次确认里把范围说清楚，
  // 并且不允许在还有未保存的录入内容时误删——照片是即时归档的，与表单无关，
  // 所以只在用户确认后调用后端，由后端同时清记录里的「照片」字段。
  const clearAllBtn = $('#clearFirePhotos');
  if (clearAllBtn) {
    clearAllBtn.onclick = async () => {
      const list = (await api(`/api/photos?project=${encodeURIComponent(S.project)}&month=${encodeURIComponent(S.month)}&building=${encodeURIComponent(bname)}`)).data || [];
      if (!list.length) { toast('本楼栋本月没有照片'); return; }
      const msg = `确定删除「${bname}」在 ${S.month} 的全部 ${list.length} 张照片？只删这个楼栋、这个月份的照片，其他楼栋和其他月份不受影响；删除后不能恢复（如需保险请先做备份）。`;
      if (!(await askConfirm(msg, { okText: '删除', danger: true }))) return;
      clearAllBtn.disabled = true;
      const r = await runTask(`清空「${bname}」${S.month} 的照片`, '/api/photo/clear',
        (task) => ({ project: S.project, month: S.month, building: bname, task }));
      clearAllBtn.disabled = false;
      if (r.ok) {
        toast(`已删除 ${r.data.deleted} 张照片`);
        refreshPhotos();
      }
    };
  }

  async function afterFirePhotosChanged(r, project, month) {
    if (!r) return;
    _photoCacheVersion = Date.now();
    // 后台化后允许上传途中切走：只在仍停留在原楼栋同一月份时重绘当前照片墙，绝不把旧楼栋照片刷进新页面。
    const stillHere = () => S.project === project && S.page === 'fire' && S.month === month && S.editing && S.editing.building === bname;
    if (stillHere()) refreshPhotos();
    // 只要有成功照片就能撤销（即使同时有部分失败/重复跳过），带 expect_hash 防误删同名新图，不影响表单草稿。
    notifyUploadResultSummary(r, {
      endpoint: '/api/photo/delete',
      isDaily: false,
      makeBaseBody: () => ({ project, month, building: bname }),
      onAfterUndo: async () => {
        if (stillHere()) await refreshPhotos();
      },
    });
  }

  async function uploadFirePhotos(files) {
    if (!files || !files.length) return;
    const project = S.project;
    const month = S.month;
    const r = await uploadPhotosWithProgress(
      '上传现场照片',
      files,
      '/api/photo/upload',
      (extra) => ({ project, month, building: bname, ...extra }),
      { actionLabel: '上传' },
    );
    if (r) await afterFirePhotosChanged(r, project, month);
  }

  async function pasteFirePhotosFromClipboard() {
    const project = S.project;
    const month = S.month;
    const r = await pastePhotosFromSystemClipboard({
      prefix: `粘贴照片到「${bname}」`,
      endpoint: '/api/photo/upload',
      buildBody: (extra) => ({ project, month, building: bname, ...extra }),
    });
    if (r && !r.empty) await afterFirePhotosChanged(r, project, month);
  }

  const photoInput = $('#photoFiles');
  const photoDrop = $('#firePhotoDrop');
  if (photoInput) {
    photoInput.onchange = async () => {
      const files = Array.from(photoInput.files || []);
      photoInput.value = '';
      await uploadFirePhotos(files);
    };
  }
  if (photoDrop && photoInput) {
    photoDrop.onclick = () => {
      photoDrop.focus();
      photoInput.click();
    };
    photoDrop.onkeydown = (e) => {
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        photoInput.click();
      }
    };
  }
  const pasteFire = $('#pasteFirePhotos');
  if (pasteFire) {
    pasteFire.onclick = async () => {
      await pasteFirePhotosFromClipboard();
    };
  }
  _fireEditorPhotoRefresh = refreshPhotos;
  const linkFireBtn = $('#linkDailyFirePhotos');
  if (linkFireBtn) {
    linkFireBtn.onclick = () => {
      if (typeof window.openDailyLinkPicker === 'function') {
        window.openDailyLinkPicker({
          kind: 'fire', project: S.project, month: S.month, building: bname, targetLabel: bname,
          defaultDate: ($('#dateInput') && $('#dateInput').value) || today,
        });
      }
    };
  }

  // 补测日期：页面内存里维护一个列表（extraDatesLive 在上面和草稿一起声明），
  // 添加/删除只重画小片区域；保存时随记录一起提交。
  const renderExtraDates = () => {
    const box = $('#extraDatesBox');
    if (!box) return;
    box.innerHTML = extraDatesLive.map((d, i) => `
      <span class="extra-date-chip">📅 ${esc(d)} <button type="button" data-rmextra="${i}" title="删除这个补测日期" aria-label="删除这个补测日期">✕</button></span>`).join('');
    box.querySelectorAll('[data-rmextra]').forEach(el => {
      el.onclick = () => {
        extraDatesLive.splice(+el.dataset.rmextra, 1);
        markFireDirty();
        renderExtraDates();
      };
    });
  };
  const addExtraBtn = $('#addExtraDate');
  if (addExtraBtn) {
    addExtraBtn.onclick = () => {
      const inp = $('#extraDateInput');
      const d = (inp.value || '').trim();
      if (!d) { toast('先选补测日期', true); return; }
      if (d === ($('#dateInput').value || '')) { toast('这个日期和实测日期相同，不用重复添加', true); return; }
      if (extraDatesLive.includes(d)) { toast('这个补测日期已经加过了', true); return; }
      extraDatesLive.push(d);
      extraDatesLive.sort();
      markFireDirty();
      inp.value = '';
      renderExtraDates();
    };
  }
  renderExtraDates();
  const dateInputEl = $('#dateInput');
  if (dateInputEl) {
    lastDraftDate = dateInputEl.value || lastDraftDate || today || '';
    const syncLastDraftDate = () => { if (dateInputEl.value) lastDraftDate = dateInputEl.value; };
    dateInputEl.addEventListener('input', syncLastDraftDate);
    dateInputEl.addEventListener('change', syncLastDraftDate);
    dateInputEl.onchange = () => {
      const mainD = dateInputEl.value || '';
      syncLastDraftDate();
      const beforeLen = extraDatesLive.length;
      for (let k = extraDatesLive.length - 1; k >= 0; k--) {
        if (extraDatesLive[k] === mainD) extraDatesLive.splice(k, 1);
      }
      if (extraDatesLive.length !== beforeLen) renderExtraDates();
      markFireDirty();
    };
  }

  // 保存
  $('#saveBtn').onclick = async () => {
      const btn = document.getElementById('saveBtn');
      if (!btn || btn.disabled) return;
      btn.disabled = true;
      try {
      if (!bname) { toast('没有可保存的楼栋', true); return; }
      const list = (await api(`/api/photos?project=${encodeURIComponent(S.project)}&month=${encodeURIComponent(S.month)}&building=${encodeURIComponent(bname)}`)).data || [];
      const sys = state.map(s => {
        // 设备层已移除：顺手清掉旧记录里可能残留的「设备」字段
        const abn = s.异常.map(a => { const b = { ...a }; delete b['设备']; delete b['_editDraft']; return b; });
        return {
          名称: s.名称,
          // 有没有异常只看已登记的异常条数：录了就是“部分异常”，一条没录就是“正常”。
          // 没有勾选框，也就没有“误点一下全没了”的可能。
          状态: s.异常.length ? '部分异常' : '正常',
          异常: abn,
        };
      });
      const record = {
        日期: $('#dateInput').value || today,
        照片: list,
        系统: sys,
        // 「处理情况」不再在录入页填写（处理结果直接写进异常项描述）；
        // 老记录里已有的处理情况原样保留，保存时不要清掉。
        处理情况: draft['处理情况'] || '',
      };
      // 有补测日期才写这个字段；没有就不写，保持老记录的字段结构不变
      const cleanExtra = extraDatesLive.filter(d => d && d !== ($('#dateInput').value || ''));
      if (cleanExtra.length) record['补测日期'] = cleanExtra.slice();
      const r = await api('/api/record/save', {
        project: S.project, month: S.month, building: bname, record, create_only: isNew,
      });
      if (r.ok) {
        // 本月/以后月份：把本楼栋的系统清单同步到基础信息，之后新建记录按新清单。
        // 历史月份只保存记录，不动基础信息。
        let syncErr = '';
        // B04：只在记录中出现了基础信息尚未登记的新系统时才合并补入；绝不拿本页旧系统列表整体覆盖
        // （否则基础信息刚新增的系统会被一次普通保存删掉）；无新增时完全不发 project/save。
        if (S.month >= currentMonth()) {
          try {
            const pr = await api(`/api/project?name=${encodeURIComponent(S.project)}`);
            const proj = pr && pr.ok ? pr.data : null;
            const bld = proj && Array.isArray(proj['楼栋'])
              ? proj['楼栋'].find(x => x['名称'] === bname) : null;
            if (bld) {
              const wantNames = state.filter(s => s.名称 !== OTHER_SYS).map(s => s.名称).filter(Boolean);
              const curSystems = Array.isArray(bld['系统']) ? bld['系统'].map(x => ({ ...x })) : [];
              const have = new Set(curSystems.map(x => x && x['名称']).filter(Boolean));
              let added = false;
              for (const nm of wantNames) {
                if (!have.has(nm)) { curSystems.push({ '名称': nm }); have.add(nm); added = true; }
              }
              if (added) {
                bld['系统'] = curSystems;
                const sr = await api('/api/project/save', { project: S.project, name: S.project, data: proj });
                if (!sr.ok) syncErr = sr.error || '保存基础信息失败';
              }
            }
          } catch (e) {
            syncErr = e.message || '保存基础信息失败';
          }
        }
        if (syncErr) {
          toast(`已保存「${bname}」，但基础信息同步失败：${syncErr}`, true);
        }
        S.editorDirty = false;
        clearTimeout(fireDraftTimer);
        _activeDraftFlush = null;
        clearDraftKey(fireDraftKey);
        S.editing = null;
        // 从台账「去实测记录修改」跳过来的：保存后回到台账原位置。
        if (await returnToLedgerIfNeeded()) return;
        if (!syncErr) flash(`已保存「${bname}」的实测记录`);
        render();
      } else {
        $('#editorMsg').innerHTML = `<div class="alert err">保存失败：${esc(r.error)}</div>`;
      }
      } finally {
          btn.disabled = false;
      }
  };

  const leaveEditor = async (msg) => !S.editorDirty
    || await askConfirm(msg || '录入内容还没保存，会保留为本机草稿，下次进入可恢复。确定离开？', { okText: '离开' });
  const cancel = async () => {
    if (!(await leaveEditor('这次录入还没保存，返回后会保留为草稿（下次进这个楼栋可恢复）；已经上传的照片会保留。确定返回？'))) return;
    flushFireDraft();
    S.editing = null;
    S.editorDirty = false;
    if (await returnToLedgerIfNeeded()) return;
    render();
    toast('已返回，未保存的录入已存为草稿');
  };
  $('#cancelTop').onclick = cancel;
  $('#cancelBottom').onclick = cancel;
  $('#bldSel').onchange = async (e) => {
    const name = e.target.value;
    if (!(await leaveEditor('切换楼栋会保留当前录入为本机草稿（下次可恢复）；已经上传的照片会保留。确定切换？'))) {
      e.target.value = bname;
      return;
    }
    if (S.records[name]) {
      // 已录楼栋绝不静默覆盖：直接切换为编辑模式并载入原记录。
      S.editing = { building: name, draft: S.records[name], isNew: false };
      toast('该楼栋本月已有记录，已切换为编辑模式');
    } else {
      S.editing = { building: name, draft: null, isNew: true };
    }
    flushFireDraft(); // 切走前先把当前录入落草稿，别等 500ms 防抖
    render();
  };

  // Ctrl+V 直接落到当前楼栋（等价于点「粘贴照片」按钮）。
  setPhotoPasteFallback({ kind: 'fire' }, pasteFirePhotosFromClipboard, () => !!$('#saveBtn'));
  _activeDraftFlush = flushFireDraft;

  // 有上次未保存的草稿：明确问一句再恢复，不偷偷覆盖已保存的记录。
  const applyFireDraft = (d) => {
    if (!d || typeof d !== 'object') return;
    if (typeof d.date === 'string' && d.date) {
      const el = $('#dateInput');
      if (el) el.value = d.date;
    }
    if (Array.isArray(d.extraDates)) {
      extraDatesLive.length = 0;
      extraDatesLive.push(...d.extraDates);
      renderExtraDates();
    }
    if (Array.isArray(d.systems) && d.systems.length) {
      const next = d.systems.filter((s) => s && s.名称).map((s, i) => ({
        名称: s.名称,
        异常: Array.isArray(s.异常) ? s.异常.map((a) => ({ ...a })) : [],
        正常: !(Array.isArray(s.异常) && s.异常.length),
        _open: !!(Array.isArray(s.异常) && s.异常.length),
        _editingIdx: -1,
        _desc: (Array.isArray(d.descs) && d.descs[i]) || '',
      }));
      if (!next.some((s) => s.名称 === OTHER_SYS)) {
        next.push({ 名称: OTHER_SYS, 异常: [], 正常: true, _open: false, _editingIdx: -1, _desc: '' });
      }
      state.length = 0;
      state.push(...next);
    }
    markFireDirty();
    renderSystems();
    toast('已恢复上次未保存的草稿，核对后记得点保存');
  };
  const pendingFireDraft = readDraftJson(fireDraftKey);
  if (pendingFireDraft) {
    if (sameFireSnap(pendingFireDraft.data, baselineSnap)) {
      // 草稿与当前已保存内容一致（含旧版本遗留的伪草稿）：静默清理，不弹窗打扰。
      clearDraftKey(fireDraftKey);
    } else {
      const when = new Date(pendingFireDraft.t).toLocaleString('zh-CN', { hour12: false });
      askConfirm(`发现这个楼栋 ${when} 未保存的录入草稿，要恢复吗？`, {
        okText: '恢复草稿', cancelText: '丢弃草稿',
      }).then((ok) => {
        // 弹确认期间可能已经离开这个楼栋/月份
        if (!S.editing || S.editing.building !== bname || !$('#saveBtn')) return;
        if (ok) applyFireDraft(pendingFireDraft.data);
        else { clearDraftKey(fireDraftKey); toast('已丢弃上次的草稿'); }
      });
    }
  }
  bindFirePhotoCards();
  refreshPhotos();
}

// ==================== 承租单位月检查 ====================
let T = null;
let tenantEditorInstanceSeq = 0; // 每次 openTenantEditor 自增，防止旧闭包把新弹窗当成本户重绘（串户）

const TENANT_SORT_OPTIONS = [
  ['base', '基础信息顺序'],
  ['abnormal', '异常优先'],
  ['unchecked', '未检优先'],
  ['problems', '问题多优先'],
  ['date', '最近检查日期'],
];

// 排序规则必须与后端 tenant_docgen::sort_tenants 保持一致；
// 已移除单位永远排最后，其他并列项按基础信息里的原顺序兜底。
function sortTenantRows(rows, sort, configured) {
  if (!sort || sort === 'base') return rows;
  const baseIndex = new Map(rows.map((r, i) => [r.name, i]));
  const removedRank = (r) => (configured.includes(r.name) ? 0 : 1);
  const abnRank = (s) => (s === '异常' ? 0 : s === '正常' ? 1 : 2);
  const uncheckedRank = (s) => (s === '未检查' ? 0 : s === '异常' ? 1 : 2);
  const problemCount = (r) => (Array.isArray(r.rec.问题项) ? r.rec.问题项.length : 0);
  return rows.slice().sort((a, b) => {
    const rem = removedRank(a) - removedRank(b);
    if (rem) return rem;
    let d = 0;
    if (sort === 'abnormal') {
      d = abnRank(a.rec.状态) - abnRank(b.rec.状态);
    } else if (sort === 'unchecked') {
      d = uncheckedRank(a.rec.状态) - uncheckedRank(b.rec.状态);
    } else if (sort === 'problems') {
      d = problemCount(b) - problemCount(a);
      if (!d) d = abnRank(a.rec.状态) - abnRank(b.rec.状态);
    } else if (sort === 'date') {
      const da = a.rec.日期 || '';
      const db = b.rec.日期 || '';
      if (da !== db) return da < db ? 1 : -1;
    }
    if (d) return d;
    return (baseIndex.get(a.name) ?? 0) - (baseIndex.get(b.name) ?? 0);
  });
}

/// 承租单位状态显示文字：内部仍用「异常/正常/未检查」归一化，界面统一压成两字。
function tenantStatusText(status) {
  return status === '异常' ? '异常' : status === '正常' ? '正常' : '未检';
}

/// 承租单位表格行：和隐患台账同一套表格外观。
/// 行内只读展示，修改一律点「查看 / 编辑」在弹窗里处理。
function tenantRowHtml(row, idx) {
  const status = row.rec.状态 === '异常' ? '异常' : row.rec.状态 === '正常' ? '正常' : '未检查';
  const abn = status === '异常';
  const photos = row.rec._photos || [];
  const selected = row.rec.问题项 || [];
  const removed = T.configured && !T.configured.includes(row.name);
  const statusPill = abn
    ? '<span class="pill pill-warn">异常</span>'
    : status === '正常'
      ? '<span class="pill pill-ok">正常</span>'
      : '<span class="pill pill-muted">未检</span>';
  const rowClass = abn ? 'is-bad' : status === '正常' ? 'is-ok' : 'is-unchecked';
  const savedPill = `<span class="pill ${row.saved ? 'pill-ok' : 'pill-muted'}" data-saved-pill="${idx}">${row.saved ? '已存' : '未存'}</span>`;
  // 只显示数量；具体内容点「查看」看详情，列表保持清爽。
  const problemCell = selected.length
    ? `<span class="work-problem-count" title="${esc(selected.join('；'))}">${selected.length} 项</span>`
    : '<span class="muted">—</span>';
  const removedTag = removed
    ? ' <span class="pill pill-muted" title="该承租单位已从基础信息中删除，历史记录仍保留">已移除</span>'
    : '';
  // 列表行只读展示（与隐患台账统一）；修改一律进「编辑」弹窗。
  const dateText = row.rec.日期
    ? esc(row.rec.日期)
    : '<span class="muted">—</span>';
  return `<tr class="work-row tenant-work-row ${rowClass}" data-row="${idx}">
    <td class="work-name"><span class="work-idx">${String(idx + 1).padStart(2, '0')}</span>${esc(row.name)}${removedTag}</td>
    <td>${dateText}</td>
    <td>${statusPill}</td>
    <td><span class="work-photos">📷 ${photos.length}</span></td>
    <td>${problemCell}</td>
    <td>${savedPill}</td>
    <td class="work-ops">
      <button type="button" class="btn sm" data-viewtenant="${idx}">查看</button>
      <button type="button" class="btn sm" data-edittenant="${idx}">编辑</button>
      ${removed
        ? (row.saved ? `<button type="button" class="btn sm danger" data-delrecord="${idx}" title="删除该单位本月记录和照片">清理</button>` : '')
        : `<button type="button" class="btn sm" data-ignoretenant="${idx}" title="只在当前月份不统计该单位，可随时恢复">忽略</button>`}
    </td>
  </tr>`;
}

/// 承租单位检查的只读详情：和台账「查看」同一套版式。
function openTenantRecordView(idx) {
  const row = T && T.rows[idx];
  if (!row) return;
  const status = row.rec.状态 === '异常' ? '异常' : row.rec.状态 === '正常' ? '正常' : '未检查';
  const problems = Array.isArray(row.rec.问题项) ? row.rec.问题项 : [];
  const photos = Array.isArray(row.rec._photos) ? row.rec._photos : [];
  const advice = String(row.rec.整改建议 || '');
  showModal(`<div class="detail-view">
    <div class="detail-head">
      <div>
        <h3>承租单位检查</h3>
        <div class="muted">${esc(row.name)} · ${esc(T.month)}</div>
      </div>
      <div class="detail-head-state">
        <span class="pill ${status === '异常' ? 'pill-warn' : status === '正常' ? 'pill-ok' : 'pill-muted'}">${tenantStatusText(status)}</span>
      </div>
    </div>
    <div class="detail-grid">
      ${ledgerDetailRow('检查日期', esc(row.rec.日期 || '未填'))}
      ${ledgerDetailRow('问题项', `${problems.length} 条`)}
      ${ledgerDetailRow('现场照片', `${photos.length} 张`)}
      ${ledgerDetailRow('保存状态', row.saved ? '已存' : '未存')}
    </div>
    <div class="detail-section-title">问题项</div>
    ${problems.length
      ? `<div class="detail-problem-list">${problems.map((p, i) => `<div class="detail-problem-item"><span class="lpi-index">${i + 1}</span><div>${esc(p)}</div></div>`).join('')}</div>`
      : '<div class="muted">没有登记问题项。</div>'}
    <div class="detail-section-title">整改建议</div>
    <div class="detail-problem-text">${advice ? esc(advice) : '<span class="muted">—</span>'}</div>
    ${photos.length ? `<div class="detail-section-title">现场照片</div>
      <div class="photo-grid detail-photos">${photos.map((f, i) => `<div class="photo-item tv-lb-item" data-tv-lb="${i}"><img class="plb-zoomable" title="点击放大查看" loading="lazy" src="/tthumb/${encodeURIComponent(T.project)}/${encodeURIComponent(T.month)}/${encodeURIComponent(row.name)}/${encodeURIComponent(f)}"></div>`).join('')}</div>` : ''}
    <div class="toolbar" style="margin-top:14px">
      <div class="spacer"></div>
      <button type="button" class="btn" id="tvClose">关闭</button>
      <button type="button" class="btn primary" id="tvEdit">✏️ 编辑</button>
    </div>
  </div>`);
  $('#modalBox').querySelectorAll('[data-tv-lb]').forEach((el) => {
    el.onclick = () => {
      const start = Number(el.dataset.tvLb) || 0;
      const items = photos.map((f) => ({
        src: photoThumbSrc(`/tphoto/${encodeURIComponent(T.project)}/${encodeURIComponent(T.month)}/${encodeURIComponent(row.name)}/${encodeURIComponent(f)}`),
        name: f,
        caption: `承租单位：${row.name} · 月份：${T.month}`,
      }));
      openPhotoLightbox(items, start);
    };
  });
  $('#tvClose').onclick = closeModal;
  $('#tvEdit').onclick = () => {
    closeModal();
    openTenantEditor(idx);
  };
}

/// 承租单位编辑弹窗：日期 / 状态 / 问题项 / 整改建议 / 照片，统一在弹窗里改。
/// 和台账编辑器同一套视觉，不再用列表内展开的旧方式。
function openTenantEditor(idx) {
  const row = T && T.rows[idx];
  if (!row) return;
  // B01：绑定打开时的稳定身份（项目+月份+户名），T.rows 重排时按身份重新定位当前行号，绝不把甲户表单写进乙户。
  const teOwnerProject = T.project;
  const teOwnerMonth = T.month;
  const teOwnerName = row.name;
  const editorInstance = ++tenantEditorInstanceSeq;
  const isCurrentEditorModal = () => {
    const rootEl = document.getElementById('teEditorRoot');
    const maskEl = document.getElementById('modalMask');
    if (!rootEl || !maskEl || maskEl.classList.contains('hidden')) return false;
    const box = document.getElementById('modalBox');
    if (box && box.contains && !box.contains(rootEl)) return false;
    const attr = (key, name) => (rootEl.dataset && rootEl.dataset[key] !== undefined)
      ? rootEl.dataset[key]
      : (rootEl.getAttribute ? rootEl.getAttribute(name) : null);
    return String(attr('editorInstance', 'data-editor-instance') || '') === String(editorInstance)
      && String(attr('ownerProject', 'data-owner-project') || '') === String(teOwnerProject || '')
      && String(attr('ownerMonth', 'data-owner-month') || '') === String(teOwnerMonth || '')
      && String(attr('ownerTenant', 'data-owner-tenant') || '') === String(teOwnerName || '');
  };
  const curIdx = () => {
    if (!T || T.project !== teOwnerProject || T.month !== teOwnerMonth) return -1;
    return T.rows.findIndex((r) => r.name === teOwnerName);
  };
  const status = row.rec.状态 === '异常' ? '异常' : row.rec.状态 === '正常' ? '正常' : '未检查';
  const problems = (row.rec.问题项 || []).slice();
  let advice = String(row.rec.整改建议 || '');
  let adviceSource = row.adviceSource || 'auto';
  const rotateTenantPhoto = async (direction, filename) => {
    const project = teOwnerProject;
    const month = teOwnerMonth;
    const tenant = row.name;
    const r = await api('/api/photo/rotate', { project, month, tenant, filename, direction });
    if (!r.ok) { toast(r.error || '旋转失败', true); return false; }
    _photoCacheVersion = Date.now();
    const lr = await api(`/api/tenant/photos?project=${encodeURIComponent(project)}&month=${encodeURIComponent(month)}&tenant=${encodeURIComponent(tenant)}`);
    if (!T || T.project !== project || T.month !== month || !T.rows[curIdx()]) return false;
    if (lr.ok && Array.isArray(lr.data)) {
      T.rows[curIdx()].rec._photos = lr.data;
    }
    if (curIdx() >= 0) updateTenantRow(curIdx());
    if (refreshEditorPhotoDom) refreshEditorPhotoDom();
    return true;
  };
  // 只重绘 #tePhotoWrap 照片网格（含删除/旋转/灯箱绑定），绝不触碰 #teProblemList 与任何表单输入！
  // 这样异步上传完成、旋转、撤销照片刷新照片墙时，不会用闭包 problems 覆盖用户刚加/刚删但还没保存的标签。
  const renderPhotoWallOnly = () => {
    const photos = row.rec._photos || [];
    if (!isCurrentEditorModal()) return;
    $('#tePhotoWrap').innerHTML = photos.length
      ? `<div class="photo-grid detail-photos" style="margin-top:8px">${photos.map((f) => `<div class="photo-item" data-tphoto="${esc(f)}"><img class="plb-zoomable" title="点击放大查看" loading="lazy" src="${photoThumbSrc(`/tthumb/${encodeURIComponent(teOwnerProject)}/${encodeURIComponent(teOwnerMonth)}/${encodeURIComponent(row.name)}/${encodeURIComponent(f)}`)}"><div class="cap"><span class="photo-cap-name" title="${esc(f)}">${esc(f.length > 18 ? f.slice(0, 18) + '…' : f)}</span><span class="photo-cap-actions"><button type="button" data-terotphoto="left" data-photo-file="${esc(f)}" title="向左旋转90°" aria-label="向左旋转90°">↺</button><button type="button" data-terotphoto="right" data-photo-file="${esc(f)}" title="向右旋转90°" aria-label="向右旋转90°">↻</button><button type="button" data-tedelphoto="${esc(f)}" title="删除" aria-label="删除这张照片">🗑️</button></span></div></div>`).join('')}</div>`
      : '<div class="muted" style="margin-top:6px">还没有上传现场照片</div>';
    $('#tePhotoWrap').querySelectorAll('[data-tedelphoto]').forEach((b) => {
      b.onclick = (e) => {
        e.preventDefault(); e.stopPropagation();
        editTenantDeletePhoto(curIdx(), b.dataset.tedelphoto, () => {
          if (!T || !T.rows[curIdx()] || !$('#tePhotoWrap')) return;
          renderPhotoWallOnly();
        });
      };
    });
    $('#tePhotoWrap').querySelectorAll('[data-terotphoto]').forEach((b) => {
      b.onclick = async (e) => {
        e.preventDefault(); e.stopPropagation();
        if (b.disabled) return;
        b.disabled = true;
        await rotateTenantPhoto(b.dataset.terotphoto === 'left' ? 'left' : 'right', b.dataset.photoFile || '');
        b.disabled = false;
      };
    });
    const lbItems = Array.from($('#tePhotoWrap').querySelectorAll('.photo-item[data-tphoto]')).map((el) => {
      const f = el.dataset.tphoto;
      const srcOf = () => photoThumbSrc(`/tphoto/${encodeURIComponent(teOwnerProject)}/${encodeURIComponent(teOwnerMonth)}/${encodeURIComponent(row.name)}/${encodeURIComponent(f)}`);
      return {
        src: srcOf(),
        name: f,
        caption: `承租单位：${row.name} · ${teOwnerMonth}`,
        onRotate: async (direction) => {
          const ok = await rotateTenantPhoto(direction, f);
          if (!ok) throw new Error('旋转未完成');
          return srcOf();
        },
      };
    });
    $('#tePhotoWrap').querySelectorAll('.photo-item[data-tphoto]').forEach((el, i) => {
      el.onclick = (e) => {
        if (e.target.closest('button')) return;
        openPhotoLightbox(lbItems, i);
      };
    });
  };
  const renderBody = () => {
    if (!isCurrentEditorModal()) return;
    $('#teProblemList').innerHTML = problems.length
      ? problems.map((p, pi) => `<span class="tag">${esc(p)} <button type="button" data-teprobd="${pi}" title="移除" aria-label="移除问题项">×</button></span>`).join('')
      : '<span class="muted">还没有登记问题项</span>';
    $('#teProblemList').querySelectorAll('[data-teprobd]').forEach((b) => {
      b.onclick = () => { problems.splice(+b.dataset.teprobd, 1); refresh(); };
    });
    renderPhotoWallOnly();
    const st = $('#teStatus') ? $('#teStatus').value : status;
    $('#teAbnBox').hidden = st !== '异常';
  };
  const refresh = () => { if (!advice || adviceSource !== 'manual') advice = tenantAdviceFor(problems); const ta = $('#teAdvice'); if (ta) ta.value = advice; renderBody(); markTenantDraft(); };

  // 本户自动草稿：关了弹窗/切了月份也不丢，下次打开同一户询问是否恢复。
  const teDraftKey = `${DRAFT_PREFIX}tenant::${T.project}::${T.month}::${row.name}`;
  let teDraftTimer = null;
  let lastTeDate = row.rec.日期 || defaultDateForMonth(T.month) || '';
  let lastTeStatus = status;
  const snapshotTenantDraft = () => {
    // 只在本闭包仍拥有当前可见弹窗时读弹窗 DOM；否则用闭包最近已知值，绝不读成别户的值或空串。
    const own = isCurrentEditorModal();
    const dEl = own ? $('#teDate') : null;
    const sEl = own ? $('#teStatus') : null;
    const aEl = own ? $('#teAdvice') : null;
    return {
      date: (dEl && dEl.value) || lastTeDate || '',
      status: (sEl && sEl.value) || lastTeStatus || status,
      problems: problems.slice(),
      advice: aEl ? aEl.value : advice,
      adviceSource: adviceSource || '',
    };
  };
  const flushTenantDraft = () => {
    clearTimeout(teDraftTimer);
    teDraftTimer = null;
    saveDraftJson(teDraftKey, snapshotTenantDraft());
  };
  const markTenantDraft = () => {
    clearTimeout(teDraftTimer);
    teDraftTimer = setTimeout(flushTenantDraft, 500);
  };

  showModal(`<div class="detail-view" id="teEditorRoot" data-te-idx="${idx}" data-owner-project="${esc(teOwnerProject)}" data-owner-month="${esc(teOwnerMonth)}" data-owner-tenant="${esc(teOwnerName)}" data-editor-instance="${editorInstance}">
    <div class="detail-head">
      <div><h3>检查：${esc(row.name)}</h3><div class="muted">${esc(T.month)}</div></div>
    </div>
    <div class="grid2">
      <label class="field">检查日期<input type="date" id="teDate" class="inp" value="${esc(row.rec.日期 || defaultDateForMonth(T.month))}"></label>
      <label class="field">状态<select id="teStatus" class="inp">
        <option value="未检查" ${status === '未检查' ? 'selected' : ''}>未检</option>
        <option value="正常" ${status === '正常' ? 'selected' : ''}>正常</option>
        <option value="异常" ${status === '异常' ? 'selected' : ''}>异常</option>
      </select></label>
    </div>
    <div id="teAbnBox" ${status === '异常' ? '' : 'hidden'}>
      <label class="field" style="margin-top:12px">问题项（可整段粘贴，自动拆分）</label>
      <div class="card-row" style="margin-bottom:6px">
        <div class="prob-input-wrap">
          <input type="text" class="grow" id="teProblemInput" autocomplete="off" placeholder="粘贴或输入隐患，可按拼音首字母联想（如 mhq → 灭火器）" maxlength="2000">
          <div class="prob-suggest" id="teProblemSuggest" hidden></div>
        </div>
        <button type="button" class="btn" id="teAddProblem">➕ 添加</button>
      </div>
      <div class="problem-split-preview" id="tePreview"></div>
      <div class="tag-list tenant-problem-tags" id="teProblemList"></div>
      <label class="field" style="margin-top:12px">整改建议（自动预填，可修改）</label>
      <textarea class="tenant-advice" id="teAdvice" maxlength="1000"></textarea>
      <div class="toolbar" style="margin-top:6px"><button type="button" class="btn sm" id="teRegen">↻ 根据问题重新生成</button></div>
    </div>
    <label class="field" style="margin-top:12px">现场照片</label>
    <div class="photo-uploader">
      <input type="file" multiple accept=".jpg,.jpeg,.png,.bmp" id="teUpload" class="photo-file-input">
      <div class="photo-dropzone" id="teDrop" tabindex="0" role="button" aria-label="点击选择照片，或把照片拖到这里（仅支持 JPG、PNG、BMP 照片）"><span class="photo-drop-icon">📷</span><span class="photo-drop-main"><b>点击选择照片，或把照片拖到这里</b><span class="muted">（支持 JPG、PNG、BMP；视频请去「每日消防巡检」）</span></span></div>
      <div class="photo-upload-actions">
        <button type="button" class="btn" id="tePaste">📋 粘贴照片</button>
        <button type="button" class="btn" id="teLinkDaily" title="从每日消防巡检已录入的照片里勾选一部分关联到本单位">🗂️ 从每日巡检选</button>
        <span class="photo-paste-hint" id="tePasteHint">${PHOTO_PASTE_HINT}</span>
      </div>
    </div>
    <div id="tePhotoWrap"></div>
    <div class="toolbar" style="margin-top:16px"><div class="spacer"></div>
      <button type="button" class="btn" id="teCancel">取消</button>
      <button type="button" class="btn primary" id="teSave">保存本户</button>
    </div>
  </div>`);
  renderBody();
  if ($('#teAdvice')) $('#teAdvice').value = advice || (status === '异常' ? tenantAdviceFor(problems) : '');
  $('#teStatus').onchange = async () => {
    const v = $('#teStatus').value;
    lastTeStatus = v;
    // 从"异常"切走会清空已登记的问题项，误点损失很大，先确认再清。
    if (v !== '异常' && problems.length) {
      const ok = await askConfirm(
        `从「异常」改成「${v}」会清空已登记的 ${problems.length} 条问题项和整改建议，确定继续？`,
        { okText: '清空并切换', danger: true });
      if (!ok) { $('#teStatus').value = '异常'; return; }
    }
    $('#teAbnBox').hidden = v !== '异常';
    if (v !== '异常') { problems.length = 0; advice = ''; renderBody(); }
    else { if (!advice) advice = tenantAdviceFor(problems); if ($('#teAdvice')) $('#teAdvice').value = advice; renderBody(); }
    markTenantDraft();
  };
  const teDateInputEl = $('#teDate');
  if (teDateInputEl) {
    if (teDateInputEl.value) lastTeDate = teDateInputEl.value;
    const onTeDateEdit = (e) => {
      const v = (e && e.target) ? e.target.value : teDateInputEl.value;
      if (v) lastTeDate = v;
      markTenantDraft();
    };
    teDateInputEl.oninput = onTeDateEdit;
    teDateInputEl.onchange = onTeDateEdit;
  }
  const teStatusInputEl = $('#teStatus');
  if (teStatusInputEl && teStatusInputEl.addEventListener) {
    const syncTeStatus = () => { if (teStatusInputEl.value) lastTeStatus = teStatusInputEl.value; };
    teStatusInputEl.addEventListener('change', syncTeStatus);
    teStatusInputEl.addEventListener('input', syncTeStatus);
  }
  // 问题项联想：词库按原文或拼音首字母实时过滤，点选即登记，减少手打和错别字。
  const hideProblemSuggest = () => {
    const box = $('#teProblemSuggest');
    if (box) { box.hidden = true; box.innerHTML = ''; }
  };
  const pickSuggestedProblem = (p) => {
    if (!p) return;
    if (problems.includes(p)) { toast('该问题项已登记', true); return; }
    problems.push(p);
    $('#teProblemInput').value = '';
    $('#tePreview').innerHTML = '';
    hideProblemSuggest();
    refresh();
  };
  const renderProblemSuggest = () => {
    const box = $('#teProblemSuggest');
    if (!box) return;
    const q = String($('#teProblemInput').value || '').trim();
    const pool = TENANT_PROBLEM_PRESET.filter((p) => !problems.includes(p));
    // 空输入时给几条常用项；输入后原文/拼音首字母都能匹配（如 mhq → 灭火器）。
    const list = (q ? pool.filter((p) => textSearchMatch(p, q)) : pool).slice(0, 8);
    if (!list.length) { hideProblemSuggest(); return; }
    box.innerHTML = list.map((p) => `<button type="button" class="prob-suggest-item" data-psug="${esc(p)}">${esc(p)}</button>`).join('');
    box.hidden = false;
    box.querySelectorAll('[data-psug]').forEach((b) => {
      b.onmousedown = (e) => { e.preventDefault(); pickSuggestedProblem(b.dataset.psug); };
    });
  };
  $('#teProblemInput').oninput = () => {
    $('#tePreview').innerHTML = tenantProblemPreviewHtml($('#teProblemInput').value);
    renderProblemSuggest();
  };
  // 整段粘贴支持：单行 <input> 原生粘贴会丢弃换行符把多行连成一句，
  // 这里拦截含换行的纯文本粘贴，把换行规范为分号分隔，交给 splitTenantProblemInput 自动拆分预览。
  $('#teProblemInput').onpaste = (e) => {
    const text = e.clipboardData ? e.clipboardData.getData('text/plain') : '';
    const hasNl = text.indexOf(String.fromCharCode(10)) >= 0 || text.indexOf(String.fromCharCode(13)) >= 0;
    if (text && hasNl) {
      e.preventDefault();
      e.stopPropagation();
      const inp = $('#teProblemInput');
      const normalized = text.split(/[\r\n]+/).map((s) => s.trim()).filter(Boolean).join('；');
      const start = inp.selectionStart != null ? inp.selectionStart : inp.value.length;
      const end = inp.selectionEnd != null ? inp.selectionEnd : inp.value.length;
      inp.value = (inp.value.slice(0, start) + normalized + inp.value.slice(end)).slice(0, 2000);
      $('#tePreview').innerHTML = tenantProblemPreviewHtml(inp.value);
      renderProblemSuggest();
      inp.focus();
      const pos = Math.min(start + normalized.length, inp.value.length);
      try { inp.setSelectionRange(pos, pos); } catch (_) {}
    }
  };
  $('#teProblemInput').onfocus = renderProblemSuggest;
  $('#teProblemInput').onblur = () => setTimeout(hideProblemSuggest, 120);
  $('#teProblemInput').onkeydown = (e) => {
    const sg = $('#teProblemSuggest');
    if (e.key === 'Escape' && sg && !sg.hidden) { e.preventDefault(); e.stopPropagation(); hideProblemSuggest(); }
  };
  $('#teAddProblem').onclick = () => {
    const items = splitTenantProblemInput($('#teProblemInput').value);
    if (!items.length) { toast('请先输入问题项', true); return; }
    let added = 0;
    for (const p of items) if (!problems.includes(p)) { problems.push(p); added++; }
    $('#teProblemInput').value = '';
    $('#tePreview').innerHTML = '';
    hideProblemSuggest();
    if (!added) { toast('输入的问题项都已登记', true); return; }
    refresh();
  };
  $('#teRegen').onclick = () => { advice = tenantAdviceFor(problems); adviceSource = 'auto'; $('#teAdvice').value = advice; markTenantDraft(); };
  $('#teAdvice').oninput = () => { advice = $('#teAdvice').value; adviceSource = 'manual'; markTenantDraft(); };
  // 只刷新照片网格：上传/粘贴/撤销/选照片完成后重画 #tePhotoWrap，绝不动 #teProblemList 未保存标签与输入框
  const refreshEditorPhotoDom = () => { if (isCurrentEditorModal()) renderPhotoWallOnly(); };
  _tenantEditorPhotoRefresh = refreshEditorPhotoDom;
  $('#teUpload').onchange = async () => {
    const files = Array.from($('#teUpload').files || []);
    $('#teUpload').value = '';
    if (!files.length) return;
    await uploadTenantPhotoFiles(curIdx(), files);
    refreshEditorPhotoDom();
  };
  $('#teDrop').onclick = () => { const inp = $('#teUpload'); if (inp) inp.click(); };
  $('#teDrop').onkeydown = (e) => {
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); const inp = $('#teUpload'); if (inp) inp.click(); }
  };
  $('#tePaste').onclick = async () => {
    await pasteTenantPhotosInEditor(curIdx());
    refreshEditorPhotoDom();
  };
  if ($('#teLinkDaily')) {
    $('#teLinkDaily').onclick = () => {
      if (typeof window.openDailyLinkPicker !== 'function') return;
      window.openDailyLinkPicker({
        kind: 'tenant', project: T.project, month: T.month, tenant: row.name, targetLabel: row.name,
        defaultDate: ($('#teDate') && $('#teDate').value) || row.rec.日期 || '',
      });
    };
  }
  $('#teCancel').onclick = async () => {
    flushTenantDraft(); // 取消不等于丢弃：已填内容先存草稿，下次打开可恢复（已上传照片已即时保存在本机）
    closeModal();
    // 从台账跳过来的链路：取消也回到台账原视图，和实测记录页行为一致。
    if (S.returnTo) await returnToLedgerIfNeeded('已取消，已返回台账');
  };
  // 「保存本户」即真正写入本机数据库并立即生效（只保存这一户，无需再点页面底部大按钮）。
  $('#teSave').onclick = async () => {
    const btn = $('#teSave');
    if (btn.disabled) return;
    const payload = collectTenantEditorPayload();
    btn.disabled = true;
    const oldText = btn.textContent;
    btn.textContent = '保存中…';
    try {
      const okSaved = await saveSingleTenantRecord(curIdx(), payload);
      if (!okSaved) return;
      clearTimeout(teDraftTimer);
      _activeDraftFlush = null; // 先摘落盘钩子再清草稿，防 closeModal 自动 flush 把已保存草稿写回
      clearDraftKey(teDraftKey);
      closeModal();
      toast(`已保存「${row.name}」的检查记录（已写入本机）`);
    } finally {
      btn.disabled = false;
      btn.textContent = oldText;
    }
  };

  // Ctrl+V 直接落到本户（等价于点「粘贴照片」按钮）。
  setPhotoPasteFallback({ kind: 'tenant', idx, editorInstance },
    async () => {
      await pasteTenantPhotosInEditor(curIdx());
      refreshEditorPhotoDom();
    },
    () => isCurrentEditorModal() && !!$('#teSave'));
  _activeDraftFlush = flushTenantDraft;

  // 打开弹窗时现读一次本户照片目录（若之前已传过照片但检查记录尚未落库，也能原样显示）。
  syncTenantEditorPhotosFromDisk(curIdx()).then(() => refreshEditorPhotoDom());

  // 收集当前弹窗表单快照（不写内存行对象，只有保存成功才回填，取消零副作用）。
  const collectTenantEditorPayload = () => {
    const st = $('#teStatus') ? $('#teStatus').value : '未检查';
    const adviceVal = $('#teAdvice') ? $('#teAdvice').value : advice;
    return {
      日期: ($('#teDate') ? $('#teDate').value : '').trim(),
      状态: st,
      问题项: st === '异常' ? problems.slice() : [],
      整改建议: st === '异常' ? adviceVal : '',
      整改建议来源: st === '异常' ? (adviceSource === 'manual' ? 'manual' : 'auto') : 'auto',
    };
  };
  const applyTenantDraft = (d) => {
    if (!d || typeof d !== 'object') return;
    if (typeof d.date === 'string' && d.date) { const el = $('#teDate'); if (el) el.value = d.date; }
    if (typeof d.status === 'string') { const sel = $('#teStatus'); if (sel) sel.value = d.status; }
    problems.length = 0;
    if (Array.isArray(d.problems)) problems.push(...d.problems.filter((p) => typeof p === 'string'));
    if (typeof d.advice === 'string') advice = d.advice;
    if (d.adviceSource) adviceSource = d.adviceSource;
    const ta = $('#teAdvice');
    if (ta) ta.value = advice;
    const abn = $('#teAbnBox');
    if (abn) abn.hidden = ($('#teStatus').value || '') !== '异常';
    renderBody();
    markTenantDraft();
    toast('已恢复上次未保存的内容，核对后点「保存本户」');
  };

  const pendingTe = readDraftJson(teDraftKey);
  if (pendingTe) {
    if (JSON.stringify(snapshotTenantDraft()) === JSON.stringify(pendingTe.data)) {
      clearDraftKey(teDraftKey); // 草稿和当前内容一致，不用打扰
    } else {
      const when = new Date(pendingTe.t).toLocaleString('zh-CN', { hour12: false });
      askConfirm(`发现「${row.name}」${when} 未保存的内容，要恢复吗？`, {
        okText: '恢复内容', cancelText: '丢弃',
      }).then((ok) => {
        if (!S.page || S.page !== 'tenant' || $('#modalMask').classList.contains('hidden')) return;
        if (ok) applyTenantDraft(pendingTe.data);
        else { clearDraftKey(teDraftKey); toast('已丢弃草稿'); }
      });
    }
  }
}

async function editTenantDeletePhoto(idx, filename, onDone) {
  const ownerName0 = T && T.rows[idx] ? T.rows[idx].name : '';
  if (!(await askConfirm(`确定删除照片「${filename}」？`, { okText: '删除', danger: true }))) return;
  const findOwner = () => (T ? T.rows.findIndex((r) => r.name === ownerName0) : -1);
  if (!T || findOwner() < 0) return;
  const project = T.project, month = T.month, tenant = T.rows[findOwner()].name;
  const r = await api('/api/tenant/photo/delete', { project, month, tenant, filename });
  const curI = findOwner();
  if (!T || curI < 0 || T.project !== project || T.month !== month) return;
  if (r.ok) {
    // 照片删除已即时落盘并写同步墓碑，立即生效；不影响本户检查记录本身的已存状态。
    T.rows[curI].rec._photos = r.data || [];
    _photoCacheVersion = Date.now();
    updateTenantRow(curI);
    if (onDone) onDone();
    toast('已删除照片');
  } else toast(r.error || '删除失败', true);
}

// 单户真正落库保存：只把这一户提交 /api/tenant/records/save，成功后立即刷新本行。
async function saveSingleTenantRecord(idx, payload) {
  if (!T || !T.rows[idx]) return false;
  const row = T.rows[idx];
  const project = T.project;
  const month = T.month;
  const date = payload.日期 || T.date || '';
  const res = await api('/api/tenant/records/save', {
    project, month, date,
    records: { [row.name]: payload },
  });
  if (!res || !res.ok) {
    toast((res && res.error) ? res.error : '保存失败', true);
    return false;
  }
  if (!T || T.project !== project || T.month !== month) return true;
  const cur = T.rows.find((r) => r.name === row.name);
  if (cur) {
    const n = res.data && res.data.records ? res.data.records[cur.name] : null;
    applySavedTenantRecord(cur, n, payload);
    cur.saved = true;
    cur.localEdited = false;
    T.dirty = T.rows.some((r) => r.localEdited);
  }
  updateTenantRow(T.rows.indexOf(cur));
  updateTenantUnsavedHint();
  return true;
}

function applySavedTenantRecord(r, n, fallbackRec) {
  const src = (n && typeof n === 'object') ? n : (fallbackRec || {});
  r.rec.日期 = src['日期'] || '';
  r.rec.状态 = src['状态'] || '未检查';
  r.rec.问题项 = Array.isArray(src['问题项']) ? src['问题项'].slice() : [];
  r.rec.整改建议 = typeof src['整改建议'] === 'string' ? src['整改建议'] : '';
  r.rec.整改建议来源 = typeof src['整改建议来源'] === 'string' ? src['整改建议来源'] : 'auto';
  if (Array.isArray(src['_photos'])) r.rec._photos = src['_photos'].slice();
  r.adviceSource = r.rec.整改建议来源;
  r.adviceEdited = r.rec.整改建议来源 === 'manual';
}

async function syncTenantEditorPhotosFromDisk(idx) {
  if (!T || !T.rows[idx]) return;
  const project = T.project, month = T.month, tenant = T.rows[idx].name;
  const r = await api(`/api/tenant/photos?project=${encodeURIComponent(project)}&month=${encodeURIComponent(month)}&tenant=${encodeURIComponent(tenant)}`);
  if (!r || !r.ok || !Array.isArray(r.data)) return;
  if (!T || T.project !== project || T.month !== month) return;
  const curI = T.rows.findIndex((x) => x.name === tenant);
  if (curI < 0) return;
  T.rows[curI].rec._photos = r.data;
}

async function pasteTenantPhotosInEditor(idx) {
  if (!T || !T.rows[idx]) return null;
  const project = T.project, month = T.month, name = T.rows[idx].name;
  const r = await pastePhotosFromSystemClipboard({
    prefix: `粘贴照片到「${name}」`,
    endpoint: '/api/tenant/photo/upload',
    buildBody: (extra) => ({ project, month, tenant: name, ...extra }),
  });
  if (!r || r.empty) return r;
  if (T && T.project === project && T.month === month) {
    const curI = T.rows.findIndex((x) => x.name === name);
    if (curI >= 0) await syncTenantEditorPhotosFromDisk(curI);
    if (T && T.project === project && T.month === month) {
      const cur = T.rows.find((x) => x.name === name);
      if (cur) updateTenantRow(T.rows.indexOf(cur));
    }
    _photoCacheVersion = Date.now();
  }
  showTenantUploadSummaryAndUndo(r, project, month, name);
  return r;
}

async function renderTenant(main, renderSeq) {
  if (!S.projects.length) {
    main.innerHTML = `<div class="page-head sticky-head"><div class="page-bar-left"><h1 class="page-title">${uiIco('building')} 承租单位月检查</h1></div></div>
      <div class="alert info">还没有项目。请先到「🗂️ 基础信息管理」创建项目。</div>`;
    return;
  }
  if (!S.project || !S.projects.includes(S.project)) S.project = S.projects[0];
  const [projResp, baseResp, monthsResp, fireMonthsResp] = await Promise.all([
    api(`/api/project?name=${encodeURIComponent(S.project)}`),
    api(`/api/tenant/base?project=${encodeURIComponent(S.project)}`),
    api(`/api/tenant/months?project=${encodeURIComponent(S.project)}`),
    api(`/api/months?project=${encodeURIComponent(S.project)}`),
  ]);
  if (renderSeq !== _renderSeq) return;
  if (!projResp.ok) {
    showLoadError(main, '🏬 承租单位月检查', '读取项目失败', projResp);
    return;
  }
  if (!baseResp.ok) {
    showLoadError(main, '🏬 承租单位月检查', '读取承租单位基础数据失败', baseResp);
    return;
  }
  if (!monthsResp.ok) {
    showLoadError(main, '🏬 承租单位月检查', '读取检查月份失败', monthsResp);
    return;
  }
  const proj = projResp.data || {};
  const base = baseResp.data || {};
  const months = monthsResp.data || [];
  const fireMonths = fireMonthsResp.ok ? (fireMonthsResp.data || []) : [];
  const configured = Array.isArray(base['承租单位']) ? base['承租单位'] : [];

  // 月份下拉同时包含消防实测月份，方便查看没有承租单位记录的历史月份。
  const allMonths = [...new Set([...months, ...fireMonths])];
  const opts = monthOptions(allMonths);
  const latestWithData = months.length ? months[months.length - 1] : '';
  if (!S.tenantMonth || !opts.includes(S.tenantMonth)) {
    S.tenantMonth = latestWithData || opts[0];
  }
  if (!S.tenantDate || !S.tenantDate.startsWith(`${S.tenantMonth}-`)) {
    S.tenantDate = defaultDateForMonth(S.tenantMonth);
  }

  const recResp = await api(`/api/tenant/records?project=${encodeURIComponent(S.project)}&month=${encodeURIComponent(S.tenantMonth)}`);
  if (renderSeq !== _renderSeq) return;
  if (!recResp.ok) {
    showLoadError(main, '🏬 承租单位月检查', `读取 ${S.tenantMonth} 检查记录失败`, recResp);
    return;
  }
  const saved = recResp.data || {};
  const names = [...configured];
  for (const name of Object.keys(saved)) {
    if (!names.includes(name)) names.push(name);
  }

  if (!names.length) {
    main.innerHTML = `<div class="page-head sticky-head" title="先维护承租单位名单，再按月逐户检查。">
        <div class="page-bar-left">
          <h1 class="page-title">${uiIco('building')} 承租单位月检查</h1>
        </div>
        <div class="page-actions">
          <button type="button" class="btn" id="toBaseHead">${uiIco('building')}去基础信息添加</button>
        </div>
      </div>
      <div class="alert info">还没有承租单位。请先到「基础信息管理」添加承租单位名称。</div>
      <button class="btn primary" id="toBase">🗂️ 去基础信息添加</button>`;
    document.querySelector('#toBase').onclick = () => go('baseinfo');
    const toBaseHead = document.querySelector('#toBaseHead');
    if (toBaseHead) toBaseHead.onclick = () => go('baseinfo');
    return;
  }

  // 该月忽略的单位：仍在名单里（或还有历史记录）才参与展示；
  // 忽略只影响本月统计/导出，记录和照片原样保留。
  const ignoredTenantSet = new Set(
    ignoredNamesFor(base, '忽略单位', S.tenantMonth)
      .filter(n => configured.includes(n) || !!saved[n])
  );
  const rows = sortTenantRows(names.map((name) => {
    const r = saved[name];
    const rawStatus = r ? r['状态'] : '';
    const status = rawStatus === '异常' || rawStatus === '有问题'
      ? '异常'
      : rawStatus === '正常'
        ? '正常'
        : '未检查';
    const hasAdvice = !!(r && typeof r['整改建议'] === 'string');
    const issueList = (r && Array.isArray(r['问题项']))
      ? [...new Set(r['问题项'].map(cleanProblemText).filter(Boolean))]
      : [];
    const autoAdvice = status === '异常' ? tenantAdviceFor(issueList) : '';
    const savedSource = (r && typeof r['整改建议来源'] === 'string') ? r['整改建议来源'] : '';
    const isAuto = status === '异常' && (savedSource === 'auto' || (!savedSource && looksLikeAutoAdvice(r && r['整改建议'])));
    const advice = isAuto ? autoAdvice : (hasAdvice ? r['整改建议'] : autoAdvice);
    return {
      name,
      ignored: ignoredTenantSet.has(name),
      saved: !!r,
      localEdited: false,
      open: false,
      problemDraft: '',
      adviceEdited: hasAdvice && !!advice.trim() && !isAuto && advice !== autoAdvice,
      adviceSource: isAuto ? 'auto' : (advice ? 'manual' : 'auto'),
      rec: {
        日期: r ? (r['日期'] || '') : '',
        状态: status,
        问题项: issueList,
        整改建议: advice,
        整改建议来源: isAuto ? 'auto' : (advice ? 'manual' : 'auto'),
        _photos: (r && Array.isArray(r['_photos'])) ? r['_photos'].slice() : [],
      },
    };
  }), S.tenantSort, configured);
  T = {
    project: S.project,
    month: S.tenantMonth,
    date: S.tenantDate,
    proj,
    base,
    configured,
    rows,
    dirty: false,
  };
  // 从台账「去承租单位查看」跳进来：定位到对应单位并打开只读详情。
  let focusTenantRow = '';
  if (S.pendingTenant && S.pendingTenant.month === S.tenantMonth) {
    const targetName = S.pendingTenant.name;
    S.pendingTenant = null;
    const idx = T.rows.findIndex((r) => r.name === targetName);
    if (idx >= 0) {
      focusTenantRow = targetName;
      setTimeout(() => { if (T && T.rows[idx]) openTenantRecordView(idx); }, 60);
    }
  }

  // 所有页内统计只算本月未忽略的单位，和报告导出保持同一口径。
  const activeRows = rows.filter((r) => !r.ignored);
  const ignoredRows = rows.filter((r) => r.ignored);
  const normal = activeRows.filter((r) => r.rec.状态 === '正常').length;
  const abn = activeRows.filter((r) => r.rec.状态 === '异常').length;
  const checked = normal + abn;
  const unchecked = activeRows.length - checked;
  const photos = activeRows.reduce((n, r) => n + (r.rec._photos || []).length, 0);
  const savedCount = activeRows.filter((r) => r.saved).length;

  main.innerHTML = `<div class="page-head sticky-head" title="逐户检查并登记问题项；修改请点每行「编辑」，列表仅作展示。">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('building')} 承租单位月检查</h1>
        <span class="page-bar-summary" id="tInlineStat">已检 ${checked}/${activeRows.length} 户 · 异常 ${abn}</span>
      </div>
      <div class="page-actions">
        <label class="field-inline"><span class="muted">月份</span>
          <select class="inp bar-sel-month" id="tMonthSel">
            ${opts.map(m => `<option value="${esc(m)}" ${m === S.tenantMonth ? 'selected' : ''}>${esc(m)}</option>`).join('')}
          </select>
        </label>
        <label class="field-inline" title="工作台显示和 Word 导出使用同一排序"><span class="muted">排序</span>
          <select class="inp bar-sel-sort" id="tSortSel">
            ${TENANT_SORT_OPTIONS.map(([v, label]) => `<option value="${v}" ${S.tenantSort === v ? 'selected' : ''}>${label}</option>`).join('')}
          </select>
        </label>
        <div class="export-group">
          <button class="btn primary" id="tenantExportBtn" title="导出承租单位月检查报告（Word）">${uiIco('doc')}导出报告</button>
          <button class="btn" id="tenantLedgerBtn" title="横版仿宋 12 列表格 + 隐患清单与现场照片">Word 台账</button>
          <button class="btn" id="tenantLedgerXlsxBtn" title="与 Word 版台账内容一致，可直接在 Excel 中编辑打印">Excel 台账</button>
        </div>
      </div>
    </div>

    ${statsBarHtml([
      { k: '承租单位', v: `<span id="tMetricTotal">${activeRows.length}</span>` },
      { k: '已检查', v: `<span id="tMetricChecked">${checked}</span>`, cls: 'is-ok' },
      { k: '正常', v: `<span id="tMetricNormal">${normal}</span>` },
      { k: '异常', v: `<span id="tMetricAbn">${abn}</span>`, cls: 'is-warn' },
      { k: '未检', v: `<span id="tMetricUnchecked">${unchecked}</span>` },
      { k: '现场照片', v: `<span id="tMetricPhotos">${photos}</span>` },
      { k: '已存', v: `<span id="tSavedText">${savedCount} / ${activeRows.length} 户</span>` },
    ])}

    ${ignoredRows.length ? `<div class="alert info ignore-panel">
      <div class="ignore-panel-head">🗂️ ${esc(S.tenantMonth)} 已忽略 ${ignoredRows.length} 家<span class="muted">（不参与检查统计和报告导出，可随时恢复）</span></div>
      <div class="ignore-chips">${ignoredRows.map(r => `<span class="ignore-chip">${esc(r.name)}${r.saved ? '<span class="muted">（已有记录）</span>' : ''}<button type="button" class="btn sm" data-unignoretenant="${esc(r.name)}">恢复</button></span>`).join('')}</div>
    </div>` : ''}
    ${activeRows.length === 0 ? '<div class="alert info">本月承租单位都已忽略；恢复后会重新显示，已有检查记录不受影响。</div>' : ''}

    ${(() => {
      // 通用筛选：与隐患台账同一套（搜索 + 漏斗 + 排序）。行带原索引，编辑/查看仍指向 T.rows 原行。
      // 已忽略的单位不在表格里出现，也不能被搜索/筛选出来。
      const allRows = [];
      rows.forEach((r, i) => {
        if (r.ignored) return;
        allRows.push({
          idx: i,
          name: r.name,
          '承租单位': r.name,
          '检查日期': r.rec.日期 || '',
          '状态': tenantStatusText(r.rec.状态),
          '照片': (r.rec._photos || []).length,
          '问题项': (r.rec.问题项 || []).length ? `${r.rec.问题项.length} 项` : '',
          '保存': r.saved ? '已存' : '未存',
          _wtText: [r.name, r.rec.日期 || '', (r.rec.问题项 || []).join(' ')].join(' '),
        });
      });
      if (!S.tenantTable) S.tenantTable = { search: '', filters: {}, sort: { key: '承租单位', dir: 'asc' } };
      const st = S.tenantTable;
      wtLoadState('tenant', st);
      st.fields = [
        { key: '承租单位', label: '承租单位' },
        { key: '检查日期', label: '检查日期', date: true },
        { key: '状态', label: '状态' },
        { key: '照片', label: '照片' },
        { key: '问题项', label: '问题项' },
        { key: '保存', label: '保存' },
      ];
      st.allRows = allRows;
      st.defaultSortKey = '承租单位'; st.defaultSortDir = 'asc';
      st.defaultSortHint = '默认按基础信息顺序';
      const filtering = !!(st.search || Object.keys(st.filters).length || !(st.sort.key === '承租单位' && st.sort.dir === 'asc'));
      const shownRows = filtering ? wtFilterRows(allRows, st) : allRows;
      S._tenantShownIdx = shownRows.map(r => r.idx);
      return wtToolbarHtml(st, shownRows.length, allRows.length, '搜索单位名、问题内容…（可用首字母）', 'tenant') +
      `<div class="table-wrap work-table-wrap" id="tenantList">
      <table class="tbl work-tbl tenant-work-tbl">
        <colgroup>
          <col style="width:170px"><col style="width:132px"><col style="width:100px"><col class="work-col-photos" style="width:84px">
          <col><col style="width:88px"><col style="width:190px">
        </colgroup>
        <thead><tr>
          ${wtHeadCells(st, [
            { key: '承租单位', label: '承租单位' },
            { key: '检查日期', label: '检查日期' },
            { key: '状态', label: '状态' },
            { key: '照片', label: '照片', cls: 'work-photos' },
            { key: '问题项', label: '问题项' },
            { key: '保存', label: '保存' },
            { label: '操作', cls: 'work-ops-col' },
          ])}
        </tr></thead>
        <tbody>${shownRows.length
          ? shownRows.map((r) => tenantRowHtml(rows[r.idx], r.idx)).join('')
          : `<tr><td colspan="99" class="ledger-empty">没有符合当前筛选条件的承租单位。可点上方「清除全部筛选」后再看。</td></tr>`}</tbody>
      </table>
    </div>`;
    })()}

    <div class="tenant-save-bar" id="tenantSaveBar">
      <span class="muted">每户在弹窗内点「保存本户」即写入本机并自动同步；照片粘贴/选择后立即保存，重复自动跳过</span>
      <span class="spacer"></span>
      <span id="tenantUnsavedHint" class="muted"></span>
      <button type="button" class="btn sm primary hidden" id="tenantSave">保存未落库改动</button>
    </div>`;
  updateTenantUnsavedHint();

  document.querySelector('#tMonthSel').onchange = async (e) => {
    const old = S.tenantMonth;
    const val = e.target.value;
    if (val !== old) {
      // 不再“偷偷保存”，也不直接丢：明确告诉用户还有几户没写盘，
      // 让他自己决定「保存并切换」还是「留在本月」。
      if (T && T.dirty) {
        const n = T.rows.filter((r) => !r.saved).length;
        const ok = await askConfirm(
          `切换月份前，当前 ${n ? `${n} 户` : '有'}改动还没写入磁盘。要先保存再切换吗？`,
          { okText: '保存并切换', cancelText: '留在本月' });
        if (!ok) { e.target.value = old; return; }
        if (!(await saveTenantRecords(false))) { e.target.value = old; return; }
        toast(`已保存 ${old} 的检查数据`);
      }
    }
    S.tenantMonth = val;
    saveState();
    render();
  };
  document.querySelector('#tSortSel').onchange = async (e) => {
    const old = S.tenantSort;
    const val = e.target.value || 'base';
    // 排序会重新拉取服务端数据。有未写盘的改动时先问一句再保存，
    // 不再静默写盘（用户可能只是随手点开看看排序效果）。
    if (T && T.dirty) {
      const n = T.rows.filter((r) => !r.saved).length;
      const ok = await askConfirm(
        `切换排序前，当前 ${n ? `${n} 户` : '有'}改动还没写入磁盘。要先保存再重排吗？`,
        { okText: '保存并重排', cancelText: '保持原排序' });
      if (!ok) { e.target.value = old; return; }
      if (!(await saveTenantRecords(false))) { e.target.value = old; return; }
      toast('已保存，正在按新排序显示');
    }
    S.tenantSort = val;
    saveState();
    render();
  };

  const tenantSaveBtn = document.querySelector('#tenantSave');
  if (tenantSaveBtn) tenantSaveBtn.onclick = () => saveTenantRecords(true);
  document.querySelector('#tenantExportBtn').onclick = () => {
    if (!T) return;
    const opts = Array.from(document.querySelectorAll('#tMonthSel option')).map((o) => o.value);
    openTenantWordExport(T.project, T.month, opts);
  };
  const bindTenantLedger = (kind) => {
    if (!T) return;
    if (!T.rows.some((r) => !r.ignored && r.rec.状态 === '异常')) {
      toast('本月没有异常承租单位，暂无可导出的隐患台账', true);
      return;
    }
    openTenantLedgerDialog(kind, T.project, T.month);
  };
  document.querySelector('#tenantLedgerBtn').onclick = () => bindTenantLedger('word');
  document.querySelector('#tenantLedgerXlsxBtn').onclick = () => bindTenantLedger('xlsx');
  main.querySelectorAll('[data-unignoretenant]').forEach(el => {
    el.onclick = async () => {
      el.disabled = true;
      await setTenantIgnored(el.dataset.unignoretenant, false);
    };
  });
  wtBind(main, S.tenantTable || { filters: {} }, 'tenant', () => renderTenant(main));
  bindTenantList();
  if (focusTenantRow) {
    const idx = T.rows.findIndex((r) => r.name === focusTenantRow);
    const el = document.querySelector(`[data-row="${idx}"]`);
    if (el) el.scrollIntoView({ block: 'center' });
  }
}

/// 忽略 / 恢复某承租单位（只针对当前月份）。
/// 有未保存的编辑先静默保存，避免重绘丢数据；忽略不删除任何记录和照片。
async function setTenantIgnored(name, ignored) {
  if (!T) return;
  const project = T.project;
  const month = T.month;
  if (T.dirty) {
    const ok = await saveTenantRecords(false);
    if (!ok) return;
  }
  const r = await api('/api/ignore/set', {
    project, month, kind: 'tenant', name, ignored,
  });
  if (!T || T.project !== project || T.month !== month) return;
  if (!r.ok) { toast(r.error || '操作失败', true); return; }
  toast(ignored ? `已忽略「${name}」（仅 ${month} 月）` : `已恢复「${name}」`);
  render();
}

function updateTenantStats() {
  if (!T) return;
  const active = T.rows.filter((r) => !r.ignored);
  const total = active.length;
  const normal = active.filter((r) => r.rec.状态 === '正常').length;
  const abn = active.filter((r) => r.rec.状态 === '异常').length;
  const checked = normal + abn;
  const unchecked = total - checked;
  const photos = active.reduce((n, r) => n + (r.rec._photos || []).length, 0);
  const saved = active.filter((r) => r.saved).length;
  const set = (id, v) => { const el = document.getElementById(id); if (el) el.textContent = v; };
  set('tMetricTotal', total);
  set('tMetricChecked', checked);
  set('tMetricNormal', normal);
  set('tMetricAbn', abn);
  set('tMetricUnchecked', unchecked);
  set('tMetricPhotos', photos);
  set('tSavedText', `${saved} / ${total} 户`);
  set('tInlineStat', `已检 ${checked}/${total} 户 · 异常 ${abn}`);
}

// 底部轻量提示：仅当确实还有未落库的改动时才出现警示和小号兜底保存按钮。
function updateTenantUnsavedHint() {
  const hint = document.getElementById('tenantUnsavedHint');
  const btn = document.getElementById('tenantSave');
  const dirty = !!(T && T.dirty);
  if (hint) {
    hint.textContent = dirty ? '还有改动未写入本机' : '本月更改已即时保存';
    hint.className = dirty ? 'unsaved-hint' : 'muted';
  }
  if (btn) btn.classList.toggle('hidden', !dirty);
}

function updateTenantRow(idx) {
  if (!T || !T.rows[idx]) return;
  const el = document.querySelector(`[data-row="${idx}"]`);
  if (el) el.outerHTML = tenantRowHtml(T.rows[idx], idx);
  updateTenantStats();
}

function bindTenantList() {
  const list = document.querySelector('#tenantList');
  if (!list) return;

  // 行内只读展示；全部修改走「查看 / 编辑」弹窗。
  list.addEventListener('click', async (e) => {
    const viewTenant = e.target.closest('[data-viewtenant]');
    if (viewTenant) { openTenantRecordView(+viewTenant.dataset.viewtenant); return; }
    const editTenant = e.target.closest('[data-edittenant]');
    if (editTenant) { openTenantEditor(+editTenant.dataset.edittenant); return; }
    const ig = e.target.closest('[data-ignoretenant]');
    if (ig) {
      const row = T && T.rows[+ig.dataset.ignoretenant];
      if (!row) return;
      ig.disabled = true;
      await setTenantIgnored(row.name, true);
      return;
    }
    const dr = e.target.closest('[data-delrecord]');
    if (dr) {
      const idx = +dr.dataset.delrecord;
      const row = T.rows[idx];
      if (!row) return;
      if (!(await askConfirm(`确定删除「${row.name}」本月检查记录和照片？该操作不可撤销。`, { okText: '删除', danger: true }))) return;
      const project = T.project, month = T.month;
      const r = await api('/api/tenant/record/delete', { project, month, tenant: row.name, photos: true });
      if (!T || T.project !== project || T.month !== month) return;
      if (!r.ok) { toast(r.error || '清理失败', true); return; }
      T.rows.splice(idx, 1);
      render();
      toast(`已清理「${row.name}」本月记录`);
    }
  });
}

function addTenantProblem(rowIdx, value) {
  const row = T.rows[rowIdx];
  if (!row) return;
  const items = splitTenantProblemInput(value);
  if (!items.length) { toast('请先输入问题项', true); return; }
  const tooLong = items.filter((p) => p.length > 300);
  if (tooLong.length) {
    toast(`拆分后仍有 ${tooLong.length} 条超过 300 字，请在句子之间加“；”或“，”后再添加`, true);
    return;
  }
  const added = [];
  let dup = 0;
  for (const p of items) {
    if (row.rec.问题项.includes(p)) { dup += 1; continue; }
    row.rec.问题项.push(p);
    added.push(p);
  }
  if (!added.length) { toast('输入的问题项都已登记', true); return; }
  row.problemDraft = '';
  refreshTenantAdvice(row);
  row.saved = false;
  T.dirty = true;
  updateTenantRow(rowIdx);
  if (added.length > 1) toast(`已自动拆分为 ${added.length} 条隐患${dup ? `，跳过 ${dup} 条重复` : ''}`);
  else if (dup) toast(`已添加，跳过 ${dup} 条重复项`);
  else toast('已添加隐患');
}

function removeTenantProblem(rowIdx, problemIdx) {
  const row = T.rows[rowIdx];
  if (!row) return;
  row.rec.问题项.splice(problemIdx, 1);
  refreshTenantAdvice(row);
  row.saved = false;
  T.dirty = true;
  updateTenantRow(rowIdx);
}

function refreshTenantAdvice(row) {
  if (!row) return;
  if (row.rec.状态 !== '异常') {
    row.rec.整改建议 = '';
    return;
  }
  if (!row.adviceEdited) {
    row.rec.整改建议 = tenantAdviceFor(row.rec.问题项);
    row.rec.整改建议来源 = 'auto';
  }
}

async function uploadTenantPhotos(rowIdx, input) {
  const files = Array.from(input.files || []);
  if (!files.length) return;
  input.value = '';
  await uploadTenantPhotoFiles(rowIdx, files);
}

function showTenantUploadSummaryAndUndo(r, project, month, name) {
  if (!r) return;
  notifyUploadResultSummary(r, {
    endpoint: '/api/tenant/photo/delete',
    isDaily: false,
    makeBaseBody: () => ({ project, month, tenant: name }),
    onAfterUndo: async () => {
      if (T && T.project === project && T.month === month) {
        const idxNow = T.rows.findIndex((x) => x.name === name);
        if (idxNow >= 0) {
          await syncTenantEditorPhotosFromDisk(idxNow);
          if (T && T.project === project && T.month === month) updateTenantRow(idxNow);
        }
        _photoCacheVersion = Date.now();
      }
      // _tenantEditorPhotoRefresh 内部已带本实例 isCurrentEditorModal 校验，不会重绘到别户弹窗上
      if (typeof _tenantEditorPhotoRefresh === 'function' && _tenantEditorPhotoRefresh) _tenantEditorPhotoRefresh();
    },
  });
}

async function uploadTenantPhotoFiles(rowIdx, files) {
  const row = T && T.rows[rowIdx];
  if (!row || !files || !Array.from(files).length) return null;
  const project = T.project;
  const month = T.month;
  const name = row.name;
  const r = await uploadPhotosWithProgress(
    `上传「${name}」照片`,
    files,
    '/api/tenant/photo/upload',
    (extra) => ({ project, month, tenant: name, ...extra }),
    { actionLabel: '上传' },
  );
  // 上传期间如果切了月份/项目，不要拿旧数据覆盖新页面；但汇总与撤销提示照常给出（闭包固定上传时项目/月份/户名）。
  if (!r) return r;
  if (T && T.project === project && T.month === month && (Number(r.saved) || 0) > 0) {
    _photoCacheVersion = Date.now();
    const curIdx = T.rows.findIndex((x) => x.name === name);
    if (curIdx >= 0 && T.rows[curIdx]) {
      await syncTenantEditorPhotosFromDisk(curIdx);
      updateTenantRow(curIdx);
    }
  }
  showTenantUploadSummaryAndUndo(r, project, month, name);
  return r;
}

async function deleteTenantPhoto(rowIdx, filename) {
  const row = T.rows[rowIdx];
  if (!row) return;
  if (!(await askConfirm(`确定删除照片「${filename}」？`, { okText: '删除', danger: true }))) return;
  const project = T.project;
  const month = T.month;
  const name = row.name;
  const r = await api('/api/tenant/photo/delete', {
    project, month, tenant: name, filename,
  });
  if (!T || T.project !== project || T.month !== month) return;
  if (r.ok) {
    const current = T.rows.find((x) => x.name === name);
    if (!current) return;
    current.rec._photos = r.data || [];
    current.saved = false;
    T.dirty = true;
    updateTenantRow(T.rows.indexOf(current));
    toast('已删除照片');
  } else {
    toast(r.error || '删除失败', true);
  }
}

function setTenantPageBusy(busy) {
  ['#tenantSave', '#tenantExportBtn', '#tenantLedgerBtn', '#tenantLedgerXlsxBtn', '#tMonthSel'].forEach((sel) => {
    const el = document.querySelector(sel);
    if (el) el.disabled = busy;
  });
  const list = document.querySelector('#tenantList');
  if (list) list.style.pointerEvents = busy ? 'none' : '';
}

async function saveTenantRecords(showToast) {
  if (!T) return false;
  const project = T.project;
  const month = T.month;
  const date = T.date;
  const btn = document.querySelector('#tenantSave');
  if (btn) {
    btn.disabled = true;
    btn.classList.add('loading');
    // 旋转指示器已经有，再给个文字提示，明确"正在写盘"而不是"卡住了"
    btn.dataset.busyHint = '保存中';
  }
  setTenantPageBusy(true);
  const records = {};
  for (const r of T.rows) {
    // 本月已忽略、且从未保存过的（通常是新加单位自动忽略的历史月份）不写入空记录；
    // 已有记录的被忽略单位原样带上，避免保存时把历史记录删掉。
    if (r.ignored && !r.saved) continue;
    records[r.name] = {
      日期: r.rec.日期 || '',
      状态: r.rec.状态,
      问题项: r.rec.问题项,
      整改建议: r.rec.整改建议 || '',
      整改建议来源: r.rec.整改建议来源 || 'auto',
    };
  }
  const res = await api('/api/tenant/records/save', {
    project, month, date, records,
  });
  if (btn) {
    btn.classList.remove('loading');
    delete btn.dataset.busyHint;
    btn.disabled = false;
  }
  setTenantPageBusy(false);
  if (!res.ok) {
    toast(res.error || '保存失败', true);
    return false;
  }
  // 保存期间如果切换了项目/月份，数据已写入原月份，但不要更新新页面
  if (!T || T.project !== project || T.month !== month) return true;
  const normalized = (res.data && res.data.records) || null;
  for (const r of T.rows) {
    if (r.ignored && !r.saved) continue;
    if (normalized && normalized[r.name]) {
      const n = normalized[r.name];
      r.rec.日期 = n['日期'] || '';
      r.rec.状态 = n['状态'] || '未检查';
      r.rec.问题项 = Array.isArray(n['问题项']) ? n['问题项'].slice() : [];
      r.rec.整改建议 = typeof n['整改建议'] === 'string' ? n['整改建议'] : r.rec.整改建议;
      r.rec.整改建议来源 = typeof n['整改建议来源'] === 'string' ? n['整改建议来源'] : r.rec.整改建议来源;
      r.rec._photos = Array.isArray(n['_photos']) ? n['_photos'].slice() : r.rec._photos;
    }
    r.saved = true;
  }
  T.dirty = false;
  T.rows.forEach((_, i) => updateTenantRow(i));
  updateTenantStats();
  const exp = document.querySelector('#tenantExportBtn');
  if (exp) exp.disabled = false;
  if (showToast) {
    updateTenantUnsavedHint();
    // 从台账跳过来改的：保存后回到台账原位置。
    if (await returnToLedgerIfNeeded()) return true;
    flash('已保存本月检查数据');
  }
  return true;
}

/// 导出中心与承租页共用：传入项目/月份，不依赖页面上的下拉框。
async function openTenantWordExport(project, month, months) {
  // 承租页有同项目、同月份的未保存修改时先落盘，避免导出上次保存的旧数据。
  if (T && T.project === project && T.month === month) {
    if (T.dirty) {
      const ok = await saveTenantRecords(false);
      if (!ok) return;
    }
    const unchecked = T.rows.filter((r) => !r.ignored && r.rec.状态 === '未检查').length;
    if (unchecked > 0 && !(await askConfirm(`还有 ${unchecked} 户未检查，报告会如实标记为“未检查”。确定继续导出？`, { okText: '继续导出' }))) return;
  }
  const opts = (months && months.length ? months : [month]).filter(Boolean);
  openExportDialog({
    icon: '📄',
    title: '导出承租单位检查报告',
    exportKind: 'tenant-word',
    summary: `项目：${esc(project)}`,
    kind: 'docx',
    optionsHtml: `<div class="export-opts">
      <label class="field">月份
        <select class="inp" id="expMonth">${opts.map((m) => `<option value="${esc(m)}" ${m === month ? 'selected' : ''}>${esc(m)}</option>`).join('')}</select>
      </label>
    </div>`,
    prepare: () => ({ month: $('#expMonth').value }),
    run: (task, p) => api('/api/tenant/export/word', { project, month: p.month, sort: S.tenantSort || 'base', task }),
  });
}

/// 承租单位隐患台账（Word / Excel）共用弹窗，只换标题和接口。
async function openTenantLedgerDialog(kind, project, month) {
  // 承租页有同项目、同月份的未保存修改时先落盘，避免台账按旧数据生成。
  if (T && T.project === project && T.month === month && T.dirty) {
    const ok = await saveTenantRecords(false);
    if (!ok) return;
  }
  const isXlsx = kind === 'xlsx';
  openExportDialog({
    icon: isXlsx ? '📊' : '📋',
    title: isXlsx ? '导出 Excel 版隐患台账' : '导出 Word 版隐患台账',
    exportKind: isXlsx ? 'tenant-ledger-xlsx' : 'tenant-ledger-docx',
    summary: `项目：${esc(project)} · 12 列横版 + 隐患内容与现场照片`,
    kind: isXlsx ? 'xlsx' : 'docx',
    optionsHtml: `<div class="alert info">内容与 Word 版一致：按承租单位连排隐患内容，照片每行 3 张；Word/Excel 都按横版 A4 排版。</div>`,
    prepare: () => ({}),
    run: (task) => api(isXlsx ? '/api/tenant/export/ledger-xlsx' : '/api/tenant/export/ledger',
      { project, month, sort: S.tenantSort || 'base', task }),
  });
}

// ==================== 基础信息页 ====================
// 报告模板弹窗已随「报告模板」按钮移除（v1.3.x）：导出时后端直接使用
// 已保存的模板数据，无需在界面上再提供编辑入口。

// ==================== 通用表格（wt = workbench table） ====================
// 全站列表页共用一套「搜索框 + 漏斗筛选 + 排序 + 统计条」实现。
// 隐患台账、楼栋实测、承租单位、隐患规则库都从这里出界面，
// 改一处，四个页面同时变。台账保留自己的批量勾选等附加能力。

// 每个列表页持有一个 wtState：{ search, filters, sort, fields }
// fields: [{ key, label, date?, textOnly?, ops? }]（key 用于筛选与排序）
function wtEmptyFilter() {
  // 与 Excel 一致的条件模型：第一条件 + 可选第二条件（与/或）+ 值列表 + 日期范围。
  return { op: 'contains', text: '', op2: '', text2: '', combine: 'and', values: null, from: '', to: '', status: '' };
}

function wtFilterActive(f) {
  if (!f) return false;
  const op2active = f.op2 && (f.op2 === 'empty' || f.op2 === 'notEmpty' || String(f.text2 || '').trim());
  return !!(f.text || f.op === 'empty' || f.op === 'notEmpty' || op2active
    || (f.values && f.values.length) || f.from || f.to || f.status);
}

function wtFilterChipLabel(f) {
  const parts = [];
  if (f.op === 'empty' || f.op === 'notEmpty') parts.push(wtOpLabel(f.op));
  else if (f.text) parts.push(wtOpLabel(f.op) + '“' + f.text + '”');
  if (f.op2 && (f.op2 === 'empty' || f.op2 === 'notEmpty' || String(f.text2 || '').trim())) {
    const seg = (f.op2 === 'empty' || f.op2 === 'notEmpty')
      ? wtOpLabel(f.op2) : wtOpLabel(f.op2) + '“' + f.text2 + '”';
    parts.push((f.combine === 'or' ? '或 ' : '且 ') + seg);
  }
  if (f.values && f.values.length) {
    parts.push(f.values.includes('__NONE__') ? '无匹配' : '已选 ' + f.values.length + ' 项');
  }
  if (f.from || f.to) parts.push((f.from || '…') + ' ~ ' + (f.to || '…'));
  if (f.status) {
    parts.push(f.status === 'open' ? '未销号' : f.status === 'closed' ? '已销号' : '超30天未销号');
  }
  return parts.join(' · ');
}

function wtFieldCfg(st, key) {
  return (st.fields || []).find((x) => x.key === key) || {};
}

function wtOpsFor(st, key) {
  const cfg = wtFieldCfg(st, key);
  if (cfg.ops) return cfg.ops;
  return cfg.date ? WT_DATE_OPS : WT_TEXT_OPS;
}

function wtOpLabel(op) {
  const hit = WT_TEXT_OPS.concat(WT_DATE_OPS).find((x) => x[0] === op);
  return hit ? hit[1] : '包含';
}

/// 单个条件判断。文本匹配统一走 textSearchMatch，所以「dx」也能筛出「电信」。
function wtMatchCondition(val, op, text) {
  const v = String(val || '').trim();
  op = op || 'contains';
  if (op === 'empty') return !v;
  if (op === 'notEmpty') return !!v;
  const t = String(text || '').trim();
  if (!t) return true;
  const vl = v.toLowerCase();
  const tl = t.toLowerCase();
  const tq = tl.replace(/[\s\-_/·,，.。;；:：、]+/g, '');
  const py = pinyinInitials(vl);
  switch (op) {
    case 'notContains': return !textSearchMatch(vl, tl);
    case 'equals': return vl === tl || (!!tq && py === tq);
    case 'notEquals': return !(vl === tl || (!!tq && py === tq));
    case 'startsWith': return vl.startsWith(tl) || (!!tq && py.startsWith(tq));
    case 'endsWith': return vl.endsWith(tl) || (!!tq && py.endsWith(tq));
    case 'gt': return !!v && v > t;
    case 'lt': return !!v && v < t;
    case 'gte': return !!v && v >= t;
    case 'lte': return !!v && v <= t;
    default: return textSearchMatch(vl, tl);
  }
}

/// 单列条件判断：第一条件 + 自定义第二条件（与/或）。
function wtMatchText(raw, f) {
  const ok1 = wtMatchCondition(raw, f.op || 'contains', f.text);
  const has2 = f.op2 && (f.op2 === 'empty' || f.op2 === 'notEmpty' || String(f.text2 || '').trim());
  if (!has2) return ok1;
  const ok2 = wtMatchCondition(raw, f.op2, f.text2);
  return f.combine === 'or' ? (ok1 || ok2) : (ok1 && ok2);
}

/// 通用行过滤：search 全字段（含首字母）+ 每列条件 + 排序。
/// rows 的每行须带 _wtText（参与全局搜索的拼接文本）。
function wtFilterRows(rows, st) {
  const q = String(st.search || '').trim().toLowerCase();
  const fields = st.fields || [];
  const out = rows.filter((row) => {
    if (q && !textSearchMatch(String(row._wtText || ''), q)) return false;
    for (const cfg of fields) {
      const f = st.filters && st.filters[cfg.key];
      if (!f) continue;
      const val = String(row[cfg.key] || '').trim();
      if (!wtMatchText(val, f)) return false;
      if (f.values && f.values.length) {
        const key = val || '__EMPTY__';
        if (!f.values.includes(key)) return false;
      }
      if (cfg.date) {
        if (f.from && (!val || val < f.from)) return false;
        if (f.to && (!val || val > f.to)) return false;
      }
      if (cfg.statusFilter && f.status) {
        const bad = cfg.statusFilter(row, f.status);
        if (bad) return false;
      }
    }
    return true;
  });
  return wtSortRows(out, st);
}

function wtSortRows(rows, st) {
  const key = st.sort && st.sort.key;
  if (!key) return rows;
  const dir = st.sort.dir === 'asc' ? 1 : -1;
  const dateKey = !!(wtFieldCfg(st, key) || {}).date;
  // 预计算排序键：每条记录只 String().trim() 一次，避免大列表排序的几十万次临时字符串分配。
  const keyed = rows.map((r) => ({ k: String(r[key] || '').trim(), r }));
  const sorted = keyed.sort((x, y) => {
    const av = x.k, bv = y.k;
    if (!av && !bv) return 0;
    if (!av) return 1;
    if (!bv) return -1;
    let c;
    if (dateKey) c = av < bv ? -1 : av > bv ? 1 : 0;
    else c = nameCmp(av, bv);
    return c * dir;
  });
  return sorted.map((x) => x.r);
}

function wtUniqueValues(rows, key) {
  const map = new Map();
  for (const row of rows) {
    const v = String(row[key] || '').trim();
    const k = v || '__EMPTY__';
    map.set(k, (map.get(k) || 0) + 1);
  }
  const keys = [...map.keys()];
  keys.sort((a, b) => {
    if (a === '__EMPTY__') return 1;
    if (b === '__EMPTY__') return -1;
    return nameCmp(a, b);
  });
  return keys.map((k) => ({ key: k, count: map.get(k), label: k === '__EMPTY__' ? '（空白）' : k }));
}

/// 通用工具栏：搜索框 + 计数 + 清除筛选 + 提示。kind 用于事件命名空间。
function wtToolbarHtml(st, shownCount, totalCount, placeholder, kind) {
  const chips = [];
  if (st.search) chips.push(`<button type="button" class="ledger-chip" data-wtclear="${kind}:__search">搜索：${esc(st.search)} ✕</button>`);
  for (const cfg of (st.fields || [])) {
    const f = st.filters && st.filters[cfg.key];
    if (!wtFilterActive(f)) continue;
    chips.push(`<button type="button" class="ledger-chip" data-wtclear="${kind}:${esc(cfg.key)}">${esc(cfg.label)}：${esc(wtFilterChipLabel(f))} ✕</button>`);
  }
  return `<div class="ledger-toolbar">
    <div class="ledger-searchbox">
      <span class="ledger-search-ico">🔍</span>
      <input class="ledger-search" data-wtsearch="${kind}" placeholder="${esc(placeholder)}" value="${esc(st.search)}">
      <button type="button" class="ledger-search-clear" data-wtsearchclear="${kind}" title="清空搜索" aria-label="清空搜索" ${st.search ? '' : 'hidden'}>✕</button>
    </div>
    <span class="ledger-count" data-wtcount="${kind}">显示 ${shownCount} / ${totalCount} 条</span>
    <button type="button" class="btn sm" data-wtclearall="${kind}">清除全部筛选</button>
    <span class="spacer"></span>
    <span class="ledger-hint">点 ▼ 筛选 · 点列名排序</span>
  </div>
  ${chips.length ? `<div class="ledger-chips">${chips.join('')}<button type="button" class="btn sm" data-wtclearallchips="${kind}">清除全部</button></div>` : ''}`;
}

// 文本列可比条件
const WT_TEXT_OPS = [
  ['contains', '包含'],
  ['notContains', '不包含'],
  ['equals', '等于'],
  ['notEquals', '不等于'],
  ['startsWith', '开头是'],
  ['endsWith', '结尾是'],
  ['empty', '为空'],
  ['notEmpty', '不为空'],
];
// 日期列额外支持比较（ISO 日期可直接按字典序比较）
const WT_DATE_OPS = [
  ['contains', '包含'],
  ['equals', '等于'],
  ['notEquals', '不等于'],
  ['gt', '大于'],
  ['lt', '小于'],
  ['gte', '大于等于'],
  ['lte', '小于等于'],
  ['empty', '为空'],
  ['notEmpty', '不为空'],
];

/// 通用筛选弹窗（漏斗）：结构/交互与隐患台账完全一致。
/// st 当前列表状态；field 列 key；onDone(freshSt) 应用后回调（一般触发重绘）。
function wtOpenFilterPop(st, field, btn, onDone) {
  const close = () => {
    const old = document.getElementById('wtFilterPop');
    if (old) old.remove();
    document.querySelectorAll('.ledger-filter-btn').forEach((b) => b.setAttribute('aria-expanded', 'false'));
  };
  close();
  const cfg = wtFieldCfg(st, field);
  const label = cfg.label || field;
  const cur = (st.filters && st.filters[field]) || wtEmptyFilter();
  const draft = {
    op: cur.op || 'contains',
    text: cur.text || '',
    op2: cur.op2 || '',
    text2: cur.text2 || '',
    combine: cur.combine || 'and',
    values: cur.values ? [...cur.values] : null,
    from: cur.from || '',
    to: cur.to || '',
    status: cur.status || '',
  };
  const dateField = !!cfg.date;
  const textOnly = !!cfg.textOnly;
  const opsList = wtOpsFor(st, field);
  const noText = draft.op === 'empty' || draft.op === 'notEmpty';
  const noText2 = !draft.op2 || draft.op2 === 'empty' || draft.op2 === 'notEmpty';
  const opsHtml = (c) => opsList
    .map(([v, l]) => `<option value="${v}" ${c === v ? 'selected' : ''}>${l}</option>`)
    .join('');
  const sortBtn = (dir, lbl) => {
    const on = st.sort.key === field && st.sort.dir === dir;
    return `<button type="button" class="btn sm ${on ? 'primary' : ''}" data-lfsort="${dir}">${lbl}</button>`;
  };
  const sortDefault = st.sort.isDefault ? !!st.sort.isDefault() : (st.sort.key === (st.defaultSortKey || field) && st.sort.dir === (st.defaultSortDir || 'desc'));
  let h = `<div class="lf-head"><b>筛选 · ${esc(label)}</b><button type="button" class="lf-x" id="lfClose" title="关闭" aria-label="关闭">✕</button></div>`;
  h += `<div class="lf-section"><div class="lf-label">排序</div>
    <div class="lf-sort">${sortBtn('asc', '↑ 升序')}${sortBtn('desc', '↓ 降序')}<button type="button" class="btn sm ${sortDefault ? 'primary' : ''}" data-lfsort="default">↺ 恢复默认</button></div>
    ${st.defaultSortHint ? `<div class="lf-sort-hint">${esc(st.defaultSortHint)}</div>` : ''}</div>`;
  h += `<div class="lf-section"><div class="lf-label">条件</div>
    <div class="lf-oprow"><select class="inp" id="lfOp">${opsHtml(draft.op)}</select></div>
    <input class="inp lf-text" id="lfText" placeholder="输入关键词…（支持首字母）" value="${esc(draft.text)}" ${noText ? 'disabled' : ''}></div>`;
  h += `<div class="lf-section"><div class="lf-label">自定义筛选（第二个条件，可选）</div>
    <div class="lf-oprow lf-combine-row"><select class="inp" id="lfCombine">
      <option value="and" ${draft.combine === 'or' ? '' : 'selected'}>同时满足（与）</option>
      <option value="or" ${draft.combine === 'or' ? 'selected' : ''}>满足任一（或）</option>
    </select></div>
    <div class="lf-oprow" style="margin-top:8px"><select class="inp" id="lfOp2">
      <option value="" ${!draft.op2 ? 'selected' : ''}>（不使用第二条件）</option>
      ${opsHtml(draft.op2)}
    </select></div>
    <input class="inp lf-text" id="lfText2" placeholder="第二个关键词…（支持首字母）" value="${esc(draft.text2)}" ${noText2 ? 'disabled' : ''}></div>`;
  if (dateField) {
    h += `<div class="lf-section"><div class="lf-label">日期范围</div>
      <div class="lf-presets">
        <button type="button" class="btn sm" data-lfpreset="today">今天</button>
        <button type="button" class="btn sm" data-lfpreset="month">本月</button>
        <button type="button" class="btn sm" data-lfpreset="lastmonth">上月</button>
        <button type="button" class="btn sm" data-lfpreset="year">今年</button>
        <button type="button" class="btn sm" data-lfpreset="clear">清除</button>
      </div>
      <div class="lf-dates"><label>从 <input type="date" class="inp" id="lfFrom" value="${esc(draft.from)}"></label><label>至 <input type="date" class="inp" id="lfTo" value="${esc(draft.to)}"></label></div></div>`;
  }
  if (cfg.statusFilter) {
    const opts = cfg.statusOptions || [['open', '未销号'], ['closed', '已销号'], ['long', '超30天未销号']];
    h += `<div class="lf-section"><div class="lf-label">${esc(cfg.statusLabel || '状态')}</div><div class="lf-status">
      <label><input type="radio" name="lfStatus" value="" ${!draft.status ? 'checked' : ''}> 全部</label>
      ${opts.map(([v, l]) => `<label><input type="radio" name="lfStatus" value="${v}" ${draft.status === v ? 'checked' : ''}> ${esc(l)}</label>`).join('')}
    </div></div>`;
  }
  if (!textOnly) {
    // 值列表的计数基于"其他条件已筛过、唯独当前列不筛"的结果，
    // 这样勾某个值之前就能看到它大概会有多少条，而不是拿全量误导。
    const baseSt = Object.assign({}, st, { filters: Object.assign({}, st.filters || {}) });
    delete baseSt.filters[field];
    const countBase = wtFilterRows(st.allRows || st.rows || [], baseSt);
    const vals = wtUniqueValues(countBase, field);
    const selected = draft.values ? new Set(draft.values) : null;
    h += `<div class="lf-section"><div class="lf-label">值列表 <span class="lf-label-hint">支持首字母搜索</span></div>
      <input class="inp lf-vsearch" id="lfValueSearch" placeholder="输入文字或首字母筛选下面的列表…">
      <div class="lf-tools">
        <button type="button" class="btn sm" id="lfAll">全选</button>
        <button type="button" class="btn sm" id="lfNone">清空</button>
        <button type="button" class="btn sm" id="lfInv">反选</button>
      </div><div class="lf-list">`;
    if (!vals.length) h += `<div class="muted" style="padding:8px">没有可选值</div>`;
    for (const v of vals) {
      const checked = selected ? selected.has(v.key) : true;
      const blank = v.key === '__EMPTY__';
      h += `<div class="lf-item" data-label="${esc(String(v.label).toLowerCase())}">
        <label class="lf-item-main"><input type="checkbox" class="lf-check" value="${esc(v.key)}" ${checked ? 'checked' : ''}><span class="lf-item-label">${esc(v.label)}</span><em>${v.count}</em></label>
        <span class="lf-item-acts">
          <button type="button" class="lf-act" data-lfonly="${esc(v.key)}">仅筛选此项</button>
          ${blank ? '<button type="button" class="lf-act" data-lfnonempty="1">筛选非空白</button>' : ''}
        </span>
      </div>`;
    }
    h += `</div></div>`;
  }
  const lfFootHtml = `<div class="lf-foot"><span class="lf-preview" id="lfPreview"></span><button type="button" class="btn sm" id="lfReset">清除此列</button><span class="spacer"></span><button type="button" class="btn primary sm" id="lfApply">应用</button></div>`;
  const holder = document.createElement('div');
  holder.innerHTML = `<div class="ledger-filter-pop" id="wtFilterPop"><div class="lf-body">${h}</div>${lfFootHtml}</div>`;
  const pop = holder.firstElementChild;
  document.body.appendChild(pop);
  btn.setAttribute('aria-expanded', 'true');
  pop.setAttribute('role', 'dialog');
  pop.setAttribute('aria-label', `筛选：${cfg.label || field}`);
  // 打开就把焦点移进面板，键盘用户可以直接操作，不必从页面顶端 Tab 过来。
  const firstInput = pop.querySelector('input:not([type=hidden]), button');
  if (firstInput) firstInput.focus();
  // 面板贴着触发按钮下方弹出，绝不盖住按钮本身：下方放不下就放上方。
  const rect = btn.getBoundingClientRect();
  const gap = 6;
  const popW = pop.offsetWidth;
  let left = rect.left;
  if (left + popW > window.innerWidth - 8) left = window.innerWidth - popW - 8;
  if (left < 8) left = 8;
  let top;
  const below = window.innerHeight - rect.bottom - gap - 8;
  const above = rect.top - gap - 8;
  const popH = pop.offsetHeight;
  if (popH <= below) {
    top = rect.bottom + gap;
  } else if (popH <= above && above >= below) {
    top = rect.top - gap - popH;
  } else {
    if (below >= above) {
      top = rect.bottom + gap;
      pop.style.maxHeight = Math.max(180, below) + 'px';
    } else {
      top = 8;
      pop.style.maxHeight = Math.max(180, above) + 'px';
    }
  }
  pop.style.left = left + 'px';
  pop.style.top = top + 'px';

  // 应用前预览：把面板里正在编辑的条件套到当前数据上，实时告诉用户会筛出多少条，
  // 不用点「应用」再回来数。任何输入/选择变化都重算。
  const previewEl = pop.querySelector('#lfPreview');
  const updatePreview = () => {
    if (!previewEl) return;
    try {
      const tmp = Object.assign({}, st, { filters: Object.assign({}, st.filters || {}) });
      tmp.filters[field] = draft;
      const n = wtFilterRows(st.allRows || st.rows || [], tmp).length;
      const total = (st.allRows || st.rows || []).length;
      previewEl.textContent = `将显示 ${n} / ${total} 条`;
    } catch (_) { previewEl.textContent = ''; }
  };
  pop.addEventListener('input', updatePreview);
  pop.addEventListener('change', updatePreview);
  updatePreview();

  const text = pop.querySelector('#lfText');
  const op = pop.querySelector('#lfOp');
  op.onchange = () => {
    draft.op = op.value;
    const none = draft.op === 'empty' || draft.op === 'notEmpty';
    text.disabled = none;
    if (none) text.value = '';
  };
  text.oninput = () => { draft.text = text.value; };
  const combineEl = pop.querySelector('#lfCombine');
  if (combineEl) combineEl.onchange = () => { draft.combine = combineEl.value; };
  const op2El = pop.querySelector('#lfOp2');
  const text2El = pop.querySelector('#lfText2');
  if (op2El) {
    op2El.onchange = () => {
      draft.op2 = op2El.value;
      const none2 = !draft.op2 || draft.op2 === 'empty' || draft.op2 === 'notEmpty';
      if (text2El) text2El.disabled = none2;
      if (!draft.op2 && text2El) text2El.value = '';
    };
  }
  if (text2El) text2El.oninput = () => { draft.text2 = text2El.value; };
  const from = pop.querySelector('#lfFrom');
  if (from) from.onchange = () => { draft.from = from.value; };
  const to = pop.querySelector('#lfTo');
  if (to) to.onchange = () => { draft.to = to.value; };
  pop.querySelectorAll('[data-lfpreset]').forEach((el) => {
    el.onclick = () => {
      const p = el.dataset.lfpreset;
      const now = new Date();
      // 正在查看历史月份时，「本月 / 上月 / 今年」按该月份算，才对得上当前数据；
      // 「今天」仍按真实今天。没有选定月份时退回今天。
      const bm = /^\d{4}-\d{2}$/.test(String(S.month || '')) ? S.month
        : (/^\d{4}-\d{2}$/.test(String(S.tenantMonth || '')) ? S.tenantMonth : '');
      const base = bm ? new Date(Number(bm.slice(0, 4)), Number(bm.slice(5, 7)) - 1, 1) : now;
      const fmt = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
      let f = '';
      let t = '';
      if (p === 'today') { f = t = fmt(now); }
      else if (p === 'month') {
        f = `${base.getFullYear()}-${String(base.getMonth() + 1).padStart(2, '0')}-01`;
        t = fmt(new Date(base.getFullYear(), base.getMonth() + 1, 0));
      } else if (p === 'lastmonth') {
        const s = new Date(base.getFullYear(), base.getMonth() - 1, 1);
        const e = new Date(base.getFullYear(), base.getMonth(), 0);
        f = fmt(s); t = fmt(e);
      } else if (p === 'year') {
        f = `${base.getFullYear()}-01-01`;
        t = `${base.getFullYear()}-12-31`;
      }
      draft.from = f; draft.to = t;
      if (from) from.value = f;
      if (to) to.value = t;
      updatePreview();
    };
  });
  pop.querySelectorAll('[data-lfsort]').forEach((el) => {
    el.onclick = () => {
      const next = el.dataset.lfsort === 'default'
        ? { key: st.defaultSortKey || field, dir: st.defaultSortDir || 'desc' }
        : { key: field, dir: el.dataset.lfsort };
      // 必须原地写入：台账每次传进来的是临时状态对象（ledgerWtState()），
      // 整体替换 st.sort 只改到临时对象，真正的 L.sort 不会变，排序就“失灵”。
      if (st.sort) {
        st.sort.key = next.key;
        st.sort.dir = next.dir;
      } else {
        st.sort = next;
      }
      close();
      onDone();
    };
  });
  pop.querySelectorAll('input[name="lfStatus"]').forEach((el) => {
    el.onchange = () => { if (el.checked) draft.status = el.value; };
  });
  const boxes = () => [...pop.querySelectorAll('.lf-check')];
  // 搜索值列表后隐藏的项不算在内：全选/清空/反选只作用于眼前可见的项，
  // 否则用户勾了 3 条可见的，结果把搜索隐藏的几十条也一起选了。
  const visibleBoxes = () => boxes().filter((b) => !b.closest('.lf-item') || !b.closest('.lf-item').hidden);
  const syncBoxes = () => {
    const bs = boxes();
    if (!bs.length) return;
    const checked = bs.filter((b) => b.checked).map((b) => b.value);
    draft.values = checked.length === bs.length ? null : (checked.length ? checked : ['__NONE__']);
  };
  boxes().forEach((b) => { b.onchange = syncBoxes; });
  const allBtn = pop.querySelector('#lfAll');
  if (allBtn) allBtn.onclick = () => { visibleBoxes().forEach((b) => { b.checked = true; }); syncBoxes(); };
  const noneBtn = pop.querySelector('#lfNone');
  if (noneBtn) noneBtn.onclick = () => { visibleBoxes().forEach((b) => { b.checked = false; }); syncBoxes(); };
  const invBtn = pop.querySelector('#lfInv');
  if (invBtn) invBtn.onclick = () => { visibleBoxes().forEach((b) => { b.checked = !b.checked; }); syncBoxes(); };
  const applyOnly = (values, opv) => {
    const f = wtEmptyFilter();
    f.op = opv || 'contains';
    if (values && values.length) f.values = values;
    st.filters[field] = f;
    close();
    onDone();
  };
  pop.querySelectorAll('[data-lfonly]').forEach((el) => {
    el.onclick = (e) => {
      e.preventDefault();
      e.stopPropagation();
      applyOnly([el.dataset.lfonly], 'contains');
    };
  });
  pop.querySelectorAll('[data-lfnonempty]').forEach((el) => {
    el.onclick = (e) => {
      e.preventDefault();
      e.stopPropagation();
      applyOnly(null, 'notEmpty');
    };
  });
  const vsearch = pop.querySelector('#lfValueSearch');
  if (vsearch) {
    vsearch.oninput = () => {
      const q = vsearch.value.trim().toLowerCase();
      pop.querySelectorAll('.lf-item').forEach((el) => {
        el.hidden = !!q && !textSearchMatch(el.dataset.label || '', q);
      });
    };
  }
  pop.querySelector('#lfClose').onclick = close;
  pop.querySelector('#lfReset').onclick = () => {
    delete st.filters[field];
    close();
    onDone();
  };
  pop.querySelector('#lfApply').onclick = () => {
    syncBoxes();
    if (wtFilterActive(draft)) st.filters[field] = draft;
    else delete st.filters[field];
    close();
    onDone();
  };
  setTimeout(() => {
    const outside = (e) => {
      if (!pop.contains(e.target) && e.target !== btn) {
        document.removeEventListener('click', outside, true);
        close();
      }
    };
    document.addEventListener('click', outside, true);
  }, 0);
}

/// 通用表格头部：带漏斗按钮的 <th>。cols: [{ key?, label, cls?, title? }]，key 为空表示不可筛选列。
function wtHeadCells(st, cols) {
  const filterBtn = (key, lbl) => {
    const f = st.filters && st.filters[key];
    const active = wtFilterActive(f);
    return `<button type="button" class="ledger-filter-btn ${active ? 'active' : ''}" data-wtfilter="${esc(key)}" title="筛选${esc(lbl)}" aria-label="筛选${esc(lbl)}" aria-expanded="false"><svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2.2 3.2h11.6L9.3 8.6v4.1l-2.6 1.2V8.6L2.2 3.2z"/></svg></button>`;
  };
  return cols.map((c) => {
    if (!c.key) return `<th class="${c.cls || ''}"${c.title ? ` title="${esc(c.title)}"` : ''}>${esc(c.label)}</th>`;
    return `<th class="${c.cls || ''}" data-wtfilterth="${esc(c.key)}"${c.title ? ` title="${esc(c.title)}"` : ''}>${esc(c.label)} ${filterBtn(c.key, c.label)}</th>`;
  }).join('');
}

/// 绑定通用交互：搜索输入、漏斗按钮、清除 chip。refresh() 在状态变化后重绘列表。
// 表格列宽拖拽：拖动表头右边缘调整列宽，按表（key）记忆到本机，下次打开还在。
function attachColumnResize(table, key) {
  if (!table) return;
  const cols = table.querySelectorAll('colgroup col');
  const ths = table.querySelectorAll('thead th');
  if (!cols.length || !ths.length) return;
  let saved = {};
  try { saved = JSON.parse(localStorage.getItem('wb_colw_' + key) || '{}') || {}; } catch (_) { saved = {}; }
  const fixedRuleCols = table.classList.contains('rule-table');
  ths.forEach((th, i) => {
    const col = cols[i];
    // 规则库表格固定走 colgroup 比例；不恢复历史像素宽度，避免其它表串写或旧窄宽把表头压成竖排。
    if (!fixedRuleCols && col && saved[i]) col.style.width = saved[i] + 'px';
    if (th.querySelector('.col-resizer')) return;
    const grip = document.createElement('span');
    grip.className = 'col-resizer';
    grip.title = '拖动调整列宽（会记住）';
    th.appendChild(grip);
    grip.addEventListener('mousedown', (e) => {
      e.preventDefault();
      e.stopPropagation();
      const startX = e.clientX;
      const startW = th.getBoundingClientRect().width;
      const onMove = (ev) => {
        const w = Math.max(48, Math.round(startW + (ev.clientX - startX)));
        if (col) col.style.width = w + 'px';
      };
      const onUp = () => {
        document.removeEventListener('mousemove', onMove);
        document.removeEventListener('mouseup', onUp);
        if (!fixedRuleCols && col) {
          saved[i] = Math.max(48, Math.round(th.getBoundingClientRect().width));
          try { localStorage.setItem('wb_colw_' + key, JSON.stringify(saved)); } catch (_) { /* 隐私模式忽略 */ }
        }
      };
      document.addEventListener('mousemove', onMove);
      document.addEventListener('mouseup', onUp);
    });
  });
}

// 搜索命中标黄：只处理表格里的文本节点，不碰按钮/输入框，重绘后自动重算。
// 拼音首字母搜索无法高亮原文（原文里没有那几个字母），属正常降级。
function wtHighlight(root, query) {
  const q = String(query || '').trim();
  const tables = root.querySelectorAll('table.tbl');
  tables.forEach((tbl) => {
    tbl.querySelectorAll('mark.wt-hit').forEach((m) => {
      m.replaceWith(document.createTextNode(m.textContent));
    });
  });
  if (!q) return;
  const lq = q.toLowerCase();
  tables.forEach((tbl) => {
    const walker = document.createTreeWalker(tbl, NodeFilter.SHOW_TEXT, {
      acceptNode: (n) => {
        if (!n.nodeValue || n.nodeValue.toLowerCase().indexOf(lq) < 0) return NodeFilter.FILTER_REJECT;
        const p = n.parentElement;
        if (p && /^(MARK|BUTTON|INPUT|SCRIPT|STYLE)$/.test(p.tagName)) return NodeFilter.FILTER_REJECT;
        return NodeFilter.FILTER_ACCEPT;
      },
    });
    const nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    nodes.forEach((node) => {
      const txt = node.nodeValue;
      const frag = document.createDocumentFragment();
      let pos = 0;
      let idx = txt.toLowerCase().indexOf(lq);
      while (idx >= 0) {
        if (idx > pos) frag.appendChild(document.createTextNode(txt.slice(pos, idx)));
        const mark = document.createElement('mark');
        mark.className = 'wt-hit';
        mark.textContent = txt.slice(idx, idx + q.length);
        frag.appendChild(mark);
        pos = idx + q.length;
        idx = txt.toLowerCase().indexOf(lq, pos);
      }
      if (pos < txt.length) frag.appendChild(document.createTextNode(txt.slice(pos)));
      node.parentNode.replaceChild(frag, node);
    });
  });
}

function wtBind(root, st, kind, refresh) {
  if (!root) return;
  // 同一页有多张表（如规则库三个页签）时，把列宽拖拽绑到本工具条所属面板的表，不能串到第一张表。
  const wtSearchEl = root.querySelector(`[data-wtsearch="${kind}"]`);
  let wtTableEl = null;
  for (let el = wtSearchEl; el && el !== root; el = el.parentElement) {
    const next = el.nextElementSibling;
    if (next && next.classList && next.classList.contains('table-wrap')) {
      wtTableEl = next.querySelector('table.tbl');
      break;
    }
  }
  attachColumnResize(wtTableEl || root.querySelector('table.tbl'), kind);
  // 搜索框重建后把焦点和光标还回来。承租页/实测页的 refresh 是 async 的：
  // 数据回来才重建整页，如果像以前一样在 refresh() 后立刻找焦点，
  // 那时旧输入框还在、新页面还没来，等页面重建后焦点就丢了（只能输入一个字母）。
  const boundPage = S.page;
  const refreshAndRestore = () => {
    // B03：切页或原 DOM 已摘下后，旧防抖计时器直接作废，不重画旧页也不抢焦点。
    if (S.page !== boundPage || !root.isConnected) return;
    const done = () => {
      if (S.page !== boundPage || !root.isConnected) return;
      const again = root.querySelector(`[data-wtsearch="${kind}"]`);
      if (!again) return;
      again.focus({ preventScroll: true });
      const n = String(st.search || '').length;
      try { again.setSelectionRange(n, n); } catch (e) { /* type=date 等无 selection */ }
      wtHighlight(root, st.search);
      wtSaveState(kind, st);
    };
    const p = refresh();
    if (p && typeof p.then === 'function') p.then(done, done);
    else done();
  };
  const search = root.querySelector(`[data-wtsearch="${kind}"]`);
  if (search) {
    let timer = null;
    search.addEventListener('input', (e) => {
      st.search = search.value;
      // 同步显示清空按钮
      const clearBtn = root.querySelector(`[data-wtsearchclear="${kind}"]`);
      if (clearBtn) clearBtn.hidden = !st.search;
      // 中文拼音还在输入法里组合时不重绘，否则拼音候选会被打断。
      if (e.isComposing) return;
      // 停止输入后再重绘：每敲一个字就重建整页会销毁输入框，连续输入会被打断。
      clearTimeout(timer);
      timer = setTimeout(refreshAndRestore, 200);
    });
    search.addEventListener('compositionend', () => {
      clearTimeout(timer);
      timer = setTimeout(refreshAndRestore, 60);
    });
    search.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        clearTimeout(timer);
        refreshAndRestore();
      }
    });
  }
  const searchClear = root.querySelector(`[data-wtsearchclear="${kind}"]`);
  if (searchClear) searchClear.onclick = () => {
    st.search = '';
    if (search) search.value = '';
    refreshAndRestore();
  };
  root.querySelectorAll('[data-wtfilter]').forEach((btn) => {
    btn.onclick = (e) => {
      e.stopPropagation();
      wtOpenFilterPop(st, btn.dataset.wtfilter, btn, refreshAndRestore);
    };
  });
  // 表头任意位置都能打开筛选：漏斗图标只有 24px，又在 sticky 表头里，经常点不中。
  root.querySelectorAll('[data-wtfilterth]').forEach((th) => {
    const key = th.dataset.wtfilterth;
    if (!key) return;
    th.style.cursor = 'pointer';
    th.addEventListener('click', (e) => {
      if (e.target.closest('[data-wtfilter]')) return; // 图标自己的点击已处理
      e.stopPropagation();
      const btn = th.querySelector('[data-wtfilter]') || th;
      wtOpenFilterPop(st, key, btn, refreshAndRestore);
    });
  });
  root.querySelectorAll('[data-wtclear]').forEach((chip) => {
    chip.onclick = () => {
      const [_, key] = String(chip.dataset.wtclear).split(':');
      if (key === '__search') st.search = '';
      else delete st.filters[key];
      refreshAndRestore();
    };
  });
  const clearAll = root.querySelector(`[data-wtclearall="${kind}"]`);
  if (clearAll) clearAll.onclick = () => { st.search = ''; st.filters = {}; refreshAndRestore(); };
  const clearChips = root.querySelector(`[data-wtclearallchips="${kind}"]`);
  if (clearChips) clearChips.onclick = () => { st.search = ''; st.filters = {}; refreshAndRestore(); };
  // 更新计数文本（重绘后调用）
  const count = root.querySelector(`[data-wtcount="${kind}"]`);
  if (count && st._lastCount) count.textContent = st._lastCount;
}

// ==================== 隐患台账 ====================
// 与 Excel 表头一致的 6 列（发现日期、楼宇名称、问题描述、销号日期、整改人、备注）；
// 来源、系统等放在隐藏字段里，不占导出列。
const LEDGER_FIELDS = ['发现日期', '楼宇名称', '问题描述', '销号日期', '维修人员', '备注'];
// 数据字段仍叫「维修人员」（旧数据/同步/报告兼容），界面统一显示为「整改人」。
const LEDGER_FIELD_LABELS = { '维修人员': '整改人' };
const ledgerFieldLabel = (field) => LEDGER_FIELD_LABELS[field] || field;
const LEDGER_SOURCE_CLASS = {
  '楼栋实测': 'src-fire',
  '承租单位': 'src-tenant',
  'Excel导入': 'src-excel',
  '手工': 'src-manual',
};
let L = null;
// 台账内存数据是否仍是最新（任何业务写请求或同步变更都会把此标志置 false，回访时若 true 立即呈现再后台校验）。
let _ledgerFresh = false;
// 每日巡检页借用台账弹窗时提供的人员库/元数据宿主（避免未去过台账页时 L 为 null 丢人员库写入）。
let _ledgerMetaOverride = null;
// 每日巡检页面本地状态（照片和隐患都不进 localStorage 缓存，每次以服务端落库数据为准）。
let D = null;

// 台账状态 → 通用表格组件的桥接：字段配置、全部行、状态对象。
// 筛选/排序/搜索逻辑全部走 wt* 通用实现，台账只保留批量勾选等附加能力。
const ledgerEmptyFilter = wtEmptyFilter;
function ledgerWtState() {
  return {
    search: L.search,
    filters: L.filters,
    sort: L.sort,
    fields: LEDGER_FIELDS.map((key) => ({
      key,
      label: ledgerFieldLabel(key),
      date: key === '发现日期' || key === '销号日期',
      textOnly: key === '问题描述' || key === '备注',
    })),
    allRows: L.rows,
    rows: L.rows,
    defaultSortKey: '发现日期',
    defaultSortDir: 'desc',
    defaultSortHint: '默认按发现日期从新到旧',
  };
}

// 兼容旧引用
const LEDGER_FILTER_OPS = WT_TEXT_OPS;
const LEDGER_TEXT_OPS = WT_TEXT_OPS;
const LEDGER_DATE_OPS = WT_DATE_OPS;

function ledgerOpsFor(field) {
  return wtOpsFor(ledgerWtState(), field);
}

function ledgerOpLabel(op) {
  return wtOpLabel(op);
}

function ledgerMatchCondition(val, op, text) {
  return wtMatchCondition(val, op, text);
}

function ledgerMatchText(raw, f) {
  return wtMatchText(raw, f);
}

function ledgerState(project, data) {
  const rawRows = Array.isArray(data && data['记录']) ? data['记录'] : [];
  // 一次性预计算搜索文本与 slim 省略字段别名（只在加载/刷新时算一次，之后筛选/勾选零重复拼装）。
  const rows = rawRows.map((r) => {
    if (r['来源'] && r['来源'] !== '手工') {
      if (r['来源键'] == null) r['来源键'] = r['id'];
      if (r['来源记录'] == null) r['来源记录'] = r['来源ID'] || '';
      if (r['来源月份'] == null) r['来源月份'] = r['月份'] || '';
    }
    r._wtText = LEDGER_FIELDS.map((f) => String(r[f] || '')).join(' ');
    return r;
  });
  const st = {
    project,
    rows,
    meta: (data && data['元数据']) || {},
    stats: (data && data['统计']) || {},
    filters: {},
    sort: { key: '发现日期', dir: 'desc' },
    search: '',
    selected: new Set(),
    focusSearch: false,
    limit: 100,
  };
  wtLoadState('ledger', st);
  return st;
}

function ledgerIsTenant(name) {
  const m = _ledgerMetaOverride || (L && L.meta);
  const list = (m && m['承租单位']) || [];
  const n = String(name || '').trim();
  return list.some((x) => String(x || '').trim() === n);
}

function ledgerDaysOpen(row) {
  if (row['销号日期']) return 0;
  const raw = String(row['发现日期'] || '');
  if (!/^\d{4}-\d{2}-\d{2}$/.test(raw)) return 0;
  const d = new Date(raw + 'T00:00:00');
  if (isNaN(d.getTime())) return 0;
  const now = new Date();
  const today = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  return Math.max(0, Math.floor((today - d) / 86400000));
}

function ledgerIsLong(row) {
  return !row['销号日期'] && ledgerDaysOpen(row) > 30;
}

function ledgerFilterActive(f) {
  return wtFilterActive(f);
}

function ledgerFilterChipLabel(f) {
  return wtFilterChipLabel(f);
}

function ledgerFilteredRows() {
  if (!L) return [];
  // 记忆化缓存：filters/sort/search 未变时直接复用上次结果，不再为 1.4 万行每次重新拼装和排序。
  const sig = JSON.stringify([L.filters, L.sort, L.search]);
  if (L._filterCache && L._filterCache.sig === sig) return L._filterCache.all;
  const all = wtFilterRows(L.rows, ledgerWtState());
  L._filterCache = { sig, all };
  return all;
}

/// 台账分页：筛选/排序/搜索变化时回到第一页，其余时候只渲染前 limit 行，
/// 避免一次性把几千行拼进 DOM 拖慢切页与搜索。
function ledgerVisibleRows() {
  const all = ledgerFilteredRows();
  const sig = JSON.stringify([L.filters, L.sort, L.search]);
  if (L._sig !== sig) {
    L._sig = sig;
    L.limit = 100;
  }
  const limit = L.limit || 100;
  return { all, rows: all.slice(0, limit), hasMore: all.length > limit };
}

function ledgerMoreHtml(shown, total) {
  if (total <= shown) return '';
  return `<div class="ledger-more" style="text-align:center;padding:10px 0"><button type="button" class="btn sm" id="ledgerMoreBtn">加载更多（还有 ${total - shown} 条）</button></div>`;
}

function ledgerSortRows(rows) {
  return wtSortRows(rows, ledgerWtState());
}

function ledgerUniqueValues(field) {
  return wtUniqueValues(L.rows, field);
}

function ledgerSourceBadge(row) {
  const src = row['来源'] || '手工';
  const cls = LEDGER_SOURCE_CLASS[src] || 'src-manual';
  const deleted = row['源已删除'] ? '<span class="ledger-src-deleted">源已删除</span>' : '';
  return `<span class="ledger-src ${cls}" title="来源：${esc(src)}">${esc(src)}</span>${deleted}`;
}

/// 来源记录在后端是对象（{月份,楼栋,系统} / {月份,承租单位}），
/// 详情页以前直接字符串拼接，会显示 [object Object]。
function ledgerSourceRecordText(v) {
  if (v == null || v === '') return '';
  if (typeof v === 'string') return v;
  if (typeof v === 'object') {
    const month = String(v['月份'] || '').trim();
    const where = String(v['楼栋'] || v['承租单位'] || '').trim();
    const sys = String(v['系统'] || '').trim();
    const parts = [month, where, sys].filter(Boolean);
    if (parts.length) return parts.join(' · ');
    try { return JSON.stringify(v); } catch (e) { return ''; }
  }
  return String(v);
}

function ledgerMetricsHtml() {
  let closed = 0;
  let open = 0;
  let long = 0;
  let thisMonth = 0;
  const month = todayStr().slice(0, 7);
  for (const row of L.rows) {
    if (row['销号日期']) closed++;
    else {
      open++;
      if (ledgerIsLong(row)) long++;
    }
    if (String(row['发现日期'] || '').startsWith(month)) thisMonth++;
  }
  const item = (k, v, cls) => `<div class="ledger-stat ${cls || ''}"><span class="k">${k}</span><b>${v}</b></div>`;
  return statsBarHtml([
    { k: '台账总数', v: L.rows.length },
    { k: '未销号', v: open, cls: 'is-warn' },
    { k: '已销号', v: closed, cls: 'is-ok' },
    { k: '超30天未销号', v: long, cls: 'is-warn' },
    { k: '本月新增', v: thisMonth },
    { k: '来源已删除', v: L.stats['源记录已删除'] || 0 },
  ]);
}

/// 统一线性 SVG 按钮图标（与侧边栏导航图标同风格：1.8px 描边、currentColor 随主题变色，不依赖外部图片）。
function uiIco(name) {
  const paths = {
    doc: '<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6M8 13h8M8 17h5"/>',
    download: '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="M7 10l5 5 5-5M12 15V3"/>',
    plus: '<path d="M12 5v14M5 12h14"/>',
    save: '<path d="M19 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h11l5 5v11a2 2 0 0 1-2 2z"/><path d="M17 21v-8H7v8M7 3v5h8"/>',
    trash: '<path d="M3 6h18M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2m3 0v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/>',
    box: '<path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><path d="M3.3 7l8.7 5 8.7-5M12 22V12"/>',
    broom: '<path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.1.1a2 2 0 1 1-2.83 2.83l-.1-.1a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 8.2 19.4a1.65 1.65 0 0 0-1.82.33l-.1.1a2 2 0 1 1-2.83-2.83l.1-.1a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H2a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 8.2a1.65 1.65 0 0 0-.33-1.82l-.1-.1a2 2 0 1 1 2.83-2.83l.1.1a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V2a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.1-.1a2 2 0 1 1 2.83 2.83l-.1.1a1.65 1.65 0 0 0-.33 1.82V9c.2.61.77 1.02 1.4 1H22a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/><circle cx="12" cy="12" r="3"/>',
    restore: '<path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/>',
    log: '<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6M16 13H8M16 17H8"/>',
    upload: '<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><path d="M17 8l-5-5-5 5M12 3v12"/>',
    home: '<path d="M3 10.5L12 3l9 7.5"/><path d="M5 9.5V20a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V9.5"/><path d="M9 21v-6h6v6"/>',
    flame: '<path d="M12 22c4.4 0 7.5-2.8 7.5-6.8 0-2.8-1.6-4.9-3.2-6.5-.4 1.1-1.2 2-2.2 2.2.2-2.9-1.4-6.4-4.6-8.9.3 2.8-1 4.6-2.4 6.4C5.8 10.4 4.5 12.3 4.5 15c0 4 3.1 7 7.5 7z"/>',
    building: '<path d="M4 21h16M6 21V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v17M10 7h1M13 7h1M10 11h1M13 11h1M10 15h1M13 15h1"/>',
    edit: '<path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/>',
    book: '<path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20"/><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z"/><path d="M9 7h6"/>',
    folder: '<path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/>',
    spark: '<path d="M12 3l2.4 6.2L21 11l-6.6 1.8L12 19l-2.4-6.2L3 11l6.6-1.8z"/>',
    calendar: '<rect x="3" y="4" width="18" height="18" rx="2"/><path d="M16 2v4M8 2v4M3 10h18M8.5 15l2.5 2.5 4.5-4.5"/>',
    camera: '<path d="M23 19a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4l2-3h6l2 3h4a2 2 0 0 1 2 2z"/><circle cx="12" cy="13" r="4"/>',
    rotLeft: '<path d="M3 2v6h6"/><path d="M3.5 8A9 9 0 1 1 3 14"/>',
    rotRight: '<path d="M21 2v6h-6"/><path d="M20.5 8A9 9 0 1 0 21 14"/>'
  };
  const d = paths[name] || paths.doc;
  return `<svg class="ui-ico" viewBox="0 0 24 24" aria-hidden="true">${d}</svg>`;
}

/// 全站按钮前缀贴纸 emoji → 统一线性 SVG 图标自动装饰：
/// 只处理 <button> 开头文本节点里的常见图标符号（已有 .ui-ico 或标记过的跳过），不改按钮文字与任何事件绑定。
const BTN_EMOJI_ICON_MAP = [
  ['📄', 'doc'], ['📥', 'download'], ['📤', 'upload'], ['📷', 'box'], ['➕', 'plus'], ['＋', 'plus'],
  ['💾', 'save'], ['🗑️', 'trash'], ['🗑', 'trash'], ['♻️', 'restore'], ['♻', 'restore'], ['📜', 'log'],
  ['🧹', 'broom'], ['📁', 'folder'], ['🧯', 'flame'], ['📦', 'box'],
];
function decorateButtonIcons(root) {
  const scope = root || document;
  const buttons = [];
  if (scope.tagName === 'BUTTON') buttons.push(scope);
  if (scope.querySelectorAll) buttons.push(...scope.querySelectorAll('button'));
  for (const btn of buttons) {
    if (!btn || btn.dataset.icoPolished === '1') continue;
    btn.dataset.icoPolished = '1';
    if (btn.querySelector('.ui-ico')) continue;
    for (const node of Array.from(btn.childNodes)) {
      if (node.nodeType !== Node.TEXT_NODE) continue;
      const raw = node.nodeValue || '';
      const trimmedLeft = raw.replace(/^\s+/, '');
      if (!trimmedLeft) continue;
      const hit = BTN_EMOJI_ICON_MAP.find(([em]) => trimmedLeft.startsWith(em));
      if (hit) {
        const restText = trimmedLeft.slice(hit[0].length).replace(/^\s+/, '');
        const wrap = document.createElement('span');
        wrap.innerHTML = uiIco(hit[1]);
        const svgEl = wrap.firstElementChild;
        if (svgEl) btn.insertBefore(svgEl, node);
        node.nodeValue = restText;
      }
      break;
    }
  }
}

const TITLE_EMOJI_ICON_MAP = [
  ['📅', 'calendar'],
  ['🏠', 'home'], ['🧯', 'flame'], ['🏬', 'building'], ['📝', 'edit'], ['📒', 'book'], ['📚', 'book'],
  ['🗂️', 'folder'], ['🗂', 'folder'], ['💾', 'save'], ['📒', 'book'],
];
const CARD_TITLE_EMOJI_MAP = [
  ['📁', 'folder'], ['📦', 'box'], ['📷', 'box'], ['♻️', 'restore'], ['♻', 'restore'], ['📜', 'log'],
  ['🗑️', 'trash'], ['🗑', 'trash'], ['👋', 'spark'], ['🏬', 'building'], ['🧹', 'broom'],
];
function decorateHeadingIcons(root, selector, mapTable) {
  const scope = root || document;
  const els = [];
  if (scope.matches && scope.matches(selector)) els.push(scope);
  if (scope.querySelectorAll) els.push(...scope.querySelectorAll(selector));
  for (const el of els) {
    if (el.dataset.titleIcoDone === '1') continue;
    el.dataset.titleIcoDone = '1';
    if (el.querySelector(':scope > svg.ui-ico')) continue;
    for (const node of Array.from(el.childNodes)) {
      if (node.nodeType !== Node.TEXT_NODE) continue;
      const raw = node.nodeValue || '';
      const leftTrim = raw.replace(/^\s+/, '');
      if (!leftTrim) continue;
      const hit = mapTable.find(([em]) => leftTrim.startsWith(em));
      if (hit) {
        const rest = leftTrim.slice(hit[0].length).replace(/^\s+/, '');
        // 标题里若已插入 ${uiIco(...)} 模板生成 svg 或文字后直接拼接，统一插入 SVG DOM 节点在文字节点之前
        const wrap = document.createElement('span');
        wrap.innerHTML = uiIco(hit[1]);
        const svg = wrap.firstElementChild;
        if (svg) el.insertBefore(svg, node);
        node.nodeValue = rest;
      }
      break;
    }
  }
}
function decorateAllUiIcons(root) {
  decorateButtonIcons(root);
  decorateHeadingIcons(root, 'h1.page-title', TITLE_EMOJI_ICON_MAP);
  decorateHeadingIcons(root, '.card-title', CARD_TITLE_EMOJI_MAP);
}
(function bootButtonIconDecorator() {
  const start = () => {
    try {
      decorateAllUiIcons(document);
      if (window.__btnIconObserver) return;
      const obs = new MutationObserver((muts) => {
        for (const m of muts) {
          for (const n of m.addedNodes || []) {
            if (n && n.nodeType === Node.ELEMENT_NODE) decorateAllUiIcons(n);
          }
        }
      });
      window.__btnIconObserver = obs;
      if (document.body) obs.observe(document.body, { childList: true, subtree: true });
    } catch (e) { /* 装饰失败不影响任何业务功能 */ }
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start, { once: true });
  else start();
})();

/// 全站统一的统计条：一整行、单元格之间用竖线分隔（隐患台账同款）。
/// 各页面的统计卡都必须走这里，改样式只改 .ledger-stats 一处。
function statsBarHtml(items) {
  const item = (it) => `<div class="ledger-stat ${it.cls || ''}"><span class="k">${it.k}</span><b>${it.v}</b></div>`;
  // 列数由 CSS 的 auto-fit 自适应网格按宽度均匀分配，窄屏自动整齐换行不挤扁数字。
  return `<div class="ledger-stats">${items.map(item).join('')}</div>`;
}

/// 整改人名单里的占位符：历史数据有人把「/」「-」当空值填进去，
/// 显示和点选时都要过滤掉，避免出现一个名为「/」的假整改人。
const STAFF_PLACEHOLDERS = new Set(['/', '／', '-', '—', '–', '无', '暂无', 'N/A', 'n/a', 'NA', 'na']);
function cleanStaffNames(arr) {
  return [...new Set((Array.isArray(arr) ? arr : [])
    .map((x) => String(x == null ? '' : x).trim())
    .filter((x) => x && !STAFF_PLACEHOLDERS.has(x)))];
}

function ledgerStaffLibrary() {
  const m = _ledgerMetaOverride || (L && L.meta);
  const list = (m && (m['人员库'] || m['维修人员'])) || [];
  return cleanStaffNames(list);
}

/// 台账里填了名单外的整改人：立即写回项目「人员库」，
/// 基础信息管理里马上能看到，不用再手工去加一遍。
async function ensureLedgerStaffInLibrary(name) {
  const n = String(name || '').trim();
  const metaHost = _ledgerMetaOverride || (L && L.meta);
  if (!n || !metaHost || typeof metaHost !== 'object') return true;
  if (ledgerStaffLibrary().includes(n)) return true;
  if (!Array.isArray(metaHost['人员库'])) metaHost['人员库'] = [];
  if (!metaHost['人员库'].includes(n)) metaHost['人员库'].push(n);
  const r = await api('/api/project/staff/add', { project: S.project, name: n });
  if (!r.ok) {
    metaHost['人员库'] = metaHost['人员库'].filter((x) => x !== n);
    toast('写入整改人名单失败：' + (r.error || '未知错误'), true);
    return false;
  }
  if (Array.isArray(r.data)) metaHost['人员库'] = r.data;
  return true;
}

function ledgerStaffChips(selected) {
  const chosen = new Set(typeof selected === 'string' ? parseStaffText(selected) : (selected || []));
  const names = [...ledgerStaffLibrary()];
  for (const n of chosen) if (!names.includes(n)) names.push(n);
  return names.map((name) => `<button type="button" class="staff-chip ${chosen.has(name) ? 'is-on' : ''}" data-staff="${esc(name)}">${esc(name)}</button>`).join('');
}

function parseStaffText(text) {
  return String(text || '')
    .split(/[、,，;/\s]+/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function ledgerDatalistsHtml() {
  const buildings = (L.meta['楼栋'] || []).concat(L.meta['承租单位'] || []);
  const uniq = (arr) => [...new Set(arr.map((x) => String(x || '').trim()).filter(Boolean))];
  return `<datalist id="ledgerBuildingOptions">${uniq(buildings).map((x) => `<option value="${esc(x)}"></option>`).join('')}</datalist>`;
}

/// 楼宇名称候选（楼栋 + 承租单位），台账里「楼宇名称」下拉用，必须匹配其中之一。
function ledgerBuildingNames(meta) {
  const m = (meta && typeof meta === 'object' && !Array.isArray(meta)) ? meta : (L ? L.meta : {});
  const arr = (m['楼栋'] || []).concat(m['承租单位'] || []);
  return [...new Set(arr.map((x) => String(x || '').trim()).filter(Boolean))].sort(nameCmp);
}

// 备注快捷常用语库（全局共用，存 data/note_library.json）。进入台账时懒加载一次。
let NOTE_LIBRARY = null;
async function ensureNoteLibrary() {
  if (NOTE_LIBRARY) return NOTE_LIBRARY;
  const r = await api('/api/note/library');
  NOTE_LIBRARY = (r.ok && Array.isArray(r.data)) ? r.data : [];
  return NOTE_LIBRARY;
}
/// 备注里填了库外的新词：保存时并入全局库，下次即可点选（同整改人名册的处理）。
async function ensureNoteInLibrary(text) {
  const t = String(text || '').trim();
  if (!t || !NOTE_LIBRARY) return;
  if (NOTE_LIBRARY.includes(t)) return;
  NOTE_LIBRARY.push(t);
  const r = await api('/api/note/library/save', { notes: NOTE_LIBRARY });
  if (!r.ok) {
    NOTE_LIBRARY = NOTE_LIBRARY.filter((x) => x !== t);
    return;
  }
  if (Array.isArray(r.data)) NOTE_LIBRARY = r.data;
}

// 来源条目的问题事实由检查记录决定，台账里只读；只有销号日期/维修人员/备注可改。
const LEDGER_FACT_FIELDS = ['发现日期', '楼宇名称', '问题描述'];

function ledgerHasSource(row) {
  return !!(row && (row['来源键'] || row['来源ID'] || row['来源'] === '楼栋实测' || row['来源'] === '承租单位'));
}

// /api/ledger 后端以「来源 === 手工」标识手工新增行（id 为 manual:...），非手工行不提供台账删除入口。
function ledgerIsManualRow(row) {
  if (!row) return false;
  if (row['来源'] === '手工' || row.source_kind === 'manual') return true;
  return !row['来源'] && !ledgerHasSource(row);
}

function ledgerRowHtml(row) {
  const id = esc(row.id || '');
  const selected = L.selected.has(row.id);
  const open = !row['销号日期'];
  const long = ledgerIsLong(row);
  const cls = ['ledger-row', open ? 'is-open' : 'is-closed', long ? 'is-long' : '', row['源已删除'] ? 'is-source-deleted' : '', selected ? 'is-selected' : ''].filter(Boolean).join(' ');
  const date = esc(row['发现日期'] || '');
  const building = esc(row['楼宇名称'] || '');
  const desc = esc(row['问题描述'] || '');
  const close = row['销号日期'] || '';
  // 未销号显示「未销号」；已销号但没填整改人就留空，跟详情页一致，不再显示「未指派」。
  const staffText = parseStaffText(row['维修人员']).join(' ');
  // 整改人列只显示真实整改人姓名（未填显示 —），未销号状态由「销号日期」列表达，不再串列重复显示。
  const staff = staffText
    ? `<span class="ledger-staff-text">${esc(staffText)}</span>`
    : '<span class="muted">—</span>';
  const note = row['备注'] ? esc(row['备注']) : '<span class="muted">—</span>';
  const locked = ledgerHasSource(row);
  const delHtml = ledgerIsManualRow(row) ? `<button class="btn sm danger" data-delrow="${id}">删除</button>` : '';
  const cell = (field, html, extraClass) => {
    if (locked && LEDGER_FACT_FIELDS.includes(field)) {
      return `<td class="ledger-cell is-locked ${extraClass || ''}" title="来自检查记录，录入内容只读；台账里只能销号">${html}</td>`;
    }
    return `<td class="ledger-cell ${extraClass || ''}">${html}</td>`;
  };
  const closeHtml = close
    ? `<span class="ledger-date">${esc(close)}</span><span class="pill pill-ok ledger-pill">已销号</span>`
    : `<span class="pill pill-warn ledger-pill">未销号</span><span class="ledger-days ${long ? 'is-long' : ''}">${ledgerDaysOpen(row)} 天</span>`;
  return `<tr class="${cls}" data-id="${id}">
    <td class="ledger-check-cell"><input type="checkbox" class="ledger-row-check" data-id="${id}" ${selected ? 'checked' : ''}></td>
    ${cell('发现日期', `<span class="cell-text">${date}</span>`)}
    ${cell('楼宇名称', `<span class="cell-text">${building}</span>${ledgerSourceBadge(row)}`)}
    ${cell('问题描述', `<div class="ledger-problem">${desc}</div>`, 'ledger-desc-cell')}
    ${cell('销号日期', closeHtml)}
    ${cell('维修人员', staff)}
    ${cell('备注', `<span class="cell-text ledger-note"${row['备注'] ? ` title="${esc(row['备注'])}"` : ''}>${note}</span>`)}
    <td class="ledger-ops"><button class="btn sm" data-viewrow="${id}">查看</button><button class="btn sm" data-editrow="${id}">${locked ? '销号' : '编辑'}</button>${delHtml}</td>
  </tr>`;
}

function ledgerTableHtml(rows) {
  const filterBtn = (field) => {
    const label = ledgerFieldLabel(field);
    const active = ledgerFilterActive(L.filters[field]);
    return `<button type="button" class="ledger-filter-btn ${active ? 'active' : ''}" data-filter="${field}" title="筛选${label}" aria-label="筛选${label}" aria-expanded="false"><svg viewBox="0 0 16 16" aria-hidden="true"><path d="M2.2 3.2h11.6L9.3 8.6v4.1l-2.6 1.2V8.6L2.2 3.2z"/></svg></button>`;
  };
  const heads = [
    ['发现日期', 'ledger-col-date'],
    ['楼宇名称', 'ledger-col-building'],
    ['问题描述', 'ledger-col-desc'],
    ['销号日期', 'ledger-col-close'],
    ['维修人员', 'ledger-col-staff'],
    ['备注', 'ledger-col-note'],
  ];
  const headTitle = {
    '维修人员': '实际整改人，最多两人；新增名字会自动写入基础库',
  };
  const body = rows.length
    ? rows.map(ledgerRowHtml).join('')
    : `<tr><td colspan="9" class="ledger-empty">${L.rows.length ? '没有符合当前筛选条件的记录。' : '台账还是空的：点上方「＋ 新增隐患」添加。'}</td></tr>`;
  return `<div class="table-wrap ledger-table-wrap">
    <table class="tbl ledger-tbl">
      <colgroup>
        <col style="width:32px"><col style="width:100px"><col style="width:102px">
        <col><col style="width:100px"><col style="width:88px"><col style="width:80px"><col style="width:176px">
      </colgroup>
      <thead><tr>
        <th class="ledger-check-cell"><input type="checkbox" id="ledgerCheckAll" title="全选当前筛选结果"></th>
        ${heads.map(([f, c]) => `<th class="${c}" data-ledgerfilterth="${f}"${headTitle[f] ? ` title="${headTitle[f]}"` : ''}>${ledgerFieldLabel(f)} ${filterBtn(f)}</th>`).join('')}
        <th class="ledger-ops">操作</th>
      </tr></thead>
      <tbody>${body}</tbody>
    </table>
  </div>`;
}

function ledgerChipsHtml() {
  const chips = [];
  if (L.search) chips.push(`<button type="button" class="ledger-chip" data-clearchip="__search">搜索：${esc(L.search)} ✕</button>`);
  for (const field of LEDGER_FIELDS) {
    const f = L.filters[field];
    if (!ledgerFilterActive(f)) continue;
    chips.push(`<button type="button" class="ledger-chip" data-clearchip="${field}">${ledgerFieldLabel(field)}：${esc(ledgerFilterChipLabel(f))} ✕</button>`);
  }
  return chips.length ? `<div class="ledger-chips">${chips.join('')}<button type="button" class="btn sm" id="ledgerClearChips">清除全部</button></div>` : '';
}

function ledgerBulkBarHtml() {
  const sel = L.selected.size;
  if (!sel) return '';
  return `<div class="ledger-bulkbar" id="ledgerBulkBar"><b>已选 ${sel} 条</b>
    <button type="button" class="btn sm primary" id="ledgerBulkClose">批量销号</button>
    <button type="button" class="btn sm danger" id="ledgerBulkDelete">删除</button>
    <button type="button" class="btn sm" id="ledgerBulkClear">取消选择</button></div>`;
}

function ledgerHtml() {
  const { rows, all } = ledgerVisibleRows();
  return `<div class="page-head sticky-head ledger-head" title="来源条目只读，可登记销号/整改人/备注；要改内容请到来源记录。">
    <div class="page-bar-left">
      <h1 class="page-title">${uiIco('book')} 隐患台账</h1>
      <span class="page-bar-summary">共 ${L.rows.length} 条</span>
    </div>
    <div class="page-actions">
      <button type="button" class="btn primary" id="ledgerAdd">${uiIco('plus')}新增隐患</button>
      <button type="button" class="btn" id="ledgerExport">${uiIco('download')}导出 Excel</button>
    </div>
  </div>
  ${ledgerMetricsHtml()}
  <div class="ledger-panel">
    <div class="ledger-toolbar">
      <div class="ledger-searchbox">
        <span class="ledger-search-ico">🔍</span>
        <input id="ledgerSearch" class="ledger-search" placeholder="搜索楼栋、问题、整改人（支持首字母）" value="${esc(L.search)}">
        <button type="button" class="ledger-search-clear" id="ledgerSearchClear" title="清空搜索" aria-label="清空搜索" ${L.search ? '' : 'hidden'}>✕</button>
      </div>
      <span class="ledger-count" id="ledgerCount">显示 ${rows.length} / ${all.length} 条</span>
      <button type="button" class="btn sm" id="ledgerClear">清除全部筛选</button>
      <span class="spacer"></span>
        <span class="ledger-hint">点 ▼ 筛选 · 点列名排序</span>
    </div>
    <div id="ledgerChipsHost">${ledgerChipsHtml()}</div>
    <div id="ledgerBulkHost">${ledgerBulkBarHtml()}</div>
    <div id="ledgerTableHost">${ledgerTableHtml(rows)}${ledgerMoreHtml(rows.length, all.length)}</div>
  </div>
  <div class="ledger-foot">${ledgerFootText(all.length)}</div>
  ${ledgerDatalistsHtml()}`;
}

/// 只重绘表格、筛选 chip、计数和批量条，不动搜索框。
/// 这样输入中文时（拼音还没上屏）不会被整页重绘打断。
function ledgerFootText(shown) {
  const isDefault = L.sort.key === '发现日期' && L.sort.dir === 'desc';
  const sortText = isDefault
    ? '按发现日期从新到旧（默认）'
    : `按${esc(L.sort.key)}${L.sort.dir === 'asc' ? '升序' : '降序'}排序`;
  return `共 ${L.rows.length} 条；当前显示 ${shown} 条，${sortText}。`;
}

function renderLedgerBody() {
  const host = $('#ledgerTableHost');
  if (!host || !L) return;
  const { rows, all } = ledgerVisibleRows();
  const wrap = host.querySelector('.ledger-table-wrap');
  const st = wrap ? wrap.scrollTop : 0;
  const sl = wrap ? wrap.scrollLeft : 0;
  host.innerHTML = ledgerTableHtml(rows) + ledgerMoreHtml(rows.length, all.length);
  const w2 = host.querySelector('.ledger-table-wrap');
  if (w2) { w2.scrollTop = st; w2.scrollLeft = sl; }
  const count = $('#ledgerCount');
  if (count) count.textContent = `显示 ${rows.length} / ${all.length} 条`;
  const foot = document.querySelector('.ledger-foot');
  if (foot) foot.textContent = ledgerFootText(all.length);
  const chips = $('#ledgerChipsHost');
  if (chips) chips.innerHTML = ledgerChipsHtml();
  const bulk = $('#ledgerBulkHost');
  if (bulk) bulk.innerHTML = ledgerBulkBarHtml();
  const sc = $('#ledgerSearchClear');
  if (sc) sc.hidden = !L.search;
  bindLedgerTableEvents(host);
  bindLedgerChipsEvents();
  bindLedgerBulkEvents();
  attachColumnResize(host.querySelector('table.tbl'), 'ledger');
  wtSaveState('ledger', L);
}

function paintLedger() {
  const main = $('#main');
  if (!main || !L) return;
  const mainScroll = main.scrollTop;
  const wrap = main.querySelector('.ledger-table-wrap');
  const scrollTop = wrap ? wrap.scrollTop : 0;
  const scrollLeft = wrap ? wrap.scrollLeft : 0;
  main.innerHTML = ledgerHtml();
  bindLedgerShellEvents(main);
  bindLedgerTableEvents(main.querySelector('#ledgerTableHost'));
  bindLedgerChipsEvents();
  bindLedgerBulkEvents();
  const wrap2 = main.querySelector('.ledger-table-wrap');
  if (wrap2) {
    wrap2.scrollTop = scrollTop;
    wrap2.scrollLeft = scrollLeft;
  }
  main.scrollTop = mainScroll;
  if (L.focusId) {
    const el = main.querySelector(`tr[data-id="${L.focusId}"]`);
    if (el) el.classList.add('is-flash-row');
    L.focusId = '';
  }
}

/// 台账视图快照：筛选/排序/搜索/选中 + 页面和表格的滚动位置。
/// 「去实测记录修改」跳转前存一份，回来时原样恢复。
function ledgerViewSnapshot() {
  const main = $('#main');
  const wrap = main ? main.querySelector('.ledger-table-wrap') : null;
  return {
    filters: JSON.parse(JSON.stringify((L && L.filters) || {})),
    sort: L ? { ...L.sort } : null,
    search: (L && L.search) || '',
    selected: L ? [...L.selected] : [],
    mainScroll: main ? main.scrollTop : 0,
    tableScroll: wrap ? wrap.scrollTop : 0,
    tableLeft: wrap ? wrap.scrollLeft : 0,
  };
}

function restoreLedgerView(snap) {
  if (!L || !snap) return;
  L.filters = snap.filters || {};
  if (snap.sort) L.sort = snap.sort;
  L.search = snap.search || '';
  if (snap.limit) L.limit = snap.limit;
  L._sig = JSON.stringify([L.filters, L.sort, L.search]);
  L.selected = new Set(snap.selected || []);
  paintLedger();
  const main = $('#main');
  if (main) main.scrollTop = snap.mainScroll || 0;
  const wrap = main ? main.querySelector('.ledger-table-wrap') : null;
  if (wrap) {
    wrap.scrollTop = snap.tableScroll || 0;
    wrap.scrollLeft = snap.tableLeft || 0;
  }
}

/// 台账来源条目对应的检查记录位置。
function ledgerSourceTarget(row) {
  const src = row['来源'];
  const month = row['来源月份'] || String(row['发现日期'] || '').slice(0, 7);
  if (src === '楼栋实测') return { page: 'fire', month, building: row['楼宇名称'] };
  if (src === '承租单位') return { page: 'tenant', month, name: row['楼宇名称'] };
  return null;
}

/// 从台账跳到实测 / 承租记录查看来源；返回时恢复台账原状态。默认只读，不直接进编辑。
async function jumpToLedgerSource(row) {
  const target = ledgerSourceTarget(row);
  if (!target) { toast('这条没有对应的检查记录', true); return; }
  S.returnTo = { page: 'ledger', ledger: ledgerViewSnapshot() };
  closeModal();
  S.pendingFireEdit = null;
  S.pendingTenant = null;
  if (target.page === 'fire') {
    if (target.month) S.month = target.month;
    S.monthPicked = true;
    S.page = 'fire';
    S.editing = null;
    saveState();
    await render();
    // 检查记录是当时存档：从台账跳过来默认只读查看，真要改再点详情里的「编辑」。
    if (S.records[target.building]) openFireRecordView(target.building);
    else toast('该楼栋本月没有实测记录', true);
  } else {
    if (target.month) S.tenantMonth = target.month;
    S.page = 'tenant';
    S.editing = null;
    saveState();
    await render();
    if (T) {
      const idx = T.rows.findIndex((r) => r.name === target.name);
      if (idx >= 0) {
        const el = document.querySelector(`[data-row="${idx}"]`);
        if (el) el.scrollIntoView({ block: 'center' });
        openTenantRecordView(idx);
      } else {
        toast('该承租单位本月没有检查记录', true);
      }
    }
  }
}

/// 若当前是从台账跳过来的，保存/取消后回到台账并恢复原视图。
async function returnToLedgerIfNeeded(okText) {
  if (!S.returnTo) return false;
  const ret = S.returnTo;
  S.returnTo = null;
  S.pendingFireEdit = null;
  S.pendingTenant = null;
  S.page = 'ledger';
  S.editing = null;
  T = null;
  saveState();
  await render();
  restoreLedgerView(ret.ledger);
  flash(okText || '已保存，已返回台账');
  return true;
}

async function renderLedger(main, renderSeq) {
  _ledgerMetaOverride = null;
  if (!S.project) {
    main.innerHTML = `<h1 class="page-title">📒 隐患台账</h1><div class="alert info">请先在左上角选择项目。</div>`;
    return;
  }
  // 内存中已有本项目的最新台账：立即原样画出（保留筛选/排序/勾选/滚动位置，不闪「加载中」），后台静默拉新校验。
  if (L && L.project === S.project && _ledgerFresh) {
    paintLedger();
    reloadLedger(true, true);
    return;
  }
  main.innerHTML = '<div class="loading">加载中……</div>';
  const r = await api('/api/ledger?slim=1&project=' + encodeURIComponent(S.project));
  if (renderSeq !== _renderSeq) return;
  if (S.page !== 'ledger') return;
  if (!r.ok) {
    main.innerHTML = `<h1 class="page-title">📒 隐患台账</h1><div class="alert err">读取台账失败：${esc(r.error || '未知错误')}</div>`;
    return;
  }
  _ledgerFresh = true;
  L = ledgerState(S.project, r.data);
  paintLedger();
}

let _ledgerReqSeq = 0;
async function reloadLedger(keepView, silent) {
  if (!L) return false;
  const wantProject = S.project;
  const reqSeq = ++_ledgerReqSeq;
  const old = keepView ? {
    filters: L.filters,
    sort: L.sort,
    search: L.search,
    selected: L.selected,
    limit: L.limit,
  } : null;
  const r = await api('/api/ledger?slim=1&project=' + encodeURIComponent(wantProject));
  if (!r.ok) {
    if (!silent) toast(r.error || '刷新台账失败', true);
    return false;
  }
  // C15：只有项目未变、代次最新、且仍停留在台账页时才写入 L 与 DOM；否则直接丢弃，绝不给旧响应建错项目缓存。
  if (S.project !== wantProject || reqSeq !== _ledgerReqSeq || S.page !== 'ledger') return false;
  _ledgerFresh = true;
  L = ledgerState(wantProject, r.data);
  if (old) {
    L.filters = old.filters;
    L.sort = old.sort;
    L.search = old.search;
    L.selected = old.selected;
    L.limit = old.limit || 100;
  }
  // B09：恢复 limit 后同步 _sig，防止下次 keepView 刷新时 ledgerVisibleRows 误判筛选变化把 limit 重置回 100。
  L._sig = JSON.stringify([L.filters, L.sort, L.search]);
  paintLedger();
  return true;
}

function closeLedgerFilterPop() {
  document.querySelectorAll('.ledger-filter-pop').forEach((el) => el.remove());
  document.querySelectorAll('.ledger-filter-btn').forEach((b) => b.setAttribute('aria-expanded', 'false'));
}

/// 整改人多选：点选名单里的人，也可以临时加一个名字（自动写回基础库）。
function openLedgerStaffPicker(initial, onDone) {
  const chosen = new Set(parseStaffText(initial));
  const render = () => {
    const chips = ledgerStaffChips(chosen);
    $('#spChips').innerHTML = chips || '<span class="muted">人员库为空，可在项目设置里维护名单</span>';
    $('#spChips').querySelectorAll('[data-staff]').forEach((el) => {
      el.onclick = async () => {
        const name = el.dataset.staff;
        if (chosen.has(name)) { chosen.delete(name); render(); return; }
        if (chosen.size >= 2) { toast('整改人最多选两个人', true); return; }
        // 先确保写入人员库成功，再显示为已选中，避免界面与库不一致。
        if (!(await ensureLedgerStaffInLibrary(name))) {
          toast('加入人员库失败，请重试', true);
          return;
        }
        chosen.add(name);
        render();
      };
    });
    $('#spPicked').textContent = chosen.size ? [...chosen].join(' ') : '未选择';
  };
  showModal(`<h3>选择整改人</h3>
    <div class="alert info">最多选两个人；名单在「基础信息管理 → 项目信息 → 整改人名单」里维护。输入名单外的新名字会自动加入基础库。</div>
    <div id="spChips" class="staff-chips"></div>
    <div class="entry-line" style="margin-top:10px">
      <div class="entry-grow"><input id="spAdd" class="inp" placeholder="名单里没有？输入姓名后点添加"></div>
      <button type="button" class="btn" id="spAddBtn">添加</button>
    </div>
    <div class="muted" style="margin-top:10px">已选：<span id="spPicked"></span></div>
    <div class="toolbar"><div class="spacer"></div><button type="button" class="btn" id="spCancel">取消</button><button type="button" class="btn primary" id="spOk">确定</button></div>`);
  render();
  $('#spAddBtn').onclick = async () => {
    const v = ($('#spAdd').value || '').trim();
    if (!v) return;
    // 保存时按空白拆分，姓名含空格会被拆成两个人，这里提前拦住。
    if (/\s/.test(v) || v.length > 40) {
      toast('整改人姓名不能含空格，且不超过 40 字', true);
      return;
    }
    if (chosen.size >= 2 && !chosen.has(v)) { toast('整改人最多选两个人', true); return; }
    if (!(await ensureLedgerStaffInLibrary(v))) {
      toast('加入人员库失败，请重试', true);
      return;
    }
    chosen.add(v);
    $('#spAdd').value = '';
    render();
  };
  $('#spAdd').onkeydown = (e) => {
    if (e.key === 'Enter') { e.preventDefault(); $('#spAddBtn').click(); }
  };
  $('#spCancel').onclick = closeModal;
  $('#spOk').onclick = () => {
    const value = [...chosen].join(' ');
    closeModal();
    onDone(value);
  };
}

function ledgerSplitForInput(text, building, floor) {
  const raw = String(text || '').trim();
  if (!raw) return [];
  let state = { floor: '' };
  if (ledgerIsTenant(building)) {
    const nf = normalizeFloorText(floor || '');
    if (/^(B\d+|\d+F)$/i.test(nf)) state = { floor: nf };
  }
  return splitTenantProblemInput(raw, state);
}

function ledgerPreviewFloor(text) {
  const t = normalizeFloorText(cleanProblemText(text));
  const m = t.match(/^(B\d+|\d+\s*F|\d+\s*[-~—–至]\s*\d+\s*层|第?\d+层|第?[一二三四五六七八九十两]+层|楼顶|顶楼|各层|全楼|设备层|地下室)/);
  if (!m) return '';
  return m[1].replace(/层$/, '').replace(/\s+/g, '');
}

function ledgerSplitPreviewHtml(items, editing, ctx) {
  if (!items || !items.length) return '';
  const c = ctx || {};
  const building = String(c.building || '').trim() || '（未填楼宇）';
  const date = String(c.date || '').trim() || '（未选日期）';
  const head = editing
    ? (items.length > 1 ? `编辑保存后为 ${items.length} 条` : '保存后为 1 条')
    : `将新增 ${items.length} 条隐患`;
  const rows = items.map((p, i) => {
    return `<div class="ledger-preview-item">
      <span class="lpi-index">${i + 1}</span>
      <div class="lpi-main">
        <div class="lpi-desc">${esc(p)}</div>
        <div class="lpi-meta">${esc(date)} · ${esc(building)}</div>
      </div>
    </div>`;
  }).join('');
  const note = editing && items.length > 1
    ? '<div class="lpi-warn">编辑时按原文保存为一条；要拆成多条请用「新增隐患」。</div>'
    : '';
  return `<div class="ledger-preview">
    <div class="ledger-preview-head">${head}</div>
    <div class="ledger-preview-list">${rows}</div>
    ${note}
  </div>`;
}

function ledgerDetailRow(label, value, cls) {
  return `<div class="detail-row ${cls || ''}"><div class="detail-k">${esc(label)}</div><div class="detail-v">${value == null || value === '' ? '<span class="muted">—</span>' : value}</div></div>`;
}

/// 只读详情：字段全部按台账口径展示，底部给「编辑」入口。
/// 编辑和台账行里的「编辑」走同一个 openLedgerEditor。
function openLedgerViewer(id) {
  const row = L.rows.find((r) => r.id === id);
  if (!row) return;
  const closed = !!row['销号日期'];
  const locked = ledgerHasSource(row);
  const sourceName = row['来源'] === '承租单位' ? '承租单位检查' : '实测记录';
  const openDays = closed ? 0 : ledgerDaysOpen(row);
  const state = closed
    ? `<span class="pill pill-ok">已销号</span>`
    : `<span class="pill pill-warn">未销号</span> <span class="ledger-days ${ledgerIsLong(row) ? 'is-long' : ''}">已 ${openDays} 天</span>`;
  const sourceInfo = locked
    ? `${ledgerSourceBadge(row)}
       ${row['来源系统'] ? `<div class="muted" style="margin-top:4px">系统：${esc(row['来源系统'])}</div>` : ''}
       ${row['来源记录'] ? `<div class="muted">记录：${esc(ledgerSourceRecordText(row['来源记录']))}</div>` : ''}`
    : ledgerSourceBadge(row);
  showModal(`<div class="detail-view">
    <div class="detail-head">
      <div>
        <h3>隐患详情</h3>
        <div class="muted">台账编号：<code>${esc(row.id || '')}</code></div>
      </div>
      <div class="detail-head-state">${state}</div>
    </div>
    <div class="detail-problem">
      <div class="detail-k">问题描述</div>
      <div class="detail-problem-text">${esc(row['问题描述'] || '—')}</div>
    </div>
    <div class="detail-grid">
      ${ledgerDetailRow('发现日期', esc(row['发现日期'] || ''))}
      ${ledgerDetailRow('楼宇名称', esc(row['楼宇名称'] || ''))}
      ${ledgerDetailRow('销号日期', esc(row['销号日期'] || ''))}
      ${ledgerDetailRow('整改人', esc(parseStaffText(row['维修人员']).join(' ')))}
      ${ledgerDetailRow('来源', sourceInfo)}
    </div>
    ${ledgerDetailRow('备注', esc(row['备注'] || ''), 'detail-full')}
    ${locked && !row['源已删除'] ? `<div class="alert info" style="margin-top:12px">这条隐患来自「${esc(row['来源'] || '检查记录')}」，录入内容只读；台账里只能登记销号日期、整改人和备注。要更正检查内容，请点「去${esc(sourceName)}里查看」再点编辑。</div>` : ''}
    <div class="toolbar" style="margin-top:14px">
      <div class="spacer"></div>
      <button type="button" class="btn" id="dvClose">关闭</button>
      ${locked && !row['源已删除'] ? `<button type="button" class="btn" id="dvSource">去${esc(sourceName)}里查看</button>` : ''}
      <button type="button" class="btn primary" id="dvEdit">${locked ? '✏️ 销号' : '✏️ 编辑'}</button>
    </div>
  </div>`);
  $('#dvClose').onclick = closeModal;
  const editBtn = $('#dvEdit');
  if (editBtn) editBtn.onclick = () => { closeModal(); openLedgerEditor(id); };
  const srcBtn = $('#dvSource');
  if (srcBtn) srcBtn.onclick = () => { closeModal(); jumpToLedgerSource(row); };
}

function openLedgerEditor(id, opts) {
  const o = opts || {};
  const rowsSource = Array.isArray(o.rows) ? o.rows : (L ? L.rows : []);
  const row = id ? rowsSource.find((r) => r.id === id) : {
    '发现日期': o.defaultDate || todayStr(),
    '楼宇名称': o.defaultBuilding || '',
    '问题描述': '',
    '销号日期': '',
    '维修人员': '',
    '备注': '',
  };
  if (!row) return;
  const editing = !!id;
  // 来源条目的问题事实来自检查记录，台账只读；只有销号三字段可改。
  const locked = editing && ledgerHasSource(row);
  const chosenStaff = new Set(parseStaffText(row['维修人员']));
  const sourceName = row['来源'] === '承租单位' ? '承租单位检查' : '实测记录';
  const info = locked
    ? `<div class="alert info">这条隐患来自「${esc(row['来源'] || '检查记录')}」，录入内容只读。这里只能登记销号日期、整改人和备注；要更正检查内容，请点下面的「去${esc(sourceName)}里查看」，在查看页再点编辑。</div>`
    : editing
      ? '<div class="alert info">这是台账自己的记录，改这里不会影响任何检查记录。</div>'
      : '<div class="alert info">可以一次粘贴多条，用换行、；、。或、分隔；点保存时按语义自动拆分。</div>';
  const jumpBtn = locked && !row['源已删除']
    ? `<div style="margin:8px 0 12px"><button type="button" class="btn sm" id="leGoSource">去${esc(sourceName)}里查看 →</button></div>`
    : '';
  const ro = locked ? 'readonly' : '';
  const lockDate = !!o.lockDate;
  // 整改人是否可用：必须先有销号日期。未填销号日期时整块隐藏（需求：不填销号日期不显示整改人）。
  const hasClose = !!String(row['销号日期'] || '').trim();
  showModal(`<h3>${editing ? (locked ? '✏️ 销号登记' : '✏️ 编辑隐患') : '＋ 新增隐患'}</h3>
    ${info}${jumpBtn}
    <div class="grid2 ledger-edit-grid">
      <label class="field">${reqLabel('发现日期')}<input type="date" id="leDate" class="inp ${locked || lockDate ? 'inp-readonly' : ''}" ${locked || lockDate ? 'readonly aria-readonly="true"' : ''} title="${lockDate ? '每日巡检只处理所选日期；如需改到其他日期，请到隐患台账页编辑' : ''}" value="${esc(row['发现日期'] || '')}"></label>
      <label class="field">${reqLabel('楼宇名称')}<input id="leBuilding" class="inp ${locked ? 'inp-readonly' : ''}" ${ro} value="${esc(row['楼宇名称'] || '')}" placeholder="点选或输入楼栋/承租单位（可用拼音首字母）" autocomplete="off"></label>
      <label class="field">${tagLabel('销号日期', '销号')}<input type="date" id="leClose" class="inp" value="${esc(row['销号日期'] || '')}"></label>
      <label class="field">${optLabel('备注')}<input id="leNote" class="inp" value="${esc(row['备注'] || '')}" placeholder="整改情况、现场处理说明"></label>
    </div>
    <div class="field-block" style="margin-top:14px">
      <label class="field" for="leProblem">${reqLabel('问题描述')}</label>
      <textarea id="leProblem" class="inp ${locked ? 'inp-readonly' : ''}" ${ro} style="height:120px" placeholder="可一次输入多条，如：一层灭火器过期、安全出口堵塞">${esc(row['问题描述'] || '')}</textarea>
    </div>
    <div id="leSplitPreview" class="ledger-split-preview"></div>
    <div id="leStaffBlock" style="margin-top:12px" ${hasClose ? '' : 'hidden'}>
      <label class="field">整改人（最多两人）<span class="req-badge is-conditional">销号后必填</span></label>
      <div id="leStaffChips" class="staff-chips"></div>
      <div class="entry-line" style="margin-top:8px">
        <div class="entry-grow"><input id="leStaffAdd" class="inp" placeholder="名单里没有？输入姓名后点添加，会自动加入基础库"></div>
        <button type="button" class="btn" id="leStaffAddBtn">添加</button>
      </div>
    </div>
    <div id="leStaffHint" class="muted" style="margin-top:12px;${hasClose ? 'display:none' : ''}">先填写「销号日期」，才会显示整改人选择。</div>
    <div class="toolbar"><div class="spacer"></div><button type="button" class="btn" id="leCancel">取消</button><button type="button" class="btn primary" id="leSave">保存</button></div>`);

  const problem = $('#leProblem');
  const preview = $('#leSplitPreview');
  // 楼宇名称：可搜索、必须匹配（楼栋 + 承租单位）。只读时不改造。
  const origRowBuilding = String(row['楼宇名称'] || '').trim();
  const buildingCombo = locked ? null : attachCombo($('#leBuilding'), {
    source: () => ledgerBuildingNames(o.meta),
    strict: true,
    // A18：历史手工行楼宇若已移出名册，编辑销号时放行该行原楼宇名（与后端非空契约一致）。
    extraValid: (v) => !!(editing && origRowBuilding && v === origRowBuilding),
    onChange: () => updatePreview(),
  });
  // 整改人：仅当有销号日期时可用；清空销号日期则隐藏并清空已选。
  // 注意：名单渲染不能因“当前没销号日期”就提前 return——首次填上销号日期时
  // 必须把名单渲染出来，否则会出现“区块出现了但一个人都没有”。
  const syncStaffVisibility = () => {
    const has = !!$('#leClose').value.trim();
    const block = $('#leStaffBlock');
    const hint = $('#leStaffHint');
    if (block) block.hidden = !has;
    if (hint) hint.style.display = has ? 'none' : '';
    if (!has) chosenStaff.clear();
    renderStaff();
  };
  const renderStaff = () => {
    const chips = $('#leStaffChips');
    if (!chips) return;
    chips.innerHTML = ledgerStaffChips(chosenStaff);
    chips.querySelectorAll('[data-staff]').forEach((el) => {
      el.onclick = () => {
        const name = el.dataset.staff;
        if (chosenStaff.has(name)) chosenStaff.delete(name);
        else {
          if (chosenStaff.size >= 2) { toast('整改人最多选两个人', true); return; }
          chosenStaff.add(name);
          ensureLedgerStaffInLibrary(name).then((ok) => { if (ok) renderStaff(); });
        }
        renderStaff();
      };
    });
  };
  renderStaff();
  $('#leStaffAddBtn').onclick = async () => {
    if (!$('#leClose').value.trim()) { toast('请先录入销号日期，再选择整改人', true); return; }
    const v = ($('#leStaffAdd').value || '').trim();
    if (!v) return;
    if (chosenStaff.size >= 2 && !chosenStaff.has(v)) { toast('整改人最多选两个人', true); return; }
    chosenStaff.add(v);
    $('#leStaffAdd').value = '';
    renderStaff();
    if (await ensureLedgerStaffInLibrary(v)) renderStaff();
  };
  $('#leStaffAdd').onkeydown = (e) => {
    if (e.key === 'Enter') { e.preventDefault(); $('#leStaffAddBtn').click(); }
  };
  $('#leClose').oninput = syncStaffVisibility;
  $('#leClose').onchange = syncStaffVisibility;

  // 备注：聚焦时弹出常用语下拉，输入实时搜索（走全局 textSearchMatch），也允许自由输入。
  ensureNoteLibrary().then(() => {
    attachCombo($('#leNote'), {
      source: () => NOTE_LIBRARY || [],
      strict: false,
      allowAdd: true,
      emptyText: '没有匹配的常用语，可直接保留当前输入',
    });
  });

  if (locked) {
    const goBtn = $('#leGoSource');
    if (goBtn) goBtn.onclick = () => jumpToLedgerSource(row);
  }

  const updatePreview = () => {
    if (locked) { preview.innerHTML = '<span class="muted">来自检查记录，编辑时按原文一条记录。</span>'; return; }
    const items = ledgerSplitForInput(problem.value, $('#leBuilding').value, '');
    preview.innerHTML = ledgerSplitPreviewHtml(items, editing, {
      building: $('#leBuilding').value,
      date: $('#leDate').value,
    });
  };
  problem.oninput = updatePreview;
  $('#leDate').oninput = updatePreview;
  updatePreview();

  $('#leCancel').onclick = closeModal;
  $('#leSave').onclick = async () => {
    // 必填统一校验：发现日期、楼宇名称（必须匹配库内楼栋/承租单位）、问题描述。
    if (!locked) {
      const okBuilding = !!buildingCombo && buildingCombo.isValid();
      const pass = validateRequired([
        { el: $('#leDate'), label: '发现日期' },
        { el: $('#leBuilding'), label: '楼宇名称', test: () => okBuilding },
        { el: problem, label: '问题描述' },
      ]);
      if (!pass) return;
    }
    const staff = [...chosenStaff].join(' ');
    // 来源条目只提交销号三字段，事实字段原样沿用行里的值。
    const rec = locked ? {
      ...row,
      '销号日期': $('#leClose').value.trim(),
      '维修人员': staff,
      '备注': $('#leNote').value.trim(),
    } : {
      ...row,
      '发现日期': lockDate ? (o.defaultDate || row['发现日期'] || $('#leDate').value.trim()) : $('#leDate').value.trim(),
      '楼宇名称': $('#leBuilding').value.trim(),
      '问题描述': problem.value.trim(),
      '销号日期': $('#leClose').value.trim(),
      '维修人员': staff,
      '备注': $('#leNote').value.trim(),
    };
    if (rec['销号日期'] && rec['销号日期'] < rec['发现日期']) {
      toast('销号日期不能早于发现日期', true);
      return;
    }
    let items = [rec['问题描述']];
    if (!editing) {
      items = ledgerSplitForInput(rec['问题描述'], rec['楼宇名称'], '');
      if (items.length > 1 && !(await askConfirm(`这段内容将拆分为 ${items.length} 条隐患，确定保存吗？`))) return;
    }
    const btn = $('#leSave');
    btn.disabled = true;
    btn.textContent = '保存中…';
    let saved = 0;
    let firstErr = '';
    for (const text of items) {
      const r = await api('/api/ledger/save', {
        project: S.project,
        record: { ...rec, '问题描述': text },
      });
      if (!r.ok) { firstErr = r.error || '保存失败'; break; }
      saved++;
    }
    const afterSaved = async () => {
      if (typeof o.onSaved === 'function') await o.onSaved();
      else await reloadLedger(true);
    };
    if (firstErr) {
      // 前面几条可能已经存成功：必须关弹窗并刷新，否则重试会把成功的再插一遍。
      closeModal();
      await afterSaved();
      toast(`${saved ? `已成功添加 ${saved} 条，` : ''}${firstErr}`, true);
      return;
    }
    if (rec['备注']) await ensureNoteInLibrary(rec['备注']);
    closeModal();
    await afterSaved();
    flash(saved > 1 ? `已添加 ${saved} 条隐患` : (editing ? (locked ? '已登记销号' : '已修改') : '已保存'));
  };
}

function openLedgerBulkClose(opts) {
  const o = opts || {};
  const ids = Array.isArray(o.ids) ? [...o.ids] : (L ? [...L.selected] : []);
  if (!ids.length) return;
  const chosen = new Set();
  showModal(`<h3>批量销号（${ids.length} 条）</h3>
    <div class="alert info">只更新填写的字段；销号日期留空不会清除原值。</div>
    <div class="grid2">
      <label class="field">销号日期<input type="date" id="lbDate" class="inp" placeholder="留空则不修改销号日期"></label>
      <label class="field">整改人（最多两人）</label>
    </div>
    <div id="lbStaffChips" class="staff-chips"></div>
    <div class="entry-line" style="margin-top:8px">
      <div class="entry-grow"><input id="lbStaffAdd" class="inp" placeholder="名单里没有？输入姓名后点添加，会自动加入基础库"></div>
      <button type="button" class="btn" id="lbStaffAddBtn">添加</button>
    </div>
    <div class="toolbar"><div class="spacer"></div><button type="button" class="btn" id="lbCancel">取消</button><button type="button" class="btn primary" id="lbSave">确定销号</button></div>`);
  const renderStaff = () => {
    $('#lbStaffChips').innerHTML = ledgerStaffChips(chosen) || '<span class="muted">人员库为空，可在项目设置里维护名单</span>';
    $('#lbStaffChips').querySelectorAll('[data-staff]').forEach((el) => {
      el.onclick = async () => {
        const name = el.dataset.staff;
        if (chosen.has(name)) { chosen.delete(name); renderStaff(); return; }
        if (chosen.size >= 2) { toast('整改人最多选两个人', true); return; }
        if (!(await ensureLedgerStaffInLibrary(name))) {
          toast('加入人员库失败，请重试', true);
          return;
        }
        chosen.add(name);
        renderStaff();
      };
    });
  };
  renderStaff();
  $('#lbStaffAddBtn').onclick = async () => {
    const v = ($('#lbStaffAdd').value || '').trim();
    if (!v) return;
    if (/\s/.test(v) || v.length > 40) {
      toast('整改人姓名不能含空格，且不超过 40 字', true);
      return;
    }
    if (chosen.size >= 2 && !chosen.has(v)) { toast('整改人最多选两个人', true); return; }
    if (!(await ensureLedgerStaffInLibrary(v))) {
      toast('加入人员库失败，请重试', true);
      return;
    }
    chosen.add(v);
    $('#lbStaffAdd').value = '';
    renderStaff();
  };
  $('#lbStaffAdd').onkeydown = (e) => {
    if (e.key === 'Enter') { e.preventDefault(); $('#lbStaffAddBtn').click(); }
  };
  $('#lbCancel').onclick = closeModal;
  $('#lbSave').onclick = async () => {
    const date = $('#lbDate').value.trim();
    const staff = [...chosen].join(' ');
    if (!date && !staff) { toast('销号日期和整改人至少填一项', true); return; }
    const patch = {};
    if (date) patch['销号日期'] = date;
    if (staff) patch['维修人员'] = staff;
    const btn = $('#lbSave');
    btn.disabled = true;
    btn.textContent = '保存中…';
    const r = await runTask(`批量销号 ${ids.length} 条`, '/api/ledger/batch',
      (task) => ({ project: S.project, ids, patch, task }));
    if (!r.ok) {
      btn.disabled = false;
      btn.textContent = '确定销号';
      return;
    }
    closeModal();
    const doneIds = Array.isArray(o.ids) ? o.ids : ids;
    if (L) doneIds.forEach((id) => L.selected.delete(id));
    if (D) doneIds.forEach((id) => D.selected.delete(id));
    if (!Array.isArray(o.ids)) {
      if (L) L.selected.clear();
      if (D) D.selected.clear();
    }
    if (typeof o.onSaved === 'function') await o.onSaved();
    else await reloadLedger(true);
    flash(`已销号 ${Number(r.data && r.data['更新'] || 0)} 条`);
  };
}

function openLedgerDelete(ids, opts) {
  const o = opts || {};
  const rowsSource = Array.isArray(o.rows) ? o.rows : (L ? L.rows : []);
  const wanted = Array.from(new Set(Array.isArray(ids) ? ids : []));
  const rows = wanted.map((id) => rowsSource.find((r) => r.id === id)).filter(Boolean);
  const manualIds = rows.filter(ledgerIsManualRow).map((r) => r.id);
  if (!manualIds.length) {
    toast('选中的记录来自检查/走访台账，不能在此直接删除（可销号，或到对应检查记录中处理）', true);
    return;
  }
  const mixed = manualIds.length < wanted.length;
  if (mixed) {
    toast(`选中项中只有 ${manualIds.length} 条手工新增记录可删除（其余来自检查记录，不受影响）`);
  }
  const count = manualIds.length;
  showModal(`<h3>删除 ${count} 条手工隐患</h3>
    <div class="alert warn">本次只删除这 ${count} 条手工新增记录，不会改动楼栋实测 / 承租单位检查记录。</div>
    ${mixed ? `<div class="muted" style="margin-bottom:8px">选中项中只有 ${count} 条手工新增记录可删除（其余来自检查记录，不受影响）</div>` : ''}
    <div class="toolbar"><div class="spacer"></div><button type="button" class="btn" id="ldCancel">取消</button><button type="button" class="btn danger" id="ldOk">确定删除</button></div>`);
  $('#ldCancel').onclick = closeModal;
  $('#ldOk').onclick = async () => {
    const btn = $('#ldOk');
    if (btn.disabled) return;
    btn.disabled = true;
    btn.textContent = '删除中…';
    const r = await runTask(`删除 ${count} 条隐患`, '/api/ledger/delete',
      (task) => ({ project: S.project, ids: manualIds, task }));
    if (!r.ok) {
      btn.disabled = false;
      btn.textContent = '确定删除';
      return;
    }
    closeModal();
    if (L) manualIds.forEach((id) => L.selected.delete(id));
    if (D) manualIds.forEach((id) => D.selected.delete(id));
    if (typeof o.onSaved === 'function') await o.onSaved();
    else await reloadLedger(true);
    flash(`已删除 ${Number(r.data && r.data['删除'] || 0)} 条`);
  };
}

// ==================== 每日消防巡检（按天照片汇总 + 日常隐患登记） ====================
// 定稿口径（2026-12-26 用户拍板）：
// 1. 顶部日期/月份/导出操作栏吸顶固定（不随滑轮滚动），去掉 6 张统计大卡，本月日期速览等宽网格每行每列对齐。
// 2. 照片操作边界：只有「未关联实测/月检、仅属于本页上传」的照片可在本页旋转/删除；关联实测/月检的照片
//    在本页只读展示（去对应来源页面操作）；「清空本页上传」只清本页直传目录，绝不动实测/月检照片。
// 3. 隐患边界：只能登记顶部所选日期的手工隐患（发现日期只读锁定），下方只显示本日手工隐患；
//    与「隐患台账」同源同步，全部历史台账与导出去「隐患台账」。

function dailyShiftDate(dateStr, deltaDays) {
  const parts = String(dateStr || todayStr()).split('-').map(Number);
  const dt = new Date(parts[0] || 2026, (parts[1] || 1) - 1, parts[2] || 1);
  dt.setDate(dt.getDate() + deltaDays);
  return `${dt.getFullYear()}-${String(dt.getMonth() + 1).padStart(2, '0')}-${String(dt.getDate()).padStart(2, '0')}`;
}

function dailyRelUrl(prefix, rel, extraQuery) {
  const path = prefix + String(rel || '').split('/').map(encodeURIComponent).join('/');
  return extraQuery ? `${path}?${extraQuery}` : path;
}

function dailyThumbUrl(rel) {
  return photoThumbSrc(dailyRelUrl('/thumb/', rel, 'w=480'));
}

// 仅对这些照片文件路径刷新浏览器缓存版本（旋转覆盖同名文件时），其余照片 URL 保持不变，命中浏览器缓存零重下。
const _dailyPhotoBumpedRel = new Map();
function dailyBumpRelVersion(rel) {
  if (rel) _dailyPhotoBumpedRel.set(String(rel), Date.now());
}

function initialDailyDate() {
  const today = todayStr();
  try {
    if (S.dailyDate && localStorage.getItem('wb_daily_date_on') === today) return S.dailyDate;
  } catch (_) { /* 忽略 */ }
  return today;
}

function setDailyDate(nextDate) {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(nextDate)) return;
  S.dailyDate = nextDate;
  try { localStorage.setItem('wb_daily_date_on', todayStr()); } catch (_) { /* 忽略 */ }
  saveState();
}

let _dailyLoadSeq = 0;
async function loadDailyData() {
  if (!D) return false;
  const wantDate = D.date;
  const wantMonth = D.month;
  const wantProject = S.project;
  const targetD = D;
  const loadSeq = ++_dailyLoadSeq;
  // 固定拉当天「全部来源合并」的照片明细 + 本日手工隐患 + 本月每日计数与隐患数（一次轻量请求替代原照片+6.8MB全量台账两个请求）。
  const q = `project=${encodeURIComponent(S.project)}&date=${encodeURIComponent(wantDate)}&month=${encodeURIComponent(wantMonth)}&source=all`;
  const ph = await api('/api/daily/photos?' + q);
  if (!D || S.page !== 'daily') return false;
  // A04：同时核对项目、D 实例与请求代次，杜绝项目 A 迟到响应写进项目 B 的内存 D。
  if (S.project !== wantProject || D !== targetD || loadSeq !== _dailyLoadSeq) return false;
  // 快速连续切换日期时丢弃过期响应，绝不把旧日期的照片画到新日期上。
  if (D.date !== wantDate || D.month !== wantMonth) return false;
  if (!ph.ok) { toast(ph.error || '读取每日巡检照片失败', true); return false; }
  D.items = Array.isArray(ph.data.items) ? ph.data.items : [];
  D.videos = Array.isArray(ph.data.videos) ? ph.data.videos : [];
  D.videoCount = Number(ph.data.videoCount) || D.videos.length;
  D.counts = ph.data.counts || { all: 0, local: 0, fire: 0, tenant: 0 };
  D.localFiles = Number(ph.data.localFiles) || 0;
  D.days = Array.isArray(ph.data.days) ? ph.data.days : [];
  if (!Array.isArray(D.monthCandidates)) {
    api(`/api/months?project=${encodeURIComponent(wantProject)}`).then((mr) => {
      if (D === targetD && mr && mr.ok && Array.isArray(mr.data)) {
        D.monthCandidates = mr.data.map((m) => (typeof m === 'string' ? m : (m && (m.month || m['月份'])) || '')).filter(Boolean);
        dailyRefreshStatsDom();
      }
    }).catch(() => {});
  }
  D.hazards = Array.isArray(ph.data.hazards) ? ph.data.hazards : [];
  D.hazardCounts = ph.data.hazardCounts || {};
  D.meta = ph.data['元数据'] || D.meta || {};
  _ledgerMetaOverride = D.meta;
  D.loaded = true;
  const alive = new Set(D.hazards.map((h) => h.id));
  for (const id of Array.from(D.selected)) if (!alive.has(id)) D.selected.delete(id);
  return true;
}

function dailyIsPureLocal(item) {
  if (!item) return false;
  const list = Array.isArray(item.sources) ? item.sources : [];
  // 必须至少有一个来源且全部为本页上传（未关联实测/月检）
  return list.length > 0 && list.every((s) => s.kind === 'local');
}

function dailyExternalSummary(item) {
  const ext = ((item && item.sources) || []).filter((s) => s.kind !== 'local');
  if (!ext.length) return { short: '', tip: '' };
  const kinds = [...new Set(ext.map((s) => (s.kind === 'fire' ? '实测记录' : '承租月检')))].join('、');
  const places = [...new Set(ext.map((s) => `${s.label}${s.target ? '（' + s.target + '）' : ''}`))].join('、');
  return {
    short: `来自${kinds}`,
    tip: `这张照片来自${places}。它不属于本页直传，请到对应的「${kinds}」页面旋转或删除；本页只展示汇总。`,
  };
}

function dailyFilteredPhotos() {
  if (!D) return [];
  const src = D.source || 'all';
  const kw = (D.photoSearch || '').trim();
  return D.items.filter((it) => {
    const list = it.sources || [];
    if (src !== 'all' && !list.some((s) => s.kind === src)) return false;
    if (!kw) return true;
    const hay = [it.name || ''].concat(list.map((s) => `${s.label} ${s.target || ''} ${s.name || ''}`)).join(' ');
    return textSearchMatch(hay, kw);
  });
}

// 只显示本日（顶部所选日期）的日常手工隐患。
function dailyHazardsFiltered() {
  if (!D) return [];
  const kw = (D.hazardSearch || '').trim();
  return D.hazards.filter((h) => {
    if (String(h['发现日期'] || '') !== D.date) return false;
    if (kw) {
      const hay = [h['楼宇名称'] || '', h['问题描述'] || '', h['维修人员'] || '', h['备注'] || '', h['发现日期'] || ''].join(' ');
      if (!textSearchMatch(hay, kw)) return false;
    }
    return true;
  });
}

function dailySourceBadgesHtml(sources) {
  const list = Array.isArray(sources) ? sources : [];
  if (!list.length) return '';
  const labels = list.map((s) => {
    if (s.kind === 'local') return '本页';
    if (s.kind === 'fire') return `实测·${s.target || ''}`;
    return `月检·${s.target || ''}`;
  });
  const show = labels.slice(0, 2);
  const more = labels.length > 2 ? `<span class="daily-src-badge">+${labels.length - 2}</span>` : '';
  const fullTitle = list.map((s) => `${s.label}${s.target ? '（' + s.target + '）' : ''}：${s.name}`).join('\n');
  return `<div class="daily-src-badges" title="${esc(fullTitle)}">${show.map((t) => `<span class="daily-src-badge">${esc(t)}</span>`).join('')}${more}</div>`;
}

let _dhPhotoObserver = null;
function dailyRefreshPhotosDom() {
  const wrap = document.getElementById('dhPhotoGrid');
  if (!wrap || !D) return;
  if (_dhPhotoObserver) { _dhPhotoObserver.disconnect(); _dhPhotoObserver = null; }
  const allShown = dailyFilteredPhotos();
  // 首屏先渲染前 48 张（约一屏半），向下滚动接近底部自动追加下一批；
  // 全部照片计数、搜索、筛选与大图左右翻页仍作用于全量列表，功能不打折。
  const batchSize = 30;
  const renderLimit = Math.min(allShown.length, Math.max(Number(D.photoRenderLimit) || batchSize, batchSize));
  const shown = allShown.slice(0, renderLimit);
  const videos = dailyFilteredVideos();
  if (!shown.length && !videos.length) {
    const emptyText = !D.loaded
      ? '正在加载照片…'
      : D.counts.all === 0
        ? '这一天还没有照片：点上方「粘贴照片」或「选择照片」上传；当天做了实测或月检并保存了日期，照片也会自动出现在这里。'
        : '当前来源或搜索条件下没有照片，可切换来源胶囊查看。';
    wrap.innerHTML = `<div class="daily-empty">${esc(emptyText)}</div>`;
  } else {
    wrap.innerHTML = `<div class="daily-photo-grid">${shown.map((it, idx) => {
      const src0 = (it.sources && it.sources[0]) || { rel: it.rel };
      const name = String(it.name || '');
      const pureLocal = dailyIsPureLocal(it);
      let actionsHtml;
      if (pureLocal) {
        actionsHtml = `<span class="photo-cap-actions">
            <button type="button" data-dh-rot="left" data-dh-hash="${esc(it.hash)}" title="向左旋转90°（仅本页照片）" aria-label="向左旋转90°">${uiIco('rotLeft')}</button>
            <button type="button" data-dh-rot="right" data-dh-hash="${esc(it.hash)}" title="向右旋转90°（仅本页照片）" aria-label="向右旋转90°">${uiIco('rotRight')}</button>
            <button type="button" data-dh-del="${esc(it.hash)}" title="删除这张本页照片（不影响实测/月检）" aria-label="删除这张照片">${uiIco('trash')}</button>
          </span>`;
      } else {
        const ext = dailyExternalSummary(it);
        actionsHtml = `<span class="daily-src-lock" title="${esc(ext.tip)}">只读</span>`;
      }
      const thumbUrl = dailyThumbUrl(src0.rel) + (_dailyPhotoBumpedRel.has(src0.rel) ? `&rv=${_dailyPhotoBumpedRel.get(src0.rel)}` : '');
      return `<div class="daily-photo-card" data-dh-card-hash="${esc(it.hash)}">
        <div class="daily-thumb-wrap" data-dh-view="${idx}" title="点击查看大图">
          <img class="daily-thumb" src="${esc(thumbUrl)}" loading="lazy" alt="${esc(name)}">
          ${dailySourceBadgesHtml(it.sources)}
        </div>
        <div class="daily-photo-foot">
          <span class="photo-cap-name" title="${esc(name)}">${esc(name.length > 20 ? name.slice(0, 20) + '…' : name)}</span>
          ${actionsHtml}
        </div>
      </div>`;
    }).join('') + videos.map((v, vi) => {
      const vname = String(v.name || '');
      const vsizeLabel = `${String(vname.split('.').pop() || 'MP4').toUpperCase()} · ${formatVideoBytes(v.size)}`;
      return `<div class="daily-photo-card dv-video-card" data-dv-hash="${esc(v.hash || v.name)}">
        <div class="daily-thumb-wrap dv-thumb-wrap" data-dv-play="${vi}" title="点击播放视频">
          <div class="dv-video-poster"><span class="dv-play-tri">▶</span><span class="dv-poster-txt">视频</span></div>
          <img class="daily-thumb dv-cover-img" alt="${esc(vname)}" style="display:none">
          <span class="dv-badge">视频</span>
        </div>
        <div class="daily-photo-foot">
          <span class="photo-cap-name" title="${esc(vname)}">${esc(vname.length > 20 ? vname.slice(0, 20) + '…' : vname)}</span>
          <span class="photo-cap-actions">
            <button type="button" data-dv-del="${vi}" title="删除这个本页视频（不影响照片）" aria-label="删除这个视频">${uiIco('trash')}</button>
          </span>
        </div>
        <div class="dv-video-meta">${esc(vsizeLabel)}</div>
      </div>`;
    }).join('')}</div>`;
    if (allShown.length > renderLimit) {
      const sentinel = document.createElement('div');
      sentinel.className = 'muted daily-more-sentinel';
      sentinel.style.cssText = 'text-align:center;padding:10px 0 4px;font-size:12px;';
      sentinel.textContent = `向下滚动自动加载更多（已显示 ${renderLimit} / ${allShown.length} 张）`;
      wrap.appendChild(sentinel);
      if (typeof IntersectionObserver !== 'undefined') {
        _dhPhotoObserver = new IntersectionObserver((entries) => {
          if (entries.some((e) => e.isIntersecting) && D && S.page === 'daily') {
            D.photoRenderLimit = renderLimit + batchSize;
            dailyRefreshPhotosDom();
          }
        }, { root: document.getElementById('main'), rootMargin: '320px 0px' });
        _dhPhotoObserver.observe(sentinel);
      } else {
        sentinel.style.cursor = 'pointer';
        sentinel.textContent = `点击加载剩余 ${allShown.length - renderLimit} 张`;
        sentinel.onclick = () => { D.photoRenderLimit = allShown.length; dailyRefreshPhotosDom(); };
      }
    }
  }
  // 来源筛选胶囊选中态与计数（纯前端切换筛选，不重新请求后端）
  document.querySelectorAll('[data-dh-src]').forEach((btn) => {
    const k = btn.dataset.dhSrc;
    btn.classList.toggle('is-on', k === D.source);
    const label = k === 'all' ? '全部' : k === 'local' ? '本页上传' : k === 'fire' ? '实测记录' : '承租月检';
    btn.textContent = `${label} (${Number(D.counts[k]) || 0})`;
  });
  const clearBtn = document.getElementById('dhClearBtn');
  if (clearBtn) {
    clearBtn.disabled = D.localFiles === 0;
    clearBtn.title = '只清空本页上传的照片；本页视频和实测/月检照片都不会删';
  }
  hydrateDailyVideoCovers(videos);
}

function dailyRefreshDaysDom() {
  const el = document.getElementById('dhDaysStrip');
  if (!el || !D) return;
  // 后端 days 已包含本月有照片或有手工隐患的全部日期（倒序），外加所选日期与今天兜底。
  const map = new Map(D.days.map((d) => [d.date, d]));
  const curMonth = D.date.slice(0, 7);
  if (!map.has(D.date) && D.date.slice(0, 7) === curMonth) map.set(D.date, { date: D.date, count: 0, local: 0, hazards: 0 });
  const today = todayStr();
  if (!map.has(today) && today.slice(0, 7) === curMonth) map.set(today, { date: today, count: 0, local: 0, hazards: 0 });
  const dates = Array.from(map.keys()).filter((d) => d.slice(0, 7) === curMonth).sort().reverse();
  el.innerHTML = dates.length
    ? dates.map((d) => {
      const info = map.get(d) || { count: 0, hazards: 0 };
      const dayNum = Number(d.slice(8, 10));
      const hCount = Number(info.hazards) || 0;
      const title = `${d}：去重照片 ${Number(info.count) || 0} 张（本页上传目录 ${Number(info.local) || 0} 个文件），当日日常隐患 ${hCount} 条`;
      return `<button type="button" class="daily-day-chip ${d === D.date ? 'is-on' : ''}" data-dh-day="${esc(d)}" title="${esc(title)}"><span class="dc-d">${dayNum}日</span><span class="dc-p">${Number(info.count) || 0}张</span><span class="dc-h ${hCount ? '' : 'is-none'}">${hCount}隐患</span></button>`;
    }).join('')
    : '<span class="muted">本月还没有日期记录，可在上方直接选择日期。</span>';
}

function dailyRefreshStatsDom() {
  if (!D) return;
  const summary = document.getElementById('dhInlineStat');
  if (summary) {
    summary.textContent = `照片 ${Number(D.counts.all) || 0} 张` + (Number(D.videos && D.videos.length) > 0 ? ` · 视频 ${D.videos.length} 个` : '') + ` · 本日隐患 ${Number((D.hazardCounts && D.hazardCounts.day)) || 0} 条`;
  }
  const monthSel = document.getElementById('dhMonthSel');
  if (monthSel) {
    // A08：候选除当月有记录日期外，合并项目有月份数据的月份与近 18 个月，回看历史月/跨月切换后下拉不消失。
    const recent = [];
    const nowD = new Date();
    for (let k = 0; k < 18; k++) {
      const dt = new Date(nowD.getFullYear(), nowD.getMonth() - k, 1);
      recent.push(`${dt.getFullYear()}-${String(dt.getMonth() + 1).padStart(2, '0')}`);
    }
    const opts = monthOptions([...recent, ...(D.monthCandidates || []), ...D.days.map((d) => d.date.slice(0, 7)), D.month]);
    const sig = opts.join(',');
    if (monthSel.dataset.optsSig !== sig) {
      monthSel.dataset.optsSig = sig;
      monthSel.innerHTML = opts.map((m) => `<option value="${esc(m)}" ${m === D.month ? 'selected' : ''}>${esc(m)}</option>`).join('');
    } else if (monthSel.value !== D.month) {
      monthSel.value = D.month;
    }
  }
}

function dailyRefreshHazardDom() {
  const wrap = document.getElementById('dhHazardTableWrap');
  if (!wrap || !D) return;
  const dayLabel = document.getElementById('dhHazardDayLabel');
  if (dayLabel) dayLabel.textContent = D.date;
  const rows = dailyHazardsFiltered();
  const visibleIds = new Set(rows.map((r) => r.id));
  const allChecked = rows.length > 0 && rows.every((r) => D.selected.has(r.id));
  const someChecked = rows.some((r) => D.selected.has(r.id));
  const tbody = rows.length
    ? rows.map((row) => {
      const id = esc(row.id);
      const closed = !!row['销号日期'];
      const closeHtml = closed
        ? `<span class="pill pill-ok ledger-pill">已销号</span><span class="dh-status-sub">${esc(row['销号日期'])}</span>`
        : `<span class="pill pill-warn ledger-pill">未销号</span><span class="dh-status-sub">持续 ${esc(ledgerDaysOpen(row))} 天</span>`;
      const statusTitle = closed ? `销号日期：${row['销号日期']}` : `未销号，自发现之日起 ${ledgerDaysOpen(row)} 天`;
      const staffRaw = parseStaffText(row['维修人员']).join(' ');
      const noteRaw = String(row['备注'] || '');
      const bldRaw = String(row['楼宇名称'] || '');
      const descRaw = String(row['问题描述'] || '');
      return `<tr class="ledger-row ${closed ? 'is-closed' : 'is-open'} ${D.selected.has(row.id) ? 'is-selected' : ''}" data-dh-id="${id}">
        <td class="ledger-check-cell"><input type="checkbox" class="dh-row-check" data-dh-check="${id}" ${D.selected.has(row.id) ? 'checked' : ''}></td>
        <td class="ledger-cell dh-building-cell" title="${esc(bldRaw)}"><span class="dh-building-text">${esc(bldRaw)}</span></td>
        <td class="ledger-cell ledger-desc-cell dh-problem-cell" title="${esc(descRaw)}"><div class="ledger-problem">${esc(descRaw)}</div></td>
        <td class="ledger-cell dh-status-cell" title="${esc(statusTitle)}">${closeHtml}</td>
        <td class="ledger-cell dh-staff-cell" title="${esc(staffRaw)}">${staffRaw ? `<span class="dh-staff-text">${esc(staffRaw)}</span>` : '<span class="muted">—</span>'}</td>
        <td class="ledger-cell dh-note-cell" title="${esc(noteRaw)}">${noteRaw ? `<span class="dh-note-text">${esc(noteRaw)}</span>` : '<span class="muted">—</span>'}</td>
        <td class="ledger-ops dh-ops-cell">
          <button type="button" class="btn sm" data-dh-edit="${id}">编辑</button>
          <button type="button" class="btn sm danger" data-dh-hdel="${id}">删除</button>
        </td>
      </tr>`;
    }).join('')
    : `<tr><td colspan="7" class="ledger-empty">${D.hazards.length ? '没有符合当前搜索词的本日隐患。' : `所选日期（${esc(D.date)}）还没有日常手工隐患，可在上方录入第一条；在「隐患台账」手动新增且发现日期为当天的隐患也会同步显示在这里。`}</td></tr>`;

  wrap.innerHTML = `<div class="table-wrap dh-hazard-table-wrap">
    <table class="tbl ledger-tbl dh-hazard-tbl">
      <colgroup>
        <col class="dh-col-check"><col class="dh-col-building"><col class="dh-col-problem">
        <col class="dh-col-status"><col class="dh-col-staff"><col class="dh-col-note"><col class="dh-col-ops">
      </colgroup>
      <thead><tr>
        <th class="ledger-check-cell"><input type="checkbox" id="dhCheckAll" title="全选本日显示结果" ${allChecked ? 'checked' : ''}></th>
        <th>楼宇/单位</th><th>问题描述</th><th>销号状态</th><th>整改人</th><th>备注</th><th class="dh-ops-cell">操作</th>
      </tr></thead>
      <tbody>${tbody}</tbody>
    </table>
  </div>`;
  const allBox = document.getElementById('dhCheckAll');
  if (allBox) allBox.indeterminate = !allChecked && someChecked;
  const bc = document.getElementById('dhBulkClose');
  const bd = document.getElementById('dhBulkDel');
  if (bc) bc.disabled = D.selected.size === 0;
  if (bd) bd.disabled = D.selected.size === 0;
  const cntEl = document.getElementById('dhHazardCountText');
  if (cntEl) cntEl.textContent = `本日 ${rows.length} 条${D.selected.size ? `（已勾选 ${D.selected.size} 条）` : ''}`;
}

function dailyRefreshDynamic() {
  dailyRefreshStatsDom();
  dailyRefreshDaysDom();
  dailyRefreshPhotosDom();
  dailyRefreshHazardDom();
  dailyRenderFormHints();
}

function dailyFormDraftItems() {
  const p = document.getElementById('dhProblem');
  const b = document.getElementById('dhBuilding');
  if (!p || !b) return [];
  return ledgerSplitForInput(p.value, b.value.trim(), '');
}

// 相似/重复提示走后端内存轻量接口（防抖 200ms + 序号防乱序），不拉全量历史台账到前端。
let _dhHintTimer = null;
let _dhHintSeq = 0;
let _dhHintResult = null; // { key, exact, similar } 仅对 key 匹配的当前输入生效，输入一变旧提示立即失效
function dailyHintQueryKey(raw, building, date) {
  return String(date || '') + '|' + String(building || '').trim() + '|' + String(raw || '').trim();
}
// A10a/A09 修复：查询调度与纯渲染彻底分离。结果只在 _dhHintResult.key 等于当前输入 key 时展示，
// 展示完直接 return，绝不以 immediate=true 自调重查；输入变化 key 改变自动作废旧结果并防抖查询新 key。
function dailyRenderFormHints(immediate) {
  const box = document.getElementById('dhFormHints');
  if (!box || !D) return;
  const p = document.getElementById('dhProblem');
  const b = document.getElementById('dhBuilding');
  const raw = p ? p.value.trim() : '';
  const building = b ? b.value.trim() : '';
  const date = D.date;
  const key = dailyHintQueryKey(raw, building, date);
  if (!raw) {
    _dhHintSeq += 1;
    _dhHintResult = null;
    if (_dhHintTimer) { clearTimeout(_dhHintTimer); _dhHintTimer = null; }
    box.innerHTML = '<div class="muted daily-hint-tip">录入即写入当天（' + esc(date) + '）隐患台账（来源「手工」）；同一楼宇/单位下完全相同的历史手工隐患会自动跳过不重复入库。</div>';
    return;
  }
  const items = dailyFormDraftItems();
  const baseHtml = ledgerSplitPreviewHtml(items, false, { building, date });
  const hit = _dhHintResult && _dhHintResult.key === key ? _dhHintResult : null;
  let html = baseHtml;
  if (hit) {
    const exactDup = hit.exact || [];
    const sim = hit.similar || [];
    if (exactDup.length) {
      html = baseHtml + `<div class="alert warn daily-similar-box">注意：有 ${exactDup.length} 条与已有手工隐患完全相同（保存时将自动跳过）：${exactDup.slice(0, 4).map((t) => `「${esc(t)}」`).join('、')}${exactDup.length > 4 ? ' 等' : ''}</div>`;
    } else if (sim.length) {
      const rowsTxt = sim.map((h) => `${esc(h.building || '')}：${esc(h.desc || '')}（${esc(h.found_date || '')}${h.close_date ? ' · 已销号' : ' · 未销号'}）`);
      html = baseHtml + `<div class="daily-similar-box"><div class="muted">已有相似手工隐患供核对（避免重复录入）：</div>${rowsTxt.map((t) => `<div class="daily-similar-line">· ${t}</div>`).join('')}</div>`;
    }
    box.innerHTML = html;
    return; // 已有当前输入的查询结果（含两数组皆空的命中）：只画框，绝不再触发查询
  }
  box.innerHTML = html;

  const projectAtQuery = S.project;
  const runQuery = async () => {
    _dhHintTimer = null;
    if (!D || S.page !== 'daily') return;
    const curP = document.getElementById('dhProblem');
    const curB = document.getElementById('dhBuilding');
    const curRaw = curP ? curP.value.trim() : '';
    const curBuilding = curB ? curB.value.trim() : '';
    if (!curRaw) return;
    const queryKey = dailyHintQueryKey(curRaw, curBuilding, D.date);
    if (_dhHintResult && _dhHintResult.key === queryKey) return;
    const seq = ++_dhHintSeq;
    let r;
    try {
      r = await api('/api/ledger/manual/similar', {
        project: projectAtQuery, building: curBuilding, problem: curRaw, date: D.date,
      });
    } catch (e) {
      return; // 网络异常不连环重试；保持当前基础预览，下次输入再查
    }
    if (seq !== _dhHintSeq || !D || S.page !== 'daily' || S.project !== projectAtQuery) return;
    const nowKey = dailyHintQueryKey(
      (document.getElementById('dhProblem') || {}).value || '',
      (document.getElementById('dhBuilding') || {}).value || '',
      D.date,
    );
    if (queryKey !== nowKey) {
      // 等待期间用户又改了字：丢弃迟到旧结果，为新输入重新排一次防抖查询
      dailyRenderFormHints(false);
      return;
    }
    const exact = r && r.ok && r.data && Array.isArray(r.data.exactTexts) ? r.data.exactTexts : [];
    const similar = r && r.ok && r.data && Array.isArray(r.data.similar) ? r.data.similar : [];
    _dhHintResult = { key: queryKey, exact, similar };
    D._hintExact = exact;
    D._hintSimilar = similar;
    dailyRenderFormHints(false); // 命中上面 _dhHintResult.key === key 分支，只渲染不查询，100% 收敛
  };
  if (_dhHintTimer) clearTimeout(_dhHintTimer);
  if (immediate === true) runQuery();
  else _dhHintTimer = setTimeout(runQuery, 200);
}

async function reloadDailyKeep() {
  if (!D) return;
  const okLoaded = await loadDailyData();
  if (okLoaded) dailyRefreshDynamic();
}

function setDailyDateAndReload(nextDate) {
  if (typeof invalidateDailyVideoCovers === 'function') invalidateDailyVideoCovers();
  if (!D) return Promise.resolve();
  setDailyDate(nextDate);
  D.date = nextDate;
  D.month = nextDate.slice(0, 7);
  // A06：切日期开始加载即清空旧日期照片列表并显示加载占位，旧卡片立刻不可点，杜绝误删新日期同哈希照片。
  D.loaded = false;
  D.items = [];
  D.photoRenderLimit = 30;
  D.selected.clear();
  D._hintExact = undefined;
  D._hintSimilar = undefined;
  _dhHintResult = null;
  _dhHintSeq += 1;
  if (_dhHintTimer) { clearTimeout(_dhHintTimer); _dhHintTimer = null; }
  const df = document.getElementById('dhDateFound');
  if (df) df.value = nextDate; // 只读框同步显示新选日期
  const dInput = document.getElementById('dhDate');
  if (dInput) dInput.value = nextDate;
  dailyRefreshStatsDom();
  dailyRefreshPhotosDom();
  return reloadDailyKeep();
}

async function uploadDailyPhotoFiles(files) {
  if (!D) return;
  const dateAtStart = D.date;
  const projectAtStart = S.project;
  const r = await uploadPhotosWithProgress(
    '上传每日巡检照片',
    files,
    '/api/daily/photo/upload',
    (extra) => ({ project: projectAtStart, date: dateAtStart, ...extra }),
    {},
  );
  await afterDailyPhotosChanged(r, { project: projectAtStart, date: dateAtStart });
}

async function pasteDailyPhotos() {
  if (!D) return;
  const dateAtStart = D.date;
  const projectAtStart = S.project;
  const r = await pastePhotosFromSystemClipboard({
    prefix: '粘贴每日巡检照片/视频',
    endpoint: '/api/daily/photo/upload',
    allowVideo: true,
    buildBody: (extra) => ({ project: projectAtStart, date: dateAtStart, ...extra }),
  });
  if (r) await afterDailyPhotosChanged(r, { project: projectAtStart, date: dateAtStart });
}

async function afterDailyPhotosChanged(r, ctx) {
  if (!D || !r) return;
  // A03：闭包固定「上传那一刻」的项目、日期与文件哈希快照，跨日/切项目后点撤销绝不会按新日期或文件名误删。
  const undoProject = (ctx && ctx.project) || S.project;
  const undoDate = (ctx && ctx.date) || (D && D.date) || S.dailyDate;
  if (r.empty && !(r.failed && r.failed.length)) return;
  await reloadDailyKeep();
  // 只要成功新增照片就能撤销照片（带 expect_hash，不动视频）；部分成功+部分失败、只成功视频等所有情况都统一给汇总 toast。
  notifyUploadResultSummary(r, {
    endpoint: '/api/daily/photo/delete',
    isDaily: true,
    makeBaseBody: () => ({ project: undoProject, date: undoDate }),
    onAfterUndo: async () => {
      if (D && S.page === 'daily') await reloadDailyKeep();
    },
  });
}

async function rotateDailyPhotoByHash(hash, direction, isFromViewer) {
  if (!D) return;
  if (!D.loaded) { toast('正在加载所选日期的照片，请稍候再操作', true); return; }
  const item = D.items.find((x) => x.hash === hash);
  if (item && !dailyIsPureLocal(item)) {
    const ext = dailyExternalSummary(item);
    toast(`${ext.short}照片请到对应来源页面旋转，本页不会改动它`, true, { duration: 4200 });
    return;
  }
  // 记录该哈希在本页对应的文件 rel，旋转后只刷新这一张图的浏览器缓存 URL。
  const rels = item ? (item.sources || []).filter((s) => s.kind === 'local').map((s) => s.rel) : [];
  const res = await api('/api/daily/photo/rotate', { project: S.project, date: D.date, hash, direction });
  if (!res.ok) { toast(res.error || '旋转失败', true); return; }
  rels.forEach(dailyBumpRelVersion);
  await reloadDailyKeep();
  const failed = (res.data && res.data.failed) || [];
  if (failed.length) toast(`部分位置旋转失败：${failed.join('；')}`, true);
  if (isFromViewer) dailyUpdateViewerDom();
}

async function deleteDailyPhotoByHash(hash) {
  if (!D) return;
  if (!D.loaded) { toast('正在加载所选日期的照片，请稍候再操作', true); return; }
  const item = D.items.find((x) => x.hash === hash);
  if (!item) { toast('该照片已不在当前列表，请刷新查看'); return; }
  if (!dailyIsPureLocal(item)) {
    const ext = dailyExternalSummary(item);
    toast(`${ext.short}照片请到对应来源页面删除，本页不会删除它`, true, { duration: 4200 });
    return;
  }
  if (!(await askConfirm('确定删除这张本页上传的照片吗？（不会删除实测记录或承租月检里的任何照片）', { okText: '确定删除', danger: true }))) return;
  const res = await api('/api/daily/photo/delete', { project: S.project, date: D.date, hash });
  if (!res.ok) { toast(res.error || '删除失败', true); await reloadDailyKeep(); return; }
  await reloadDailyKeep();
  const failed = (res.data && res.data.failed) || [];
  if (failed.length) toast(`部分删除失败：${failed.join('；')}`, true);
  else toast('已删除本页照片');
}

async function clearDailyLocalPhotos() {
  if (!D || D.localFiles === 0) return;
  const date = D.date;
  if (!(await askConfirm(`确定清空 ${date} 在本页上传目录中的 ${D.localFiles} 个照片文件吗？\n\n• 不会删除实测记录、承租月检里的任何照片；\n• 与实测/月检相同内容的照片仍会从对应来源正常显示。`, { okText: '确定清空', danger: true }))) return;
  const r = await runTask(`清空 ${date} 本页上传照片`, '/api/daily/photo/clear', (task) => ({ project: S.project, date, task }));
  if (!r.ok) { toast(r.error || '清空失败', true); return; }
  await reloadDailyKeep();
  const failed = (r.data && r.data.failed) || [];
  if (failed.length) toast(`已删除部分照片，${failed.length} 张删除失败已保留：${failed[0]}`, true, { duration: 8000 });
  else toast(`已清空本页上传的 ${Number(r.data && r.data.deleted || 0)} 个照片文件，实测/月检照片未受影响`);
}

// ==================== 全局统一媒体灯箱（支持照片放大与每日巡检视频播放，独立于 #modalBox） ====================
let _plb = null;
let _plbPrevFocus = null;

function stopLightboxVideo() {
  const vid = document.getElementById('plbVideo');
  if (vid) {
    try { vid.pause(); } catch (_) {}
    try { vid.removeAttribute('src'); vid.load(); } catch (_) {}
  }
}

function openPhotoLightbox(items, startIdx, opts) {
  if (!Array.isArray(items) || !items.length) return;
  closePhotoLightbox();
  _plbPrevFocus = (typeof document !== 'undefined' && document.activeElement) ? document.activeElement : null;
  const o = opts || {};
  _plb = {
    list: items.map((it) => (typeof it === 'string' ? { kind: 'image', src: it, name: '' } : { kind: it.kind || 'image', ...it })),
    idx: Math.max(0, Math.min(Number(startIdx) || 0, items.length - 1)),
    title: o.title || '查看照片',
  };
  const mask = document.createElement('div');
  mask.id = 'photoLightboxMask';
  mask.className = 'lightbox photo-lb-mask';
  mask.setAttribute('role', 'dialog');
  mask.setAttribute('aria-modal', 'true');
  mask.setAttribute('aria-label', '照片或视频查看');
  mask.innerHTML = `
    <div class="photo-lb-card">
      <div class="photo-lb-top">
        <span id="plbTitle" class="photo-lb-title">查看照片</span>
        <button type="button" class="photo-lb-x lightbox-close" id="plbX" data-close-lightbox title="关闭（Esc）" aria-label="关闭">×</button>
      </div>
      <div class="photo-lb-stage" id="plbStage">
        <img id="plbImg" class="photo-lb-img" src="" alt="照片大图">
        <video id="plbVideo" class="photo-lb-video" controls playsinline preload="metadata" style="display:none"></video>
        <div id="plbErr" class="photo-lb-err hidden">文件加载失败，可能已被移动或删除</div>
      </div>
      <div id="plbMeta" class="photo-lb-meta"></div>
      <div class="toolbar photo-lb-toolbar">
        <button type="button" class="btn" id="plbPrev">← 上一张</button>
        <button type="button" class="btn" id="plbNext">下一张 →</button>
        <button type="button" class="btn" id="plbRotL">↺ 左转</button>
        <button type="button" class="btn" id="plbRotR">↻ 右转</button>
        <button type="button" class="btn" id="plbSysOpen" style="display:none">用系统播放器打开</button>
        <span class="spacer"></span>
        <button type="button" class="btn primary" id="plbClose" data-close-lightbox>关闭</button>
      </div>
    </div>`;
  document.body.appendChild(mask);
  $('#plbClose').onclick = closePhotoLightbox;
  $('#plbX').onclick = closePhotoLightbox;
  $('#plbPrev').onclick = () => stepPhotoLightbox(-1);
  $('#plbNext').onclick = () => stepPhotoLightbox(1);
  $('#plbRotL').onclick = () => rotatePhotoLightbox('left');
  $('#plbRotR').onclick = () => rotatePhotoLightbox('right');
  $('#plbSysOpen').onclick = async () => {
    if (!_plb) return;
    const cur = _plb.list[_plb.idx];
    if (!cur) return;
    try {
      if (typeof cur.onOpenSystem === 'function') { await cur.onOpenSystem(); return; }
      if (cur.openSystemPayload) {
        const r = await api('/api/daily/video/open-system', cur.openSystemPayload);
        if (!r || !r.ok) toast((r && r.error) || '打开系统播放器失败', true);
      }
    } catch (e) { toast('打开系统播放器失败：' + String((e && e.message) || e), true); }
  };
  const vid = $('#plbVideo');
  vid.onerror = () => {
    const m = $('#plbMeta');
    if (vid.style.display !== 'none' && m) {
      m.textContent = '内置播放器无法解码此视频编码（常见于 H.265 视频）。请点击下方「用系统播放器打开」观看完整视频。';
    }
  };
  mask.onclick = (e) => {
    if (e.target === mask || e.target.id === 'plbStage') closePhotoLightbox();
  };
  const img = $('#plbImg');
  img.onerror = () => {
    img.style.visibility = 'hidden';
    const err = $('#plbErr');
    if (err) err.classList.remove('hidden');
  };
  img.onload = () => {
    img.style.visibility = '';
    const err = $('#plbErr');
    if (err) err.classList.add('hidden');
  };
  document.addEventListener('keydown', photoLightboxKeydown, true);
  try { $('#plbClose').focus(); } catch (_) {}
  renderPhotoLightbox();
}

function closePhotoLightbox() {
  stopLightboxVideo();
  const old = document.getElementById('photoLightboxMask');
  if (old) old.remove();
  document.removeEventListener('keydown', photoLightboxKeydown, true);
  const wasOpen = !!_plb || !!old;
  _plb = null;
  const prevFocus = _plbPrevFocus;
  _plbPrevFocus = null;
  if (wasOpen && prevFocus && prevFocus.isConnected !== false && typeof prevFocus.focus === 'function') {
    try { prevFocus.focus(); } catch (_) {}
  }
}

function photoLightboxKeydown(e) {
  if (!_plb) return;
  if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
  const cur = _plb.list[_plb.idx];
  const vid = document.getElementById('plbVideo');
  const isVidItem = !!(cur && (cur.kind === 'video' || cur.isVideo === true));
  if (isVidItem && vid) {
    // 焦点在 <video>（或事件目标就是视频元素）上：不拦截左右键，让原生 controls 左右键快退/快进正常工作。
    const t = e.target;
    const ae = document.activeElement;
    const tInVideo = !!(t && (t === vid || t.tagName === 'VIDEO' || (t.closest && t.closest('video') === vid)));
    const aeInVideo = !!(ae && (ae === vid || ae.tagName === 'VIDEO' || (ae.closest && ae.closest('video') === vid)));
    if (tInVideo || aeInVideo) return;
  }
  e.preventDefault();
  e.stopPropagation();
  stepPhotoLightbox(e.key === 'ArrowLeft' ? -1 : 1);
}

function stepPhotoLightbox(delta) {
  if (!_plb || !_plb.list.length) return;
  const n = _plb.list.length;
  const nextIdx = (_plb.idx + delta + n) % n;
  if (nextIdx === _plb.idx) return; // 只有 1 项时原地取模仍同下标：不重绘，避免视频重头播放
  _plb.idx = nextIdx;
  renderPhotoLightbox();
}

async function rotatePhotoLightbox(direction) {
  if (!_plb) return;
  const cur = _plb.list[_plb.idx];
  if (!cur || cur.kind === 'video' || typeof cur.onRotate !== 'function' || cur._rotBusy) return;
  cur._rotBusy = true;
  const bL = $('#plbRotL');
  const bR = $('#plbRotR');
  if (bL) bL.disabled = true;
  if (bR) bR.disabled = true;
  try {
    const newSrc = await cur.onRotate(direction);
    if (newSrc && _plb) cur.src = newSrc;
    if (_plb) renderPhotoLightbox();
  } catch (e) {
    if (!e || !e.message || e.message !== '旋转未完成') {
      toast((e && e.message) || '旋转失败', true);
    }
  } finally {
    cur._rotBusy = false;
    if (bL) bL.disabled = false;
    if (bR) bR.disabled = false;
  }
}

function renderPhotoLightbox() {
  if (!_plb) return;
  const n = _plb.list.length;
  if (!n) { closePhotoLightbox(); return; }
  _plb.idx = Math.max(0, Math.min(_plb.idx, n - 1));
  const cur = _plb.list[_plb.idx];
  const img = $('#plbImg');
  const vid = $('#plbVideo');
  if (!img || !vid) return;
  const isVideo = cur.kind === 'video' || cur.isVideo === true;
  stopLightboxVideo();
  const errBox = $('#plbErr');
  if (errBox) errBox.classList.add('hidden');
  if (isVideo) {
    img.style.display = 'none';
    img.removeAttribute('src');
    vid.style.display = '';
    if (cur.poster) vid.poster = cur.poster;
    vid.src = cur.src;
  } else {
    vid.style.display = 'none';
    img.style.display = '';
    img.style.visibility = '';
    if (img.getAttribute('src') !== cur.src) img.src = cur.src;
  }
  const t = $('#plbTitle');
  if (t) t.textContent = `${_plb.title}（${_plb.idx + 1} / ${n}）`;
  const m = $('#plbMeta');
  if (m) m.textContent = isVideo
    ? [cur.name || '', cur.caption || '点击画面播放/暂停，可拖动进度条'].filter(Boolean).join(' · ')
    : [cur.name || '', cur.caption || ''].filter(Boolean).join(' · ');
  const canRot = !isVideo && typeof cur.onRotate === 'function';
  const bL = $('#plbRotL');
  const bR = $('#plbRotR');
  if (bL) bL.style.display = canRot ? '' : 'none';
  if (bR) bR.style.display = canRot ? '' : 'none';
  const sysBtn = $('#plbSysOpen');
  if (sysBtn) sysBtn.style.display = isVideo ? '' : 'none';
  const prev = $('#plbPrev');
  const next = $('#plbNext');
  if (prev) prev.disabled = n <= 1;
  if (next) next.disabled = n <= 1;
}

// ==================== 每日巡检本页视频：展示、封面懒抓帧、灯箱播放与删除 ====================
function dailyFilteredVideos() {
  if (!D || !Array.isArray(D.videos)) return [];
  const src = D.source || 'all';
  if (src !== 'all' && src !== 'local') return []; // 视频只属于本页：来源选实测/月检时不展示
  const kw = (D.photoSearch || '').trim();
  return D.videos.filter((v) => !kw || textSearchMatch(String(v.name || ''), kw));
}

function dailyVideoUrl(rel) {
  return '/video/' + String(rel || '').split('/').map(encodeURIComponent).join('/');
}

function formatVideoBytes(b) {
  const n = Number(b) || 0;
  if (n >= 1024 * 1024 * 1024) return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GB';
  if (n >= 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MB';
  return Math.max(1, Math.round(n / 1024)) + ' KB';
}

function openDailyVideoViewer(startIdx, posterMap) {
  if (!D) return;
  const vids = dailyFilteredVideos();
  if (!vids.length) return;
  const items = vids.map((v) => ({
    kind: 'video',
    src: dailyVideoUrl(v.rel),
    name: v.name,
    caption: `每日巡检 · ${D.date} · ${formatVideoBytes(v.size)}（仅保存在本页）`,
    openSystemPayload: { project: D.project, date: D.date, filename: v.name },
  }));
  openPhotoLightbox(items, startIdx, { title: '播放巡检视频' });
}

async function deleteDailyVideoByIndex(idx) {
  if (!D) return;
  const vids = dailyFilteredVideos();
  const v = vids[idx];
  if (!v) return;
  const ok = await askConfirm(`确定删除本页视频「${v.name}」（${formatVideoBytes(v.size)}）吗？只删每日巡检本页里的这个视频，不影响照片；另一台电脑同步时也会删除。`, { okText: '删除视频', danger: true });
  if (!ok) return;
  const r = await api('/api/daily/video/delete', { project: D.project, date: D.date, filename: v.name, expect_hash: v.hash || '' });
  if (!r || !r.ok) { toast((r && r.error) || '删除视频失败', true); return; }
  toast('视频已删除');
  await reloadDailyKeep();
}

// 封面首帧懒抓帧：并发严格 1、按 hash 缓存上限 200 条、单张超时 4 秒、抓完立即释放离屏 video。
const _dvCoverCache = new Map();
const _dvCoverFailMap = new Map();  // key -> 失败时间戳（负缓存 TTL 10 分钟，上限 200，防坏视频每次渲染反复抓帧卡 4 秒）
const _dvCoverQueue = [];
let _dvCoverDraining = false;
let _dvCoverEpoch = 0;
let _dvCoverAbortActive = null;
const DV_COVER_FAIL_TTL = 10 * 60 * 1000;

// 切日期 / 切来源筛选 / 离开每日页：递增代次并立即中止当前在抓帧的离屏 video，清掉过期队列。
function invalidateDailyVideoCovers() {
  _dvCoverEpoch += 1;
  if (_dvCoverAbortActive) {
    const abortFn = _dvCoverAbortActive;
    _dvCoverAbortActive = null;
    try { abortFn(); } catch (_) {}
  }
  for (let i = _dvCoverQueue.length - 1; i >= 0; i--) {
    if (!_dvCoverQueue[i] || _dvCoverQueue[i].epoch !== _dvCoverEpoch) _dvCoverQueue.splice(i, 1);
  }
}

function hydrateDailyVideoCovers(videos) {
  if (!Array.isArray(videos) || !videos.length) return;
  const now = Date.now();
  for (const v of videos) {
    const key = String(v.hash || v.rel || v.name);
    const url = dailyVideoUrl(v.rel);
    const cached = _dvCoverCache.get(key);
    if (cached) { applyDailyVideoCover(key, cached); continue; }
    const failAt = _dvCoverFailMap.get(key);
    if (failAt) {
      if (now - failAt < DV_COVER_FAIL_TTL) continue; // 负缓存有效期内不再反复尝试坏视频
      _dvCoverFailMap.delete(key);
    }
    if (_dvCoverQueue.some((q) => q.key === key)) continue;
    _dvCoverQueue.push({ key, url, epoch: _dvCoverEpoch });
  }
  if (!_dvCoverDraining) drainDailyVideoCovers();
}

function applyDailyVideoCover(key, dataUrl) {
  const cards = document.querySelectorAll(`.dv-video-card[data-dv-hash="${CSS.escape(key)}"]`);
  cards.forEach((card) => {
    const img = card.querySelector('.dv-cover-img');
    const poster = card.querySelector('.dv-video-poster');
    if (img) { img.src = dataUrl; img.style.display = 'block'; }
    if (poster) poster.style.display = 'none';
  });
}

async function drainDailyVideoCovers() {
  if (_dvCoverDraining) return;
  _dvCoverDraining = true;
  try {
    while (_dvCoverQueue.length) {
      for (let i = _dvCoverQueue.length - 1; i >= 0; i--) {
        if (!_dvCoverQueue[i] || _dvCoverQueue[i].epoch !== _dvCoverEpoch) _dvCoverQueue.splice(i, 1);
      }
      if (!_dvCoverQueue.length) break;
      if (typeof S !== 'undefined' && S.page !== 'daily') {
        if (_dvCoverAbortActive) { try { _dvCoverAbortActive(); } catch (_) {} _dvCoverAbortActive = null; }
        _dvCoverQueue.length = 0;
        break;
      }
      const job = _dvCoverQueue.shift();
      if (!job || job.epoch !== _dvCoverEpoch) continue;
      _dvCoverAbortActive = null;
      let dataUrl = null;
      try {
        dataUrl = await grabVideoFrameDataUrl(job.url, 4000, (abortFn) => { _dvCoverAbortActive = abortFn; });
      } catch (_) { dataUrl = null; }
      _dvCoverAbortActive = null;
      const stale = job.epoch !== _dvCoverEpoch || (typeof S !== 'undefined' && S.page !== 'daily');
      if (stale) continue; // 代次过期/切页/主动中止：既不写成功缓存也不误写负缓存
      if (dataUrl) {
        _dvCoverFailMap.delete(job.key);
        _dvCoverCache.set(job.key, dataUrl);
        if (_dvCoverCache.size > 200) {
          const firstKey = _dvCoverCache.keys().next().value;
          _dvCoverCache.delete(firstKey);
        }
        applyDailyVideoCover(job.key, dataUrl);
      } else {
        _dvCoverFailMap.set(job.key, Date.now());
        if (_dvCoverFailMap.size > 200) {
          const oldestFailKey = _dvCoverFailMap.keys().next().value;
          _dvCoverFailMap.delete(oldestFailKey);
        }
      }
    }
  } finally {
    _dvCoverAbortActive = null;
    _dvCoverDraining = false;
  }
}

function grabVideoFrameDataUrl(url, timeoutMs, registerAbort) {
  return new Promise((resolve) => {
    let settled = false;
    let seekRequested = false;
    let captureOnData = false;
    const vid = document.createElement('video');
    vid.muted = true;
    vid.playsInline = true;
    vid.preload = 'auto';
    const done = (val) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      vid.onloadedmetadata = null;
      vid.onloadeddata = null;
      vid.onseeked = null;
      vid.onerror = null;
      try { vid.pause(); vid.removeAttribute('src'); vid.load(); } catch (_) {}
      resolve(val);
    };
    const timer = setTimeout(() => done(null), timeoutMs);
    if (typeof registerAbort === 'function') {
      try { registerAbort(() => done(null)); } catch (_) {}
    }
    const captureFrame = () => {
      if (settled) return;
      try {
        const w = 360;
        const ratio = vid.videoWidth && vid.videoHeight ? vid.videoHeight / vid.videoWidth : 1.3;
        const canvas = document.createElement('canvas');
        canvas.width = w;
        canvas.height = Math.max(1, Math.round(w * ratio));
        const ctx = canvas.getContext('2d');
        ctx.drawImage(vid, 0, 0, canvas.width, canvas.height);
        done(canvas.toDataURL('image/jpeg', 0.8));
      } catch (_) { done(null); }
    };
    const trySeek = () => {
      if (seekRequested || settled) return;
      seekRequested = true;
      let target = 0;
      try {
        const dur = Number(vid.duration);
        target = (Number.isFinite(dur) && dur > 0) ? Math.min(0.4, dur * 0.1) : 0;
      } catch (_) {}
      try {
        if (target === 0) {
          // currentTime 本来就是 0 时部分内核不再触发 seeked，等 loadeddata 后直接抓当前帧
          if (vid.readyState >= 2) captureFrame();
          else captureOnData = true;
          return;
        }
        vid.currentTime = target;
      } catch (_) { captureFrame(); }
    };
    vid.onerror = () => done(null);
    vid.onloadedmetadata = () => { trySeek(); };
    vid.onloadeddata = () => {
      if (!seekRequested) trySeek();
      else if (captureOnData) captureFrame();
    };
    vid.onseeked = captureFrame;
    try { vid.src = url; } catch (_) { done(null); }
  });
}

// 大图预览：基于当前网格过滤后的可见列表，支持左右翻页；纯本页照片才显示旋转按钮。
let _dailyViewer = null;
function openDailyPhotoViewer(startIdx) {
  const list = dailyFilteredPhotos();
  if (!list.length) return;
  const idx = Math.max(0, Math.min(startIdx, list.length - 1));
  _dailyViewer = { idx, list };
  showModal(`<h3 id="dvDailyTitle">查看照片</h3>
    <div class="daily-viewer-stage"><img id="dvDailyImg" class="daily-viewer-img" src="" alt="照片大图"></div>
    <div id="dvDailyMeta" class="muted daily-viewer-meta"></div>
    <div class="toolbar"><div class="spacer"></div>
      <button type="button" class="btn" id="dvPrev">← 上一张</button>
      <button type="button" class="btn" id="dvRotL">↺ 左转</button>
      <button type="button" class="btn" id="dvRotR">↻ 右转</button>
      <button type="button" class="btn" id="dvNext">下一张 →</button>
      <button type="button" class="btn primary" id="dvClose">关闭</button>
    </div>`, {
    cls: 'daily-viewer-modal',
    onClose: () => {
      _dailyViewer = null;
      document.removeEventListener('keydown', dailyViewerKeydown, true);
    },
  });
  dailyUpdateViewerDom();
  $('#dvPrev').onclick = () => dailyStepViewer(-1);
  $('#dvNext').onclick = () => dailyStepViewer(1);
  $('#dvClose').onclick = closeModal;
  $('#dvRotL').innerHTML = uiIco('rotLeft') + ' 左转';
  $('#dvRotR').innerHTML = uiIco('rotRight') + ' 右转';
  $('#dvRotL').onclick = () => {
    const cur = currentViewerItem();
    if (cur) rotateDailyPhotoByHash(cur.hash, 'left', true);
  };
  $('#dvRotR').onclick = () => {
    const cur = currentViewerItem();
    if (cur) rotateDailyPhotoByHash(cur.hash, 'right', true);
  };
  document.addEventListener('keydown', dailyViewerKeydown, true);
}

function currentViewerItem() {
  if (!_dailyViewer) return null;
  if (!_dailyViewer.list.length) return null;
  _dailyViewer.idx = Math.max(0, Math.min(_dailyViewer.idx, _dailyViewer.list.length - 1));
  return _dailyViewer.list[_dailyViewer.idx] || null;
}

function dailyViewerKeydown(e) {
  if (!_dailyViewer) return;
  if (e.key === 'ArrowLeft') { e.preventDefault(); e.stopPropagation(); dailyStepViewer(-1); }
  else if (e.key === 'ArrowRight') { e.preventDefault(); e.stopPropagation(); dailyStepViewer(1); }
}

function dailyStepViewer(delta) {
  if (!_dailyViewer || !_dailyViewer.list.length) return;
  const n = _dailyViewer.list.length;
  _dailyViewer.idx = (_dailyViewer.idx + delta + n) % n;
  dailyUpdateViewerDom();
}

function dailyUpdateViewerDom() {
  if (!_dailyViewer) return;
  _dailyViewer.list = dailyFilteredPhotos();
  const cur = currentViewerItem();
  const img = document.getElementById('dvDailyImg');
  if (!cur || !img) { closeModal(); return; }
  const src0 = (cur.sources && cur.sources[0]) || { rel: cur.rel };
  img.src = photoThumbSrc(dailyRelUrl('/photo/', src0.rel)) + (_dailyPhotoBumpedRel.has(src0.rel) ? `&rv=${_dailyPhotoBumpedRel.get(src0.rel)}` : '');
  const t = document.getElementById('dvDailyTitle');
  if (t) t.textContent = `查看照片（${_dailyViewer.idx + 1} / ${_dailyViewer.list.length}）`;
  const m = document.getElementById('dvDailyMeta');
  if (m) {
    const desc = (cur.sources || []).map((s) => `${s.label}${s.target ? '·' + s.target : ''}（${s.name}）`).join('；');
    m.textContent = dailyIsPureLocal(cur) ? `${desc} · 本页上传照片，可在此旋转` : `${desc} · 来自外部记录的照片，请到对应来源页面修改/旋转`;
  }
  const pureLocal = dailyIsPureLocal(cur);
  const rotL = document.getElementById('dvRotL');
  const rotR = document.getElementById('dvRotR');
  if (rotL) rotL.style.display = pureLocal ? '' : 'none';
  if (rotR) rotR.style.display = pureLocal ? '' : 'none';
  const prev = document.getElementById('dvPrev');
  const next = document.getElementById('dvNext');
  if (prev) prev.disabled = _dailyViewer.list.length <= 1;
  if (next) next.disabled = _dailyViewer.list.length <= 1;
}

async function submitDailyHazards() {
  if (!D) return;
  const found = D.date; // 强制锁定为顶部所选日期，绝不使用其他日期
  const bldEl = document.getElementById('dhBuilding');
  const probEl = document.getElementById('dhProblem');
  const noteEl = document.getElementById('dhNote');
  const building = (bldEl && bldEl.value || '').trim();
  const problemRaw = (probEl && probEl.value || '').trim();
  const note = (noteEl && noteEl.value || '').trim();
  const okBuilding = !!(D._dhBuildingCombo && D._dhBuildingCombo.isValid());
  const pass = validateRequired([
    { el: bldEl, label: '楼宇/单位名称', test: () => okBuilding },
    { el: probEl, label: '问题描述' },
  ]);
  if (!pass) return;
  if (!okBuilding) { toast('楼宇/单位名称必须从下拉候选里点选（楼栋或承租单位）', true); return; }
  const items = ledgerSplitForInput(problemRaw, building, '');
  const listToSend = items.length ? items : [problemRaw];
  if (listToSend.length > 1 && !(await askConfirm(`这段内容将拆分为 ${listToSend.length} 条隐患（均登记在 ${found}），确定保存吗？`))) return;

  const btn = document.getElementById('dhAddBtn');
  if (btn) { btn.disabled = true; btn.textContent = '保存中…'; }
  // A11/A12：记录本次提交文本快照，回来后只在真正入库且用户未继续改动时才清空对应输入框。
  const submittedProblem = probEl ? probEl.value : '';
  const submittedNote = noteEl ? noteEl.value : '';
  // 一次批量请求：服务端单事务写入 + 按「同楼宇+同问题」跨历史去重跳过 + 强制使用当天日期。
  const r = await api('/api/ledger/manual/batch-add', {
    project: S.project,
    date: found,
    items: listToSend.map((text) => ({ building, desc: text, remark: note })),
  });
  if (btn) { btn.disabled = false; btn.innerHTML = `${uiIco('plus')}添加隐患`; }
  if (!r.ok) {
    toast(r.error || '保存失败（整批未写入，请核对后重试）', true, { duration: 7000 });
    return;
  }
  const saved = Number(r.data && r.data.saved) || 0;
  const skipped = Number(r.data && r.data.skipped) || 0;
  if (note) await ensureNoteInLibrary(note);
  if (saved > 0) {
    if (probEl && probEl.value === submittedProblem) probEl.value = '';
    if (noteEl && noteEl.value === submittedNote) noteEl.value = '';
  }
  if (D) {
    D.draftProblem = probEl ? probEl.value : '';
    D.draftNote = noteEl ? noteEl.value : '';
    D._hintExact = undefined;
    D._hintSimilar = undefined;
  }
  _dhHintResult = null;
  await reloadDailyKeep();

  const parts = [];
  if (saved) parts.push(`新增 ${saved} 条`);
  if (skipped) parts.push(`已存在跳过 ${skipped} 条`);
  if (saved > 0) {
    toast(`已同步到隐患台账（${found}）：${parts.join('，') || '无变化'}`, false, { duration: skipped ? 4200 : 3000 });
  } else {
    // 全重复 saved=0：保留用户原稿不抹掉，用温和提示而非红错。
    toast(skipped ? `有 ${skipped} 条与已有手工隐患完全相同，未重复入库（已保留输入内容，可直接修改后重试）` : '没有需要新增的隐患', false, { duration: 4800 });
  }
}

function openDailyExportDialog() {
  if (!D) return;
  const date = D.date;
  const month = D.month;
  openExportDialog({
    icon: '📷',
    title: '导出每日巡检照片包',
    exportKind: 'photos',
    summary: `项目：${esc(S.project || '')} · 当前日期：${esc(date)}`,
    kind: 'zip',
    optionsHtml: `<div class="grid2" style="margin:8px 0 10px">
        <label class="field">时间范围
          <select class="inp" id="dexpRange">
            <option value="day">仅所选日期（${esc(date)}）</option>
            <option value="month">整个月份（${esc(month)}）</option>
          </select>
        </label>
        <label class="field">照片范围
          <select class="inp" id="dexpKind">
            <option value="all">全部巡检照片（本页+实测+月检，按内容去重）</option>
            <option value="local">仅本页上传的照片</option>
            <option value="videos">本页视频（原 MP4 视频包，不含照片和报告）</option>
          </select>
        </label>
      </div>
      <div class="alert info">按「日期 → 每日巡检照片 / 实测记录照片 / 租赁单位检查照片」分目录打包；统一竖版 JPEG、同一天内同内容只打一份，不生成隐患表格（隐患请到「隐患台账」页导出）。</div>`,
    prepare: () => {
      const range = ($('#dexpRange') && $('#dexpRange').value) || 'day';
      const kind = ($('#dexpKind') && $('#dexpKind').value) || 'all';
      if (kind === 'videos') {
        return { _exportKindOverride: 'videos', month: range === 'day' ? date.slice(0, 7) : month, date, daily_scope: range, kind: 'daily' };
      }
      return {
        month: range === 'day' ? date.slice(0, 7) : month,
        date,
        daily_scope: range,
        kind: kind === 'local' ? 'daily' : 'all',
      };
    },
    run: (task, p) => api('/api/export/photos', { project: S.project, month: p.month, kind: p.kind, date: p.date, daily_scope: p.daily_scope, task }),
  });
}

async function renderDaily(main, renderSeq) {
  if (!S.project) {
    main.innerHTML = `<h1 class="page-title">${uiIco('calendar')} 每日消防巡检</h1><div class="alert info">请先在左上角选择项目。</div>`;
    D = null;
    return;
  }
  if (D && D.project !== S.project) D = null;
  const prevState = D;
  const date = prevState ? prevState.date : initialDailyDate();
  S.dailyDate = date;
  D = {
    project: S.project,
    date,
    month: date.slice(0, 7),
    source: prevState ? prevState.source : 'all',
    photoSearch: prevState ? prevState.photoSearch : '',
    hazardSearch: prevState ? prevState.hazardSearch : '',
    items: prevState && prevState.loaded ? prevState.items : [],
    videos: prevState && prevState.loaded ? (prevState.videos || []) : [],
    counts: prevState && prevState.loaded ? prevState.counts : { all: 0, local: 0, fire: 0, tenant: 0 },
    localFiles: prevState && prevState.loaded ? prevState.localFiles : 0,
    days: prevState && prevState.loaded ? prevState.days : [],
    hazards: prevState && prevState.loaded ? prevState.hazards : [],
    hazardCounts: prevState ? prevState.hazardCounts : {},
    meta: prevState ? prevState.meta || {} : {},
    loaded: !!(prevState && prevState.loaded),
    selected: new Set(prevState && prevState.date === date ? [...prevState.selected] : []),
    draftBuilding: prevState ? prevState.draftBuilding || '' : '',
    draftProblem: prevState ? prevState.draftProblem || '' : '',
    draftNote: prevState ? prevState.draftNote || '' : '',
    _dhBuildingCombo: null,
  };
  _ledgerMetaOverride = D.meta;

  main.innerHTML = `
    <div class="page-head sticky-head daily-sticky-bar">
      <div class="page-bar-left daily-bar-left">
        <h1 class="page-title">${uiIco('calendar')} 每日消防巡检</h1>
        <span class="daily-bar-summary page-bar-summary" id="dhInlineStat">照片 0 张 · 本日隐患 0 条</span>
      </div>
      <div class="page-actions">
        <label class="field-inline"><span class="muted">月份</span><select class="inp bar-sel-month" id="dhMonthSel"></select></label>
        <button type="button" class="btn btn-sq" id="dhPrevDay" title="前一天" aria-label="前一天">‹</button>
        <input type="date" class="inp bar-sel-date" id="dhDate" value="${esc(date)}" title="切换查看与登记的日期（本页隐患只登记并显示此日期）">
        <button type="button" class="btn btn-sq" id="dhNextDay" title="后一天" aria-label="后一天">›</button>
        <button type="button" class="btn" id="dhTodayBtn">今天</button>
        <button type="button" class="btn primary" id="dhExportBtn">${uiIco('download')}导出照片包</button>
      </div>
    </div>

    <div class="card daily-strip-card">
      <div class="daily-strip-head"><span class="muted">本月日期速览（点日期直接切换）</span><span class="muted">每列：日期 · 当天去重照片数 · 当天日常隐患数</span></div>
      <div class="daily-days-strip" id="dhDaysStrip"><span class="muted">加载中…</span></div>
    </div>

    <div class="card" id="dhUploadCard" style="margin-bottom:12px">
      <div class="card-title">${uiIco('camera')} 每日巡检照片</div>
      <div class="daily-toolbar-row">
        <div class="daily-chip-group">
          <button type="button" class="daily-chip is-on" data-dh-src="all">全部 (0)</button>
          <button type="button" class="daily-chip" data-dh-src="local">本页上传 (0)</button>
          <button type="button" class="daily-chip" data-dh-src="fire">实测记录 (0)</button>
          <button type="button" class="daily-chip" data-dh-src="tenant">承租月检 (0)</button>
        </div>
        <input type="search" class="inp daily-search-inp" id="dhPhotoSearch" placeholder="筛选文件名、楼栋/单位" value="${esc(D.photoSearch || '')}">
        <div class="daily-actions-group">
          <button type="button" class="btn primary" id="dhPasteBtn">${uiIco('camera')}粘贴照片/视频</button>
          <button type="button" class="btn" id="dhPickBtn">选择照片/视频</button>
          <button type="button" class="btn" id="dhClearBtn" disabled>清空本页上传</button>
        </div>
        <input type="file" id="dhPhotoFiles" accept=".jpg,.jpeg,.png,.bmp,image/jpeg,image/png,image/bmp,.mp4,.mov,video/mp4,video/quicktime" multiple hidden>
      </div>
      <div class="muted daily-photo-hint">粘贴（或 Ctrl+V）、点选、直接拖入照片与 MP4/MOV 视频到本页（可拖整个文件夹，隐藏/系统文件自动跳过）；照片自动摆正转竖版并按内容去重，视频按原文件内容去重。视频仅保存在本页（不进实测/承租/报告），可点击播放。<b>清空只清本页照片，绝不动视频。</b></div>
      <div id="dhPhotoGrid">${D.loaded ? '' : '<div class="loading">正在加载照片…</div>'}</div>
    </div>

    <div class="card">
      <div class="card-title">${uiIco('edit')} 日常隐患登记</div>
      <div class="daily-hazard-subhead">
        <span class="muted">只登记下方所选日期的日常隐患，实时写入「隐患台账」（来源「手工」）；下方列表也只显示本日手工隐患，历史全部台账与导出去隐患台账。</span>
        <button type="button" class="btn sm" id="dhGoLedgerBtn">去隐患台账查看/导出 ›</button>
      </div>
      <div class="daily-quick-form">
        <div class="daily-form-top">
          <label class="field"><span>发现日期</span><input type="text" class="inp" id="dhDateFound" value="${esc(date)}" readonly aria-readonly="true" tabindex="-1"><span class="daily-date-lock-tip">固定为顶部所选日期，不可另改</span></label>
          <label class="field">${reqLabel('楼宇/单位名称')}<input class="inp" id="dhBuilding" placeholder="点选或输入楼栋/承租单位（可用拼音）" autocomplete="off"></label>
          <label class="field">${optLabel('备注')}<input class="inp" id="dhNote" placeholder="可点选常用语，也可直接输入"></label>
        </div>
        <label class="field" for="dhProblem" style="margin-top:10px">${reqLabel('问题描述')}</label>
        <textarea id="dhProblem" class="inp" style="height:76px" placeholder="输入当天发现的隐患（可粘贴多行自动拆分）；下方实时提示已有相似或重复的手工隐患"></textarea>
        <div id="dhFormHints"></div>
        <div class="daily-form-actions">
          <button type="button" class="btn primary" id="dhAddBtn">${uiIco('plus')}添加隐患</button>
          <span class="muted">添加即写入隐患台账（日期固定为上方所选日期），无需二次保存</span>
        </div>
      </div>
      <div class="daily-toolbar-row dh-hazard-bar">
        <span class="daily-hazard-list-title">本日隐患（<span id="dhHazardDayLabel">${esc(date)}</span>）</span>
        <span class="spacer"></span>
        <input type="search" class="inp daily-search-inp" id="dhHazardSearch" placeholder="搜索楼宇、问题、整改人、备注" value="${esc(D.hazardSearch || '')}">
        <span class="muted" id="dhHazardCountText"></span>
        <button type="button" class="btn sm" id="dhBulkClose" disabled>批量销号</button>
        <button type="button" class="btn sm danger" id="dhBulkDel" disabled>批量删除</button>
      </div>
      <div id="dhHazardTableWrap">${D.loaded ? '' : '<div class="loading">正在加载隐患…</div>'}</div>
    </div>
  `;

  if (D.draftBuilding) $('#dhBuilding').value = D.draftBuilding;
  if (D.draftProblem) $('#dhProblem').value = D.draftProblem;
  if (D.draftNote) $('#dhNote').value = D.draftNote;

  // 静态事件只绑定一次（后续局部刷新只重绘动态容器，输入框焦点与未提交文字不动）。
  $('#dhMonthSel').onchange = (e) => {
    const m = e.target.value;
    if (!/^\d{4}-\d{2}$/.test(m)) return;
    const t = todayStr();
    const nextDate = m === t.slice(0, 7) ? t : `${m}-01`;
    setDailyDateAndReload(nextDate);
  };
  $('#dhDate').onchange = (e) => {
    const v = e.target.value;
    if (/^\d{4}-\d{2}-\d{2}$/.test(v)) setDailyDateAndReload(v);
  };
  $('#dhPrevDay').onclick = () => setDailyDateAndReload(dailyShiftDate(D.date, -1));
  $('#dhNextDay').onclick = () => setDailyDateAndReload(dailyShiftDate(D.date, 1));
  $('#dhTodayBtn').onclick = () => setDailyDateAndReload(todayStr());
  $('#dhExportBtn').onclick = openDailyExportDialog;
  $('#dhPasteBtn').onclick = pasteDailyPhotos;
  $('#dhPickBtn').onclick = () => $('#dhPhotoFiles').click();
  $('#dhPhotoFiles').onchange = (e) => {
    const files = Array.from(e.target.files || []);
    e.target.value = '';
    if (files.length) uploadDailyPhotoFiles(files);
  };
  $('#dhClearBtn').onclick = clearDailyLocalPhotos;
  $('#dhGoLedgerBtn').onclick = () => go('ledger');

  // 来源胶囊筛选：纯前端即时过滤（数据已是全来源合并），零网络请求。
  document.querySelectorAll('[data-dh-src]').forEach((btn) => {
    btn.onclick = () => {
      const k = btn.dataset.dhSrc;
      if (k === D.source) return;
      D.source = k;
      if (typeof invalidateDailyVideoCovers === 'function') invalidateDailyVideoCovers();
      D.photoRenderLimit = 30;
      dailyRefreshPhotosDom();
    };
  });
  $('#dhPhotoSearch').oninput = (e) => { D.photoSearch = e.target.value; D.photoRenderLimit = 30; dailyRefreshPhotosDom(); };

  $('#dhPhotoGrid').onclick = (e) => {
    const rotBtn = e.target.closest('[data-dh-rot]');
    if (rotBtn) {
      e.stopPropagation();
      rotateDailyPhotoByHash(rotBtn.dataset.dhHash, rotBtn.dataset.dhRot, false);
      return;
    }
    const delBtn = e.target.closest('[data-dh-del]');
    if (delBtn) {
      e.stopPropagation();
      deleteDailyPhotoByHash(delBtn.dataset.dhDel);
      return;
    }
    const vdel = e.target.closest('[data-dv-del]');
    if (vdel) { e.stopPropagation(); deleteDailyVideoByIndex(Number(vdel.dataset.dvDel) || 0); return; }
    const vplay = e.target.closest('[data-dv-play]');
    if (vplay) { e.stopPropagation(); openDailyVideoViewer(Number(vplay.dataset.dvPlay) || 0); return; }
    const wrap = e.target.closest('[data-dh-view]');
    if (wrap) openDailyPhotoViewer(Number(wrap.dataset.dhView) || 0);
  };
  $('#dhDaysStrip').onclick = (e) => {
    const chip = e.target.closest('[data-dh-day]');
    if (chip) setDailyDateAndReload(chip.dataset.dhDay);
  };

  D._dhBuildingCombo = attachCombo($('#dhBuilding'), {
    source: () => ledgerBuildingNames(D.meta),
    strict: true,
    onChange: () => { if (D) D.draftBuilding = $('#dhBuilding').value; dailyRenderFormHints(); },
  });
  ensureNoteLibrary().then(() => {
    if (document.getElementById('dhNote') && S.page === 'daily') {
      attachCombo($('#dhNote'), {
        source: () => NOTE_LIBRARY || [],
        strict: false,
        allowAdd: true,
        emptyText: '没有匹配的常用语，可直接保留当前输入',
      });
    }
  });
  $('#dhBuilding').addEventListener('input', () => { if (D) D.draftBuilding = $('#dhBuilding').value; dailyRenderFormHints(); });
  $('#dhProblem').addEventListener('input', () => { if (D) D.draftProblem = $('#dhProblem').value; dailyRenderFormHints(); });
  $('#dhNote').addEventListener('input', () => { if (D) D.draftNote = $('#dhNote').value; });
  $('#dhAddBtn').onclick = submitDailyHazards;
  $('#dhProblem').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); submitDailyHazards(); }
  });

  $('#dhHazardSearch').oninput = (e) => { D.hazardSearch = e.target.value; dailyRefreshHazardDom(); };
  $('#dhBulkClose').onclick = () => {
    if (!D.selected.size) return;
    openLedgerBulkClose({ ids: Array.from(D.selected), onSaved: reloadDailyKeep });
  };
  $('#dhBulkDel').onclick = () => {
    if (!D.selected.size) return;
    openLedgerDelete(Array.from(D.selected), { rows: D.hazards, onSaved: reloadDailyKeep });
  };
  $('#dhHazardTableWrap').onclick = (e) => {
    const editBtn = e.target.closest('[data-dh-edit]');
    if (editBtn) {
      openLedgerEditor(editBtn.dataset.dhEdit, { rows: D.hazards, meta: D.meta, defaultDate: D.date, lockDate: true, onSaved: reloadDailyKeep });
      return;
    }
    const delBtn = e.target.closest('[data-dh-hdel]');
    if (delBtn) {
      openLedgerDelete([delBtn.dataset.dhHdel], { rows: D.hazards, onSaved: reloadDailyKeep });
    }
  };
  $('#dhHazardTableWrap').onchange = (e) => {
    if (e.target.id === 'dhCheckAll') {
      const rows = dailyHazardsFiltered();
      if (e.target.checked) rows.forEach((r) => D.selected.add(r.id));
      else rows.forEach((r) => D.selected.delete(r.id));
      dailyRefreshHazardDom();
      return;
    }
    const cb = e.target.closest('[data-dh-check]');
    if (cb) {
      const id = cb.dataset.dhCheck;
      if (cb.checked) D.selected.add(id); else D.selected.delete(id);
      dailyRefreshHazardDom();
    }
  };

  setPhotoPasteFallback({ kind: 'daily' }, pasteDailyPhotos, () => S.page === 'daily' && !!document.getElementById('dhProblem'));

  // 已有内存缓存时先立即画出来（回访不白屏），再后台拉取最新数据局部覆盖；首次进入直接拉取（毫秒级）。
  if (D.loaded) {
    dailyRefreshDynamic();
    await reloadDailyKeep();
  } else {
    const okLoaded = await loadDailyData();
    if (S.page !== 'daily' || !document.getElementById('dhPhotoGrid')) return;
    if (okLoaded) dailyRefreshDynamic();
  }
}

/// 可导出月份 = 实测记录月份 + 承租记录月份 + 实际有照片的月份。
/// 不能只看记录文件：只传了照片、还没保存记录的月份也必须能选到。
async function exportMonthsFor(project) {
  const q = `project=${encodeURIComponent(project)}`;
  const [a, b, c] = await Promise.all([
    api(`/api/months?${q}`),
    api(`/api/tenant/months?${q}`),
    api(`/api/photo/months?${q}`),
  ]);
  const set = new Set();
  for (const r of [a, b, c]) {
    if (r.ok && Array.isArray(r.data)) r.data.forEach((m) => set.add(m));
  }
  return Array.from(set)
    .filter((m) => /^\d{4}-(0[1-9]|1[0-2])$/.test(m))
    .sort()
    .reverse();
}

function ledgerHasActiveFilter() {
  if (L.search) return true;
  return Object.keys(L.filters).some((k) => ledgerFilterActive(L.filters[k]));
}

/// 隐患台账导出：保留原来的「当前筛选结果 / 全部台账」选择。
async function doLedgerExport() {
  const filtered = ledgerFilteredRows();
  const total = L.rows.length;
  const active = ledgerHasActiveFilter();
  if (!filtered.length && !total) { toast('台账还是空的，没有可导出的数据', true); return; }
  // 点击后马上给反馈，避免窄窗口下弹框渲染慢半拍被当成「没反应」而重复点击。
  const btn = $('#ledgerExport');
  if (btn) { btn.disabled = true; btn.textContent = '打开导出选项…'; }
  await new Promise((r) => requestAnimationFrame(() => setTimeout(r, 0)));
  if (btn) { btn.disabled = false; btn.textContent = '⬇️ 导出 Excel'; }
  openExportDialog({
    icon: '📊',
    title: '导出隐患台账 Excel',
    exportKind: 'ledger-xlsx',
    summary: '导出 6 列：发现日期、楼宇名称、问题描述、销号日期、整改人、备注。',
    kind: 'xlsx',
    optionsHtml: `<div class="export-scope">
      <label class="scope-item"><input type="radio" name="expScope" value="filtered" ${active ? 'checked' : ''} ${filtered.length ? '' : 'disabled'}>
        <div><b>当前筛选结果</b><span>${filtered.length} 条${active ? '（已应用搜索/筛选）' : '（当前没有筛选，等同全部）'}</span></div></label>
      <label class="scope-item"><input type="radio" name="expScope" value="all" ${active ? '' : 'checked'}>
        <div><b>全部台账</b><span>${total} 条</span></div></label>
    </div>`,
    prepare: () => {
      const scope = (document.querySelector('input[name="expScope"]:checked') || {}).value || 'all';
      const rows = scope === 'filtered' ? filtered : L.rows.slice();
      if (!rows.length) { toast('所选范围没有数据', true); return false; }
      return { ids: rows.map((r) => r.id), scopeLabel: scope === 'filtered' ? '当前筛选' : '全部台账', count: rows.length };
    },
    run: (task, p) => api('/api/ledger/export', { project: S.project, ids: p.ids, task }),
  });
}

function bindLedgerShellEvents(main) {
  const search = main.querySelector('#ledgerSearch');
  if (search) {
    let timer = null;
    // 只重绘表格区域，输入框和输入法状态保持不变——中文拼音不会再被打断。
    search.oninput = () => {
      // A01：先把搜索词同步进 L.search（导出与筛选立即一致），DOM 重绘再做 180ms 防抖且只针对仍在文档中的节点。
      L.search = search.value;
      const scNow = main.querySelector('#ledgerSearchClear');
      if (scNow) scNow.hidden = !L.search;
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (!search.isConnected || S.page !== 'ledger' || !L) return;
        renderLedgerBody();
      }, 180);
    };
    search.onkeydown = (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        clearTimeout(timer);
        L.search = search.value;
        renderLedgerBody();
      }
    };
  }
  const sc = main.querySelector('#ledgerSearchClear');
  if (sc) {
    sc.onclick = () => {
      L.search = '';
      if (search) { search.value = ''; search.focus(); }
      renderLedgerBody();
    };
  }
  const clear = main.querySelector('#ledgerClear');
  if (clear) {
    clear.onclick = () => {
      L.filters = {};
      L.search = '';
      if (search) search.value = '';
      renderLedgerBody();
    };
  }
  const add = main.querySelector('#ledgerAdd');
  if (add) add.onclick = () => openLedgerEditor(null);
  const exp = main.querySelector('#ledgerExport');
  if (exp) exp.onclick = doLedgerExport;
}

/// 表格区域里的事件：每次重绘表格后重新绑定。
function bindLedgerTableEvents(host) {
  if (!host) return;
  const moreBtn = host.querySelector('#ledgerMoreBtn');
  if (moreBtn) {
    moreBtn.onclick = () => {
      L.limit = (L.limit || 100) + 100;
      renderLedgerBody();
    };
  }
  const checkAll = host.querySelector('#ledgerCheckAll');
  if (checkAll) {
    const visible = ledgerFilteredRows().map((r) => r.id);
    checkAll.checked = visible.length > 0 && visible.every((id) => L.selected.has(id));
    checkAll.onchange = () => {
      const ids = ledgerFilteredRows().map((r) => r.id);
      if (checkAll.checked) ids.forEach((id) => L.selected.add(id));
      else ids.forEach((id) => L.selected.delete(id));
      renderLedgerBody();
    };
  }
  host.querySelectorAll('.ledger-row-check').forEach((box) => {
    box.onchange = () => {
      if (box.checked) L.selected.add(box.dataset.id);
      else L.selected.delete(box.dataset.id);
      renderLedgerBody();
    };
  });
  host.querySelectorAll('[data-filter]').forEach((btn) => {
    btn.onclick = (e) => {
      e.stopPropagation();
      wtOpenFilterPop(ledgerWtState(), btn.dataset.filter, btn, renderLedgerBody);
    };
  });
  // 列名本身也可点：漏斗图标太小，用户经常点不中而以为筛选没反应。
  host.querySelectorAll('[data-ledgerfilterth]').forEach((th) => {
    th.style.cursor = 'pointer';
    th.addEventListener('click', (e) => {
      if (e.target.closest('[data-filter]')) return;
      e.stopPropagation();
      const field = th.dataset.ledgerfilterth;
      const btn = th.querySelector('[data-filter]') || th;
      wtOpenFilterPop(ledgerWtState(), field, btn, renderLedgerBody);
    });
  });
  host.onclick = (e) => {
    const viewRow = e.target.closest('[data-viewrow]');
    if (viewRow) { openLedgerViewer(viewRow.dataset.viewrow); return; }
    const editRow = e.target.closest('[data-editrow]');
    if (editRow) { openLedgerEditor(editRow.dataset.editrow); return; }
    const delRow = e.target.closest('[data-delrow]');
    if (delRow) { openLedgerDelete([delRow.dataset.delrow]); return; }
  };
  host.ondblclick = (e) => {
    // 双击行打开只读详情；台账不再支持单元格快速编辑。
    const row = e.target.closest('tr.ledger-row');
    if (row) openLedgerViewer(row.dataset.id);
  };
}

function bindLedgerChipsEvents() {
  const box = document.querySelector('#ledgerChipsHost');
  if (!box) return;
  box.querySelectorAll('[data-clearchip]').forEach((el) => {
    el.onclick = () => {
      const k = el.dataset.clearchip;
      if (k === '__search') {
        L.search = '';
        const inp = $('#ledgerSearch');
        if (inp) inp.value = '';
      } else {
        delete L.filters[k];
      }
      renderLedgerBody();
    };
  });
  const clearAll = box.querySelector('#ledgerClearChips');
  if (clearAll) {
    clearAll.onclick = () => {
      L.filters = {};
      L.search = '';
      const inp = $('#ledgerSearch');
      if (inp) inp.value = '';
      renderLedgerBody();
    };
  }
}

function bindLedgerBulkEvents() {
  const box = document.querySelector('#ledgerBulkHost');
  if (!box) return;
  const close = box.querySelector('#ledgerBulkClose');
  if (close) close.onclick = openLedgerBulkClose;
  const del = box.querySelector('#ledgerBulkDelete');
  if (del) del.onclick = () => openLedgerDelete([...L.selected]);
  const clear = box.querySelector('#ledgerBulkClear');
  if (clear) clear.onclick = () => { L.selected.clear(); renderLedgerBody(); };
}


// ==================== 隐患规则库 ====================
async function renderRules(main, renderSeq) {
  // 每次进入页面都从服务端取一次（两个请求并行发出），保证改完立即看到。
  const [libResp, noteResp] = await Promise.all([
    api('/api/tenant/library'),
    api('/api/note/library'),
  ]);
  if (renderSeq !== _renderSeq) return;
  if (libResp.ok) applyTenantLibrary(libResp.data);
  // 备注快捷常用语库（全局共用）
  const noteLib = (noteResp.ok && Array.isArray(noteResp.data)) ? noteResp.data : [];
  NOTE_LIBRARY = noteLib;
  const noteCount = noteLib.length;
  const phraseCount = TENANT_PROBLEM_LIBRARY.length;
  const ruleCount = TENANT_ADVICE_RULES.length;
  const specificCount = TENANT_ADVICE_RULES.filter((r) => r[3] >= 3).length;
  const generalCount = ruleCount - specificCount;
  const groupLabel = (g) => TENANT_GROUP_LABELS[g] || g;

  // 通用筛选：两个页签各一份状态，与隐患台账同一套（搜索 + 漏斗 + 排序）。
  if (!S.rulesTable) S.rulesTable = { phrase: { search: '', filters: {}, sort: { key: '隐患短语', dir: 'asc' } }, rules: { search: '', filters: {}, sort: { key: '分组', dir: 'asc' } } };
  const phraseSt = S.rulesTable.phrase;
  const rulesSt = S.rulesTable.rules;
  wtLoadState('rulephrase', phraseSt);
  wtLoadState('rulerules', rulesSt);
  phraseSt.fields = [
    { key: '序号', label: '序号' },
    { key: '隐患短语', label: '隐患短语' },
    { key: '默认整改建议', label: '默认整改建议', textOnly: true },
    { key: '可命中规则分组', label: '可命中规则分组' },
  ];
  phraseSt.allRows = TENANT_PROBLEM_LIBRARY;
  phraseSt.defaultSortKey = '隐患短语'; phraseSt.defaultSortDir = 'asc';
  phraseSt.defaultSortHint = '默认按短语名称排序';
  rulesSt.fields = [
    { key: '优先级', label: '优先级' },
    { key: '分组', label: '分组' },
    { key: '匹配表达式', label: '匹配表达式' },
    { key: '生成整改建议', label: '生成整改建议', textOnly: true },
    { key: '短语库命中示例', label: '短语库命中示例' },
  ];
  rulesSt.allRows = TENANT_ADVICE_RULES;
  rulesSt.defaultSortKey = '分组'; rulesSt.defaultSortDir = 'asc';
  rulesSt.defaultSortHint = '默认按分组排序';

  const phraseData = TENANT_PROBLEM_LIBRARY.map(([phrase, advice], i) => {
    const matched = tenantRuleMatches(cleanProblemText(phrase));
    const groups = matched.length
      ? matched.map((h) => `${groupLabel(h.group)}${h.priority >= 3 ? '' : '（通用）'}`).join('、')
      : '—';
    return { 序号: i + 1, '隐患短语': phrase, '默认整改建议': advice, '可命中规则分组': groups };
  });
  const phraseFiltered = wtFilterRows(phraseData.map((r) => ({ ...r, _wtText: `${r['隐患短语']} ${r['默认整改建议']} ${r['可命中规则分组']}` })), phraseSt);

  const ruleData = TENANT_ADVICE_RULES.map(([re, advice, group, priority], i) => {
    const examples = TENANT_PROBLEM_PRESET.filter((p) => re.test(p)).slice(0, 2);
    return {
      序号: i + 1,
      '优先级': priority >= 3 ? '具体' : '通用',
      '分组': groupLabel(group),
      '匹配表达式': re.source,
      '生成整改建议': advice,
      '短语库命中示例': examples.join('、') || '—',
      _pri: priority, _re: re, _group: group,
    };
  });
  const rulesFiltered = wtFilterRows(ruleData.map((r) => ({ ...r, _wtText: `${r['匹配表达式']} ${r['生成整改建议']} ${r['分组']} ${r['优先级']} ${r['短语库命中示例']}` })), rulesSt);

  const phraseRows = phraseFiltered.map((r) => {
    const i = TENANT_PROBLEM_LIBRARY.indexOf(TENANT_PROBLEM_LIBRARY.find(([p]) => p === r['隐患短语']));
    return `<tr data-rule-row>
      <td class="rule-idx">${r['序号']}</td>
      <td class="rule-phrase"><b>${esc(r['隐患短语'])}</b><div class="muted">词库直配</div></td>
      <td>${esc(r['默认整改建议'])}</td>
      <td class="rule-groups">${esc(r['可命中规则分组'])}</td>
      <td class="rule-actions">
        <button type="button" class="btn sm" data-rule-edit="${i}">编辑</button>
        <button type="button" class="btn sm danger" data-rule-del="${i}">删除</button>
      </td>
    </tr>`;
  }).join('');

  const ruleRows = rulesFiltered.map((r) => {
    const priLabel = r._pri >= 3 ? '具体' : '通用';
    const priClass = r._pri >= 3 ? 'pill-warn' : 'pill-muted';
    return `<tr data-rule-row>
      <td class="rule-idx">${r['序号']}</td>
      <td><span class="pill ${priClass}">${priLabel}</span></td>
      <td>${esc(r['分组'])}<div class="muted">${esc(r._group)}</div></td>
      <td><code class="rule-pattern">${esc(r['匹配表达式'])}</code></td>
      <td>${esc(r['生成整改建议'])}</td>
      <td class="rule-groups">${esc(r['短语库命中示例'])}</td>
    </tr>`;
  }).join('');

  main.innerHTML = `<div class="page-head sticky-head" title="维护高频短语、匹配规则与备注常用语，保存后立即用于预填与 Word 导出。">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('book')} 规则库管理</h1>
        <span class="page-bar-summary">短语 ${phraseCount} · 规则 ${ruleCount} · 备注 ${noteCount}</span>
      </div>
      <div class="page-actions">
        <button type="button" class="btn" id="ruleReset">恢复内置词库</button>
        <button type="button" class="btn primary" id="ruleAdd">＋ 新增短语</button>
        <button type="button" class="btn primary" id="noteAdd" style="display:none">＋ 新增备注常用语</button>
      </div>
    </div>

    ${statsBarHtml([
      { k: '高频隐患短语', v: phraseCount },
      { k: '匹配规则', v: ruleCount },
      { k: '备注常用语', v: noteCount, cls: 'is-ok' },
      { k: '通用规则', v: generalCount },
    ])}

    <details class="rule-guide">
      <summary>词库怎么生效？查看匹配顺序与编辑说明</summary>
      <div class="rule-guide-body">
        <b>匹配顺序：</b>① 整条问题先查“高频隐患短语库”，命中则直接使用词库默认建议；② 未命中时按“、，。；”逐句匹配规则；
        ③ 同一句有具体规则时不再补同类通用规则；④ 整户建议按文本去重；⑤ 全部未命中才使用通用兜底。
        “上月检查”之所以能匹配“未整改”，是因为具体规则里包含“未整改”，不要求出现“上月”两个字。
        <br><b>编辑说明：</b>「高频短语」页签支持新增、修改、删除短语及其默认建议，保存后立即用于工作台预填和 Word 导出。
        「备注常用语」页签维护隐患台账「备注」字段的快捷候选（全局共用，新增/编辑隐患时点开备注框即可搜索选择）。
      </div>
    </details>

    <div class="rule-tabs">
      <button type="button" class="rule-tab active" data-rule-tab="phrase">高频短语 <b>${phraseCount}</b></button>
      <button type="button" class="rule-tab" data-rule-tab="rules">匹配规则 <b>${ruleCount}</b></button>
      <button type="button" class="rule-tab" data-rule-tab="notes">备注常用语 <b>${noteCount}</b></button>
    </div>

    <div data-rule-panel="phrase">
      ${wtToolbarHtml(phraseSt, phraseFiltered.length, phraseCount, '搜索短语、建议、分组…（可用首字母）', 'rulephrase')}
      <div class="table-wrap">
        <table class="tbl rule-table rule-table-phrase">
          <colgroup><col style="width:56px"><col style="width:27%"><col><col style="width:20%"><col style="width:140px"></colgroup>
          <thead><tr>
            <th>#</th>
            ${wtHeadCells(phraseSt, [
              { key: '隐患短语', label: '隐患短语' },
              { key: '默认整改建议', label: '默认整改建议' },
              { key: '可命中规则分组', label: '可命中规则分组' },
              { label: '操作' },
            ])}
          </tr></thead>
          <tbody>${phraseRows || `<tr><td colspan="5" class="ledger-empty rule-empty">没有符合当前筛选条件的短语。可点上方「清除全部筛选」后再看。</td></tr>`}</tbody>
        </table>
      </div>
    </div>

    <div data-rule-panel="rules" hidden>
      ${wtToolbarHtml(rulesSt, rulesFiltered.length, ruleCount, '搜索规则、建议、分组…（可用首字母）', 'rulerules')}
      <div class="table-wrap">
        <table class="tbl rule-table rule-table-rule">
          <colgroup><col style="width:56px"><col style="width:76px"><col style="width:140px"><col style="width:24%"><col><col style="width:18%"></colgroup>
          <thead><tr>
            <th>#</th>
            ${wtHeadCells(rulesSt, [
              { key: '优先级', label: '优先级' },
              { key: '分组', label: '分组' },
              { key: '匹配表达式', label: '匹配表达式' },
              { key: '生成整改建议', label: '生成整改建议' },
              { key: '短语库命中示例', label: '短语库命中示例' },
            ])}
          </tr></thead>
          <tbody>${ruleRows || `<tr><td colspan="6" class="ledger-empty rule-empty">没有符合当前筛选条件的规则。可点上方「清除全部筛选」后再看。</td></tr>`}</tbody>
        </table>
      </div>
    </div>

    <div data-rule-panel="notes" hidden>
      <div class="table-wrap">
        <table class="tbl rule-table">
          <colgroup><col style="width:56px"><col><col style="width:140px"></colgroup>
          <thead><tr><th>#</th><th>备注常用语</th><th>操作</th></tr></thead>
          <tbody>${noteLib.length
            ? noteLib.map((n, i) => `<tr>
                <td class="rule-idx">${i + 1}</td>
                <td><b>${esc(n)}</b></td>
                <td class="rule-actions">
                  <button type="button" class="btn sm" data-note-edit="${i}">编辑</button>
                  <button type="button" class="btn sm danger" data-note-del="${i}">删除</button>
                </td></tr>`).join('')
            : `<tr><td colspan="3" class="rule-empty muted">还没有备注常用语，点右上角「＋ 新增备注常用语」添加。</td></tr>`}
          </tbody>
        </table>
      </div>
    </div>`;

  // 通用筛选交互（两个页签各自绑定；页签隐藏时元素仍存在，事件不会冲突）
  wtBind(main, phraseSt, 'rulephrase', () => renderRules(main));
  wtBind(main, rulesSt, 'rulerules', () => renderRules(main));
  const tabs = Array.from(document.querySelectorAll('[data-rule-tab]'));
  const panels = Array.from(document.querySelectorAll('[data-rule-panel]'));
  const tabActionBtns = () => {
    const tabName = (document.querySelector('[data-rule-tab].active') || {}).dataset?.ruleTab;
    const isNotes = tabName === 'notes';
    const addBtn = $('#ruleAdd');
    const noteAddBtn = $('#noteAdd');
    const resetBtn = $('#ruleReset');
    if (addBtn) addBtn.style.display = isNotes ? 'none' : '';
    if (resetBtn) resetBtn.style.display = isNotes ? 'none' : '';
    if (noteAddBtn) noteAddBtn.style.display = isNotes ? '' : 'none';
  };
  const switchTab = (name) => {
    S.rulesTab = name;
    tabs.forEach((tab) => tab.classList.toggle('active', tab.dataset.ruleTab === name));
    panels.forEach((panel) => { panel.hidden = panel.dataset.rulePanel !== name; });
    tabActionBtns();
  };
  tabs.forEach((tab) => { tab.onclick = () => switchTab(tab.dataset.ruleTab); });
  const persistLibrary = async (next, okText) => {
    let r;
    try { r = await api('/api/tenant/library/save', { rules: next }); }
    catch (e) {
      toast('保存失败：' + ((e && e.message) || e || '未知错误'), true);
      return false;
    }
    if (!r || !r.ok) {
      toast('保存失败：' + ((r && r.error) || '未知错误'), true);
      return false;
    }
    applyTenantLibrary(r.data);
    closeModal();
    toast(okText || '已保存');
    await renderRules(main);
    return true;
  };

  const openRuleEditor = (index) => {
    const isNew = index < 0;
    const pair = isNew ? ['', ''] : (TENANT_PROBLEM_LIBRARY[index] || ['', '']);
    showModal(`<h3>${isNew ? '＋ 新增隐患短语' : '✏️ 编辑隐患短语'}</h3>
      <label class="field">${reqLabel('隐患短语')}</label>
      <input class="inp" id="rulePhrase" maxlength="120" value="${esc(pair[0])}" placeholder="例如：灭火器过期或压力不足">
      <label class="field" style="margin-top:12px">${reqLabel('默认整改建议')}</label>
      <textarea class="inp" id="ruleAdvice" maxlength="1000" style="height:150px" placeholder="填写点到问题后的默认整改建议">${esc(pair[1])}</textarea>
      <div class="muted" style="margin-top:8px">保存后，工作台生成整改建议和 Word 导出会自动使用这条短语。</div>
      <div class="toolbar"><div class="spacer"></div>
        <button type="button" class="btn" id="ruleCancel">取消</button>
        <button type="button" class="btn primary" id="ruleSave">保存</button>
      </div>`);
    $('#ruleCancel').onclick = closeModal;
    $('#ruleSave').onclick = async () => {
      // 走统一必填校验：空值加红框 + 聚焦 + 红字提示，和项目其它表单一致。
      if (!validateRequired([
        { el: '#rulePhrase', label: '隐患短语' },
        { el: '#ruleAdvice', label: '默认整改建议' },
      ])) return;
      const phrase = $('#rulePhrase').value.trim();
      const advice = $('#ruleAdvice').value.trim();
      const next = TENANT_PROBLEM_LIBRARY.map((x) => x.slice());
      const dup = next.findIndex((x, i) => x[0] === phrase && i !== index);
      if (dup >= 0) {
        toast('该短语已存在，请直接编辑原条目', true);
        return;
      }
      if (isNew) next.push([phrase, advice]);
      else next[index] = [phrase, advice];
      const btn = $('#ruleSave');
      btn.disabled = true;
      btn.textContent = '保存中…';
      try {
        const ok = await persistLibrary(next, isNew ? '短语已新增' : '短语已更新');
        if (!ok) { btn.disabled = false; btn.textContent = '保存'; }
      } catch (e) {
        btn.disabled = false;
        btn.textContent = '保存';
        toast('保存失败：' + ((e && e.message) || e || '未知错误'), true);
      }
    };
  };

  document.querySelectorAll('[data-rule-edit]').forEach((btn) => {
    btn.onclick = () => openRuleEditor(Number(btn.dataset.ruleEdit));
  });
  document.querySelectorAll('[data-rule-del]').forEach((btn) => {
    btn.onclick = async () => {
      const idx = Number(btn.dataset.ruleDel);
      const pair = TENANT_PROBLEM_LIBRARY[idx];
      if (!pair || !(await askConfirm(`删除短语「${pair[0]}」？删除后工作台不再自动预填这条建议。`, { okText: '删除', danger: true }))) return;
      const next = TENANT_PROBLEM_LIBRARY.filter((_, i) => i !== idx);
      await persistLibrary(next, '短语已删除');
    };
  });
  $('#ruleAdd').onclick = () => openRuleEditor(-1);
  $('#ruleReset').onclick = async () => {
    if (!(await askConfirm('恢复为系统内置词库？你新增或修改的短语会被覆盖。', { okText: '恢复', danger: true }))) return;
    await persistLibrary(TENANT_BUILTIN_LIBRARY.map((x) => x.slice()), '已恢复内置词库');
  };

  // ===== 备注常用语库：新增/编辑/删除（全局共用） =====
  const persistNotes = async (next, okText) => {
    let r;
    try { r = await api('/api/note/library/save', { notes: next }); }
    catch (e) { toast('保存失败：' + ((e && e.message) || e || '未知错误'), true); return false; }
    if (!r || !r.ok) { toast('保存失败：' + ((r && r.error) || '未知错误'), true); return false; }
    NOTE_LIBRARY = Array.isArray(r.data) ? r.data : next;
    closeModal();
    toast(okText || '已保存');
    await renderRules(main);
    return true;
  };
  const openNoteEditor = (index) => {
    const isNew = index < 0;
    const cur = isNew ? '' : (noteLib[index] || '');
    showModal(`<h3>${isNew ? '＋ 新增备注常用语' : '✏️ 编辑备注常用语'}</h3>
      <label class="field">${reqLabel('常用语')}<input class="inp" id="noteText" maxlength="120" value="${esc(cur)}" placeholder="例如：施工方质保"></label>
      <div class="muted" style="margin-top:8px">保存后，新增/编辑隐患时在备注框聚焦即可搜索选择。</div>
      <div class="toolbar"><div class="spacer"></div>
        <button type="button" class="btn" id="noteCancel">取消</button>
        <button type="button" class="btn primary" id="noteSave">保存</button>
      </div>`);
    $('#noteCancel').onclick = closeModal;
    $('#noteSave').onclick = async () => {
      if (!validateRequired([{ el: $('#noteText'), label: '常用语' }])) return;
      const text = $('#noteText').value.trim();
      const next = noteLib.slice();
      const dup = next.findIndex((x, i) => x === text && i !== index);
      if (dup >= 0) { toast('该常用语已存在，请直接编辑原条目', true); return; }
      if (isNew) next.push(text); else next[index] = text;
      const btn = $('#noteSave'); btn.disabled = true; btn.textContent = '保存中…';
      try {
        const ok = await persistNotes(next, isNew ? '备注常用语已新增' : '备注常用语已更新');
        if (!ok) { btn.disabled = false; btn.textContent = '保存'; }
      } catch (e) {
        btn.disabled = false;
        btn.textContent = '保存';
        toast('保存失败：' + ((e && e.message) || e || '未知错误'), true);
      }
    };
  };
  document.querySelectorAll('[data-note-edit]').forEach((btn) => {
    btn.onclick = () => openNoteEditor(Number(btn.dataset.noteEdit));
  });
  document.querySelectorAll('[data-note-del]').forEach((btn) => {
    btn.onclick = async () => {
      const idx = Number(btn.dataset.noteDel);
      const item = noteLib[idx];
      if (!(await askConfirm(`删除备注常用语「${item}」？`, { okText: '删除', danger: true }))) return;
      await persistNotes(noteLib.filter((_, i) => i !== idx), '备注常用语已删除');
    };
  });
  $('#noteAdd').onclick = () => openNoteEditor(-1);

  const initialTab = new URLSearchParams(location.search).get('tab');
  // 保存/删除后 renderRules 会整页重绘；记住当前页签，别把用户踢回「高频短语」。
  // 'project' 是旧版页签名，规则库只有三个页签；放行会切出全隐藏的空白页。
  const prefer = ['phrase', 'rules', 'notes'].includes(initialTab)
    ? initialTab
    : (S.rulesTab || 'phrase');
  switchTab(prefer);
}

async function renderBaseinfo(main, renderSeq) {
  _baseinfoSavedSnapshot = null;
  if (!S.projects.length) {
    main.innerHTML = `
      <h1 class="page-title">🗂️ 基础信息管理</h1>
      <div class="card">
        <label class="field">新建项目</label>
        <div class="card-row">
          <input type="text" id="newProjName" placeholder="例如：某某学院消防维保" class="grow" maxlength="80">
          <button class="btn primary" id="createProj">➕ 创建项目</button>
        </div>
      </div>`;
    $('#createProj').onclick = async () => {
        const btn = document.getElementById('createProj');
        if (!btn || btn.disabled) return;
        btn.disabled = true;
        try {
        const name = $('#newProjName').value.trim();
        if (!name) return toast('请输入项目名称', true);
        const r = await api('/api/project/create', { name });
        if (r.ok) {
          // /api/project/create 返回新项目 UUID，而 S.project 统一存「项目名称」；赋 UUID 会被 reloadProjects 回退到旧项目。
          S.project = name;
          S.tenantMonth = '';
          S.tenantDate = '';
          T = null;
          await reloadProjects();
          toast('已创建');
          render();
        } else toast(r.error, true);
        } finally {
            btn.disabled = false;
        }
    };
    return;
  }
  if (!S.project || !S.projects.includes(S.project)) S.project = S.projects[0];
  const projPromise = api(`/api/project?name=${encodeURIComponent(S.project)}`);
  const tbasePromise = api(`/api/tenant/base?project=${encodeURIComponent(S.project)}`);
  const projResp = await projPromise;
  if (renderSeq !== _renderSeq) return;
  if (!projResp.ok) {
    showLoadError(main, '🗂️ 基础信息管理', '读取项目失败', projResp);
    return;
  }
  const proj = projResp.data || {};
  const buildings = proj['楼栋'] || [];
  // 整改人名单：优先用「人员库」；老项目从「维保人员」文本里拆出来。
  // 统一过滤历史数据里的「/」等占位符，别让它显示成一个假整改人。
  let staffLib = cleanStaffNames(
    Array.isArray(proj['人员库']) && proj['人员库'].length
      ? proj['人员库']
      : parseStaffText(proj['维保人员'])
  );

  const tbaseResp = await tbasePromise;
  if (renderSeq !== _renderSeq) return;
  if (!tbaseResp.ok) {
    showLoadError(main, '🗂️ 基础信息管理', '读取承租单位基础数据失败', tbaseResp);
    return;
  }
  const tbase = tbaseResp.data || {};
  const tenants = Array.isArray(tbase['承租单位']) ? tbase['承租单位'] : [];

  main.innerHTML = `
    <div class="page-head sticky-head" title="维护项目和楼栋的系统清单，录一次，每月实测直接复用。">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('building')} 基础信息管理</h1>
        <span class="page-bar-summary">当前项目：${esc(S.project || '未选择')}</span>
      </div>
    </div>

    <div class="card">
      <div class="grid2">
        <div>
          <label class="field">新建项目</label>
          <div class="card-row">
            <input type="text" id="newProjName" placeholder="新项目名称" class="grow" maxlength="80">
            <button class="btn" id="createProj">${uiIco('plus')}创建</button>
          </div>
        </div>
        <div>
          <label class="field">重命名当前项目</label>
          <div class="card-row">
            <input type="text" id="renameName" placeholder="${esc(S.project)}" class="grow" maxlength="80">
            <button class="btn" id="renameProj">${uiIco('doc')}重命名</button>
          </div>
        </div>
      </div>
    </div>

    <h2 class="section">项目信息 <span class="section-sub">${esc(S.project)}</span></h2>
    <div class="card">
      <div class="grid2">
        <div><label class="field">项目名称<input class="inp" type="text" id="pName" value="${esc(proj['项目名称'] || '')}" maxlength="80"></label></div>
        <div><label class="field">维保单位<input class="inp" type="text" id="pComp" value="${esc(proj['维保单位'] || '')}"></label></div>
        <div><label class="field">维保人员<input class="inp" type="text" id="pStaff" value="${esc(proj['维保人员'] || '')}"></label></div>
        <div><label class="field">项目负责人<input class="inp" type="text" id="pLeader" value="${esc(proj['技术负责人'] || '')}"></label></div>
      </div>
      <div style="margin-top:14px">
        <label class="field">整改人名单 <span class="muted">（台账里点选，最多两人）</span></label>
        <div class="tag-list" id="staffLibList"></div>
        <div class="card-row" style="margin-top:8px">
          <input type="text" id="staffLibAdd" class="grow" placeholder="输入姓名，如：张帅旗" maxlength="40">
          <button class="btn" id="staffLibAddBtn">➕ 加入名单</button>
        </div>
      </div>
      <div class="toolbar">
        <button class="btn primary" id="saveCover">${uiIco('save')}保存封面信息</button>
        <button class="btn danger" id="deleteProj">${uiIco('trash')}删除当前项目</button>
        <span class="muted">删除只是在本机标记为已删除并从列表隐藏（不会搬走或复制文件），记录和照片仍留在原数据目录，可在回收站恢复；回收站里的「永久删除」才会清除照片文件</span>
      </div>
    </div>

    <h2 class="section">承租单位月检查基础数据 <span class="section-sub" id="tenantBaseCount"></span></h2>
    <div class="card">
      <div class="card-title">🏬 承租单位</div>
      <div class="muted" style="margin:4px 0 10px">只需要单位名称，检查时逐户勾选；不用填地址、联系人等。</div>
      <div class="card-row">
        <input type="text" id="tAddUnit" placeholder="例如：1号商铺、食堂" class="grow" maxlength="80">
        <button class="btn primary" id="tAddUnitBtn">➕ 添加</button>
      </div>
      <div class="unit-list-wrap" style="margin-top:10px" id="tUnitList"></div>
    </div>

    <h2 class="section">楼栋与系统配置 <span class="section-sub">${buildings.length} 栋</span></h2>
    ${buildings.length ? '' : '<div class="alert info">该项目还没有楼栋，请在下方添加。</div>'}

    <div class="card">
      <div class="card-row">
        <div>
          <div class="card-title" style="margin:0">🧩 楼栋系统清单</div>
          <div class="muted" style="margin:4px 0 0">默认收起。需要修改某栋楼的系统时，点右侧“编辑”展开。</div>
        </div>
        <div class="spacer"></div>
        <button class="btn sm" id="editBldCfg" aria-expanded="${S._bldEditing ? 'true' : 'false'}">${S._bldEditing ? '▾ 收起编辑' : '✏️ 编辑'}</button>
      </div>
      <div id="bldEditWrap" ${S._bldEditing ? '' : 'hidden'}>
        <div class="toolbar" style="margin-top:10px">
          <label class="field" style="margin:0">选择要编辑的楼栋</label>
          <select class="inp" id="bldSel2" style="max-width:300px">
            ${buildings.map(b => `<option value="${esc(b['名称'])}" ${b['名称'] === (S._bldSel || buildings[0]['名称']) ? 'selected' : ''}>${esc(b['名称'])}（${(b['系统'] || []).length} 个系统）</option>`).join('')}
          </select>
          <div class="spacer"></div>
          <button class="btn sm danger" id="delBld2">🗑️ 删除该楼栋</button>
        </div>
        <div id="bldConfig2"></div>
      </div>
    </div>

    <div class="card">
      <label class="field">新增楼栋名称</label>
      <div class="card-row">
        <input type="text" id="newBldName" placeholder="例如：1#公寓、图书馆" class="grow">
        <button class="btn primary" id="addBld">➕ 添加楼栋</button>
      </div>
    </div>
  `;

  // 承租单位基础数据：只局部刷新列表，不再整页 render()
  // 整页重绘会把滚动条拉回顶部，也会丢掉封面上尚未保存的输入。
  const tenantBaseState = {
    units: tenants.slice(),
  };
  const renderTenantBaseLists = () => {
    const unitBox = $('#tUnitList');
    if (unitBox) {
      unitBox.innerHTML = tenantBaseState.units.length
        ? `<div class="unit-grid">${tenantBaseState.units.map((u, i) => `<span class="tag tag-unit"><span class="unit-idx">${String(i + 1).padStart(2, '0')}</span><b class="unit-name">${esc(u)}</b><span class="unit-ops"><button type="button" class="tag-btn" data-moveunit="${i}" data-dir="-1" title="上移" ${i === 0 ? 'disabled' : ''}>↑ 上移</button><button type="button" class="tag-btn" data-moveunit="${i}" data-dir="1" title="下移" ${i === tenantBaseState.units.length - 1 ? 'disabled' : ''}>↓ 下移</button><button type="button" class="tag-btn" data-renameunit="${i}" title="编辑名称">编辑</button><button type="button" class="tag-btn danger" data-delunit="${i}" title="删除">删除</button></span></span>`).join('')}</div>`
        : '<span class="muted">还没有承租单位，先在上面添加。</span>';
    }
    const count = $('#tenantBaseCount');
    if (count) count.textContent = `${tenantBaseState.units.length} 家`;
  };
  let tenantBaseSaving = false;
  const setTenantBaseBusy = (busy) => {
    const btn = $('#tAddUnitBtn');
    if (btn) btn.disabled = busy;
  };
  const saveTenantBase = async (next, okMsg) => {
    if (tenantBaseSaving) {
      toast('正在保存，请稍候…');
      return false;
    }
    tenantBaseSaving = true;
    setTenantBaseBusy(true);
    try {
      const res = await api('/api/tenant/base/save', { project: S.project, data: next });
      if (!res.ok) { toast(res.error || '保存失败', true); return false; }
      // 以服务端清洗后的结果为准：自动去重、去首尾空格
      const data = res.data || next;
      tenantBaseState.units = Array.isArray(data['承租单位']) ? data['承租单位'] : [];
      renderTenantBaseLists();
      if (okMsg) toast(okMsg);
      return true;
    } finally {
      tenantBaseSaving = false;
      setTenantBaseBusy(false);
    }
  };
  const addUnit = async () => {
    const name = ($('#tAddUnit').value || '').trim();
    if (!name) return toast('请输入承租单位名称', true);
    if (tenantBaseState.units.includes(name)) return toast('该承租单位已存在', true);
    const ok = await saveTenantBase({
      '承租单位': [...tenantBaseState.units, name],
    }, `已添加「${name}」`);
    if (ok) {
      // 保存期间用户可能已经开始输入下一个单位，别把新输入清掉
      if ($('#tAddUnit').value.trim() === name) $('#tAddUnit').value = '';
      $('#tAddUnit').focus();
    }
  };
  const deleteUnit = async (i) => {
    const name = tenantBaseState.units[i];
    if (name == null) return;
    if (!(await askConfirm(`确定删除承租单位「${name}」？已有的检查记录和照片会保留；如需彻底删除，请在承租单位月检查页“清理本月记录”。`, { okText: '删除', danger: true }))) return;
    await saveTenantBase({
      '承租单位': tenantBaseState.units.filter((_, k) => k !== i),
    }, '已删除承租单位');
  };
  const renameUnit = async (i) => {
    const old = tenantBaseState.units[i];
    if (old == null) return;
    const input = await askPrompt(`重命名承租单位「${old}」（历史检查记录和照片会一起迁移）`, old, { title: '重命名承租单位' });
    if (input == null) return;
    const name = String(input).trim();
    if (!name || name === old) return;
    if (tenantBaseState.units.some((u, k) => k !== i && u === name)) {
      toast('该承租单位已存在', true);
      return;
    }
    const r = await api('/api/tenant/rename', { project: S.project, old, new: name });
    if (!r.ok) { toast(r.error || '重命名失败', true); return; }
    tenantBaseState.units[i] = r.data || name;
    renderTenantBaseLists();
    toast('已重命名，历史记录和照片已迁移');
  };
  $('#tAddUnitBtn').onclick = addUnit;
  $('#tAddUnit').onkeydown = (e) => { if (e.key === 'Enter' && !e.isComposing) { e.preventDefault(); addUnit(); } };
  $('#tUnitList').onclick = (e) => {
    const mv = e.target.closest('[data-moveunit]');
    if (mv) {
      if (tenantBaseSaving) return;
      const i = +mv.dataset.moveunit;
      const dir = +mv.dataset.dir;
      const j = i + dir;
      if (j < 0 || j >= tenantBaseState.units.length) return;
      const next = tenantBaseState.units.slice();
      [next[i], next[j]] = [next[j], next[i]];
      saveTenantBase({
        '承租单位': next,
      }, dir < 0 ? '已上移' : '已下移');
      return;
    }
    const rn = e.target.closest('[data-renameunit]');
    if (rn) { renameUnit(+rn.dataset.renameunit); return; }
    const btn = e.target.closest('[data-delunit]');
    if (btn) deleteUnit(+btn.dataset.delunit);
  };
  renderTenantBaseLists();

  // 保存封面
  const renderStaffLib = () => {
    const box = $('#staffLibList');
    if (!box) return;
    box.innerHTML = (staffLib.length
      ? staffLib.map((n, i) => `<span class="tag">${esc(n)} <button type="button" data-stafflib="${i}" title="移出名单">×</button></span>`).join('')
      : '<span class="muted">还没有名单；台账里仍可临时输入姓名。</span>')
      + '<div class="muted" style="margin-top:6px">增删名单后请点「保存封面信息」才会写盘。</div>';
    box.querySelectorAll('[data-stafflib]').forEach((el) => {
      el.onclick = () => { staffLib.splice(+el.dataset.stafflib, 1); renderStaffLib(); };
    });
  };
  renderStaffLib();
  _baseinfoSavedSnapshot = baseinfoSnapshotValue();
  $('#staffLibAddBtn').onclick = () => {
    const v = ($('#staffLibAdd').value || '').trim();
    if (!v) return;
    if (!staffLib.includes(v)) staffLib.push(v);
    $('#staffLibAdd').value = '';
    renderStaffLib();
  };
  $('#staffLibAdd').onkeydown = (e) => {
    if (e.key === 'Enter') { e.preventDefault(); $('#staffLibAddBtn').click(); }
  };
  $('#saveCover').onclick = async () => {
    const data = {
      ...proj,
      '项目名称': $('#pName').value.trim(),
      '维保单位': $('#pComp').value.trim(),
      '维保人员': $('#pStaff').value.trim(),
      '技术负责人': $('#pLeader').value.trim(),
      '人员库': staffLib,
    };
    const ok = await saveWithStatus($('#saveCover'), '/api/project/save',
      { project: S.project, name: S.project, data },
      { okText: '封面信息已保存', failText: '保存封面信息失败' });
    if (ok) _baseinfoSavedSnapshot = baseinfoSnapshotValue();
  };

  // 删除项目（移入回收站）
  $('#deleteProj').onclick = async () => {
    const name = S.project;
    if (!(await askConfirm(`确定删除项目「${name}」？删除只是给项目加上已删除标记并从列表隐藏（文件仍保留在原数据目录，不会搬到别的文件夹），之后可以在回收站里恢复。`, { okText: '继续', danger: true }))) return;
    const typed = await askPrompt(`请输入项目名称「${name}」以确认删除`, '', { title: '确认删除项目' });
    if (typed !== name) return toast('名称不匹配，已取消', true);
    const r = await api('/api/project/delete', { name });
    if (!r.ok) { toast(r.error || '删除失败', true); return; }
    S.project = '';
    S.tenantMonth = '';
    S.tenantDate = '';
    S.records = {};
    S.editing = null;
    S._bldSel = null;
    S._bldEditing = false;
    T = null;
    await reloadProjects();
    toast(r.data || '项目已删除');
    render();
  };

  // 创建/重命名
  $('#createProj').onclick = async () => {
      const btn = document.getElementById('createProj');
      if (!btn || btn.disabled) return;
      btn.disabled = true;
      try {
      const name = $('#newProjName').value.trim();
      if (!name) return toast('请输入项目名称', true);
      const r = await api('/api/project/create', { name });
      if (r.ok) {
        // /api/project/create 返回新项目 UUID，而 S.project 统一存「项目名称」；赋 UUID 会被 reloadProjects 回退到旧项目。
        S.project = name;
        S.tenantMonth = '';
        S.tenantDate = '';
        T = null;
        await reloadProjects();
        toast('已创建');
        render();
      } else toast(r.error, true);
      } finally {
          btn.disabled = false;
      }
  };
  $('#renameProj').onclick = async () => {
      const btn = document.getElementById('renameProj');
      if (!btn || btn.disabled) return;
      btn.disabled = true;
      try {
      const name = $('#renameName').value.trim();
      if (!name) return toast('请输入新名称', true);
      const r = await api('/api/project/rename', { old: S.project, new: name });
      if (r.ok) {
        S.project = r.data;
        await reloadProjects();
        toast('已重命名');
        render();
      } else toast(r.error, true);
      } finally {
          btn.disabled = false;
      }
  };

  // 楼栋配置：默认收起不渲染（24 栋全展开时页面很长），点“编辑”时才加载当前楼栋。
  if (buildings.length) {
    const bname = S._bldSel && buildings.some(b => b['名称'] === S._bldSel) ? S._bldSel : buildings[0]['名称'];
    S._bldSel = bname;
    const editBtn = $('#editBldCfg');
    const editWrap = $('#bldEditWrap');
    const sel = $('#bldSel2');
    if (sel) sel.value = bname;
    if (editBtn && editWrap) {
      editBtn.onclick = async () => {
        const open = editWrap.hidden;
        editWrap.hidden = !open;
        S._bldEditing = open;
        editBtn.setAttribute('aria-expanded', String(open));
        editBtn.textContent = open ? '▾ 收起编辑' : '✏️ 编辑';
        if (open && !editWrap.dataset.loaded) {
          await renderBldConfig(bname, buildings, proj, '#bldConfig2');
          editWrap.dataset.loaded = '1';
        }
      };
    }
    if (sel) {
      sel.onchange = async (e) => {
        S._bldSel = e.target.value;
        if (editWrap && !editWrap.hidden) {
          editWrap.dataset.loaded = '1';
          await renderBldConfig(S._bldSel, buildings, proj, '#bldConfig2');
        }
      };
    }
    const delBtn = $('#delBld2');
    if (delBtn) delBtn.onclick = async () => {
      const name = S._bldSel || bname;
      if (!(await askConfirm(`确定删除楼栋「${name}」？（记录和照片会保留）`, { okText: '删除', danger: true }))) return;
      const data = { ...proj, '楼栋': buildings.filter(b => b['名称'] !== name) };
      const r = await api('/api/project/save', { project: S.project, name: S.project, data });
      if (r.ok) { toast('已删除'); S._bldEditing = false; render(); } else toast(r.error, true);
    };
  }

  // 新增楼栋
  $('#addBld').onclick = async () => {
      const btn = document.getElementById('addBld');
      if (!btn || btn.disabled) return;
      btn.disabled = true;
      try {
      const name = $('#newBldName').value.trim();
      if (!name) return toast('请输入楼栋名称', true);
      if (buildings.some(b => b['名称'] === name)) return toast('楼栋已存在', true);
      const data = { ...proj, '楼栋': [...buildings, { '名称': name, '系统': [] }] };
      const r = await api('/api/project/save', { project: S.project, name: S.project, data });
      if (r.ok) { toast('已添加'); render(); } else toast(r.error, true);
      } finally {
          btn.disabled = false;
      }
  };

  // 备份、恢复、日志、回收站统一在「备份与恢复」页，
  // 这里不再重复一套入口（同一件事只保留一处）。
}

// 备份接口需要登录鉴权（备份包里是全部客户照片和台账），
// 不能用 a.href 直接跳转——那样带不上 X-Session 头，会被 401 拦掉。
// 改成 fetch 拿 blob 再触发下载，顺便能显示进度与失败原因。
/// 备份与恢复页的照片包导出（从导出中心迁回此处）。
function openPhotoExportDialog(month, kind) {
  const kindText = kind === 'all' ? '全部照片' : kind === 'fire' ? '实测记录照片' : kind === 'daily' ? '每日巡检照片（本页上传）' : '租赁单位检查照片';
  openExportDialog({
    icon: '📷',
    title: '导出照片包',
    exportKind: 'photos',
    summary: `项目：${esc(S.project || '')} · 月份：${esc(month)} · 类型：${esc(kindText)}`,
    kind: 'zip',
    optionsHtml: '<div class="alert info">按「月份 → 照片类型 → 楼栋或承租单位（每日巡检按日期）」分目录打包；同名文件自动加序号。</div>',
    prepare: () => ({ month, kind }),
    run: (task, p) => api('/api/export/photos', { project: S.project, month: p.month, kind: p.kind, task }),
  });
}

async function doBackup(btn) {
  if (!btn) return;
  const d = new Date();
  const pad = (n) => String(n).padStart(2, '0');
  const defaultName = `联齐消防工作台_数据备份_${d.getFullYear()}${pad(d.getMonth() + 1)}${pad(d.getDate())}_${pad(d.getHours())}${pad(d.getMinutes())}.zip`;
  const cfg = {
    icon: '💾',
    title: '生成数据备份',
    exportKind: 'backup',
    summary: '把项目、记录、台账和照片打成 zip（跳过缩略图缓存），保存到你选的文件夹。',
    kind: 'download',
    optionsHtml: '<div class="alert info">备份包含全部客户数据，请妥善保管；文件可随时在「备份与恢复」页恢复。<br>点「开始生成」后会先让你选保存文件夹。<br><span class="muted">照片越多备份包越大；缩略图缓存不打包，恢复后浏览时会自动重建，照片原图一张不少。</span></div>',
    prepare: async () => {
      const loc = await askSaveLocation(defaultName, () => openExportDialog(cfg));
      return loc || false;
    },
    run: (task, p) => api('/api/backup/save-to', { dir: p.dir, name: p.name, task }),
  };
  openExportDialog(cfg);
}

// 用 XHR 上传并显示真实进度（fetch 拿不到上传中的字节数）。
function xhrUpload(url, file, headers, onProgress) {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('POST', url, true);
    Object.keys(headers || {}).forEach((k) => xhr.setRequestHeader(k, headers[k]));
    if (xhr.upload) {
      xhr.upload.onprogress = (e) => {
        if (e.lengthComputable && e.total > 0) onProgress(Math.round(e.loaded / e.total * 100));
      };
    }
    xhr.onload = () => resolve({ status: xhr.status, text: xhr.responseText });
    xhr.onerror = () => reject(new Error('网络错误，上传中断'));
    xhr.send(file);
  });
}

async function doRestore(input, btn) {
  if (!input || !btn) return;
  const file = input.files && input.files[0];
  if (!file) return toast('请先选择备份 zip 文件', true);
  return doRestoreFile(file, input, btn);
}

// 与「开始恢复数据」按钮共用的真实恢复流程：按钮点选与拖拽 #dataRestoreDrop 都走这里，保证确认弹窗、进度卡、留底逻辑完全一致。
async function doRestoreFile(file, input, btn) {
  if (!file) return toast('请先选择备份 zip 文件', true);
  const pre = typeof precheckRestoreZipFiles === 'function' ? precheckRestoreZipFiles([file]) : { ok: true };
  if (pre && !pre.ok) { toast(pre.reason, true, { duration: 5500 }); return { ok: false, reason: pre.reason }; }
  if (!(await askConfirm('恢复备份会覆盖当前所有项目、记录和照片。确定继续？', { okText: '恢复', danger: true }))) return { ok: false, cancelled: true };
  const original = btn ? btn.textContent : '';
  if (btn) { btn.disabled = true; btn.textContent = '⏳ 正在恢复……'; }
  const op = beginOperation('正在恢复备份');
  const task = newTaskId('restore');
  // 上传阶段（浏览器真实字节进度 0-35%）与服务端三段（解包/校验/替换 35-100%）
  // 共用同一张进度卡：用户始终看得到现在走在哪一段。
  op.set('正在上传备份包', 1, '文件：' + file.name + '（' + (file.size / 1048576).toFixed(1) + ' MB）');
  let resp;
  try {
    const stopPoll = watchTaskProgress(op, task, {});
    const up = await xhrUpload('/api/restore?task=' + encodeURIComponent(task), file,
      { 'Content-Type': 'application/zip', 'X-Session': sessionToken() },
      (pct) => op.set('正在上传备份包', Math.max(1, Math.min(35, Math.round(pct * 0.35)))));
    stopPoll();
    resp = { status: up.status, json: async () => JSON.parse(up.text || '{}') };
    if (resp.status === 401) { op.done(); toast('登录状态已失效，请重启工作台', true); return { ok: false, reason: '登录状态已失效' }; }
    op.set('正在校验并替换数据', 90, '✓ 上传完成，正在校验 zip 并替换（旧数据会留底）…');
    const j = await resp.json().catch(() => ({ ok: false, error: '返回异常' }));
    if (j.ok) {
      op.set('恢复完成', 100, '✓ 数据已恢复，旧数据保留在 backups 目录');
      op.done();
      S.editing = null;
      S.records = {};
      S.tenantMonth = '';
      S.tenantDate = '';
      T = null;
      await reloadProjects();
      toast('备份已恢复');
      render();
      return { ok: true };
    } else {
      op.failManual('恢复备份未完成', j.error || '恢复失败');
      return { ok: false, reason: j.error || '恢复失败' };
    }
  } catch (e) {
    op.failManual('恢复备份未完成', '恢复失败：' + ((e && e.message) || e));
    return { ok: false, reason: '恢复失败：' + ((e && e.message) || e) };
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = original; }
    if (input) input.value = '';
  }
}

// 独立于项目的「备份与恢复」页：刚登录、还没建项目时也能恢复备份。
async function renderDataPage(main, renderSeq) {
  const months = S.project ? await exportMonthsFor(S.project) : [];
  if (renderSeq !== _renderSeq) return;
  const selected = months.includes(S.month) ? S.month : months[0] || '';
  const monthOpts = months.map((m) => `<option value="${esc(m)}" ${m === selected ? 'selected' : ''}>${esc(m)}</option>`).join('');
  main.innerHTML = `
    <div class="page-head sticky-head" title="数据只保存在本机；备份导出、恢复与日常维护都在这里，自动同步在左下角「同步」里。">
      <div class="page-bar-left">
        <h1 class="page-title">${uiIco('save')} 备份与恢复</h1>
        <span class="page-bar-summary">本机备份 · 照片包导出</span>
      </div>
    </div>

    <div class="card" style="margin:0 0 14px">
      <div class="card-title">📁 数据保存在哪里</div>
      <div class="muted" id="dataDirPath" style="margin:6px 0 10px;word-break:break-all">正在读取…</div>
      <div class="card-row" style="gap:8px">
        <button class="btn sm" id="dataOpenData">📁 打开数据文件夹</button>
        <button class="btn sm" id="dataOpenBackups">📂 打开备份文件夹</button>
      </div>
    </div>

    <div class="data-page-section"><div class="data-page-section-title">① 备份与导出</div></div>
    <div class="grid2">
      <div class="card tool-card">
        <div class="card-title">📦 生成备份文件</div>
        <div class="muted" style="margin:6px 0 12px">把全部项目数据（含照片）打包成一个 zip，保存到你选的文件夹。<br>建议每次检查完随手备份一份，防止误删。</div>
        <button class="btn block primary" id="dataBackupBtn">📦 生成备份文件</button>
      </div>
      <div class="card tool-card">
        <div class="card-title">📷 导出照片包</div>
        <div class="export-opts" style="margin:6px 0 12px">
          <label class="field">月份
            <select class="inp" id="dataPhotoMonth">${monthOpts || '<option value="">暂无可导出的月份</option>'}</select>
          </label>
          <label class="field">照片类型
            <select class="inp" id="dataPhotoKind">
              <option value="all">全部照片</option>
              <option value="fire">实测记录照片</option>
              <option value="tenant">租赁单位检查照片</option>
              <option value="daily">每日巡检照片</option>
            </select>
          </label>
        </div>
        <button class="btn block primary" id="dataPhotoExportBtn">${uiIco('box')}导出照片包</button>
      </div>
    </div>

    <div class="data-page-section"><div class="data-page-section-title">② 恢复与维护</div></div>
    <div class="grid2">
      <div class="card tool-card">
        <div class="card-title">♻️ 从备份文件恢复</div>
        <div class="muted" style="margin:6px 0 10px">三步：选择 zip → 确认 → 自动恢复。恢复会<b>覆盖当前全部数据</b>；当前数据会先自动留底到 backups 目录，恢复错了还能再找回。单个备份文件上限 4GB。</div>
        <div class="restore-drop" id="dataRestoreDrop">
          <div class="restore-drop-icon">${uiIco('upload')}</div>
          <div class="restore-drop-title">点击选择备份 zip，或把文件拖到这里</div>
          <div class="restore-drop-sub" id="dataRestoreFileLabel">支持 zip 格式，单个文件上限 4GB</div>
          <input type="file" id="dataRestoreFile" accept=".zip" class="restore-native-input" aria-label="选择备份 zip 文件">
        </div>
        <button class="btn block primary" id="dataRestoreBtn">${uiIco('restore')}开始恢复数据</button>
      </div>
      <div class="card tool-card">
        <div class="card-title">📜 运行日志</div>
        <div class="muted" style="margin:6px 0 12px">查看最近的操作记录和错误，便于排查问题。</div>
        <button class="btn block" id="dataLogBtn">${uiIco('log')}查看运行日志</button>
      </div>
      <div class="card tool-card">
        <div class="card-title">🗑️ 回收站</div>
        <div class="muted" style="margin:6px 0 12px">删除的项目先放在这里，数据仍保留在本机，可恢复或永久删除。</div>
        <button class="btn block" id="dataTrashBtn">${uiIco('trash')}管理回收站</button>
      </div>
      <div class="card tool-card">
        <div class="card-title">${uiIco('broom')} 释放磁盘空间</div>
        <div class="muted" style="margin:6px 0 12px">清理删除项目或替换照片后遗留的未引用缓存字节，不影响正常照片与台账数据。</div>
        <button class="btn block" id="dataCacheCleanBtn">${uiIco('broom')}清理照片缓存</button>
      </div>
    </div>

  `;
  // 告诉用户数据到底在哪，省得换电脑/重装时找不到。
  api('/api/data/dir').then((r) => {
    const el = $('#dataDirPath');
    if (!el) return;
    if (r.ok && r.data) {
      el.innerHTML = `全部数据在这个文件夹：<b>${esc(r.data.data)}</b><br>导出的报告在：<b>${esc(r.data.outputs)}</b>`;
    } else {
      el.textContent = '读取失败；数据一般在程序所在文件夹的 data 子目录里。';
    }
  });
  const revealDir = async (which) => {
    const r = await api('/api/data/reveal', { dir: which });
    if (!r.ok) toast(r.error || '打开文件夹失败', true);
  };
  $('#dataOpenData').onclick = () => revealDir('data');
  $('#dataOpenBackups').onclick = () => revealDir('backups');
  $('#dataBackupBtn').onclick = () => doBackup($('#dataBackupBtn'));
  $('#dataPhotoExportBtn').onclick = () => {
    const month = $('#dataPhotoMonth')?.value || '';
    const kind = $('#dataPhotoKind')?.value || 'all';
    if (!month) { toast('还没有可导出的月份：先录入记录或上传照片', true); return; }
    openPhotoExportDialog(month, kind);
  };
  $('#dataRestoreBtn').onclick = () => doRestore($('#dataRestoreFile'), $('#dataRestoreBtn'));
  $('#dataLogBtn').onclick = () => showLog();
  $('#dataTrashBtn').onclick = () => showTrash();
  const restoreFileInput = $('#dataRestoreFile');
  const restoreDrop = $('#dataRestoreDrop');
  const updateRestoreLabel = () => {
    const f = restoreFileInput && restoreFileInput.files && restoreFileInput.files[0];
    const lbl = $('#dataRestoreFileLabel');
    if (!lbl) return;
    if (f) {
      lbl.textContent = `已选择：${f.name}（${s2FmtBytes(f.size)}）`;
      if (restoreDrop) restoreDrop.classList.add('has-file');
    } else {
      lbl.textContent = '支持 zip 格式，单个文件上限 4GB';
      if (restoreDrop) restoreDrop.classList.remove('has-file');
    }
  };
  if (restoreFileInput) {
    restoreFileInput.addEventListener('change', updateRestoreLabel);
    ['dragenter', 'dragover'].forEach(ev => restoreFileInput.addEventListener(ev, (e) => {
      e.preventDefault(); if (restoreDrop) restoreDrop.classList.add('is-drag');
    }));
    ['dragleave', 'dragend'].forEach(ev => restoreFileInput.addEventListener(ev, () => {
      if (restoreDrop) restoreDrop.classList.remove('is-drag');
    }));
    restoreFileInput.addEventListener('drop', () => {
      if (restoreDrop) restoreDrop.classList.remove('is-drag');
      setTimeout(updateRestoreLabel, 50);
    });
  }

  // 照片缓存清理：后端在后台线程执行并实时回报任务进度，前端轮询等任务真正完成后再结算结果。
  $('#dataCacheCleanBtn').onclick = async () => {
    const btn = $('#dataCacheCleanBtn');
    if (!btn || btn.disabled) return;
    const ok = await askConfirm('将扫描现有照片索引，清理超过 24 小时未被引用的缓存字节。正常照片、台账和报告数据都不受影响。开始清理？', { title: '清理照片缓存', okText: '开始清理' });
    if (!ok) return;
    btn.disabled = true;
    const taskId = newTaskId('gccache');
    const op = beginOperation('清理照片缓存');
    op.set('正在扫描现有照片索引…', 1);
    const stopWatch = watchTaskProgress(op, taskId, { title: () => '正在清理未引用照片缓存' });
    const startR = await api('/api/blobs/gc', { task: taskId });
    if (!startR || !startR.ok) {
      stopWatch();
      const msg = (startR && startR.error) || '启动清理失败';
      op.failManual('照片缓存清理未完成', msg);
      btn.disabled = false;
      return;
    }
    // 后台任务模式：接口立即返回 {task}，轮询 /api/progress 直到 state 不为 running（最多 5 分钟兜底）
    let finalSnap = null;
    for (let i = 0; i < 1000; i++) {
      await new Promise(r => setTimeout(r, 300));
      const pr = await api('/api/progress?task=' + encodeURIComponent(taskId));
      // /api/progress 顶层直接是任务快照 JSON（含 state/running/result），兼容 data 包装双形态
      const snap = (pr && typeof pr.state === 'string') ? pr : ((pr && pr.data && typeof pr.data.state === 'string') ? pr.data : null);
      if (!snap) continue;
      const st = String(snap.state || '');
      if (st !== 'running') { finalSnap = snap; break; }
    }
    stopWatch();
    if (!finalSnap) {
      op.set('仍在后台进行', 100, '可在后台继续，稍后重开查看结果');
      setTimeout(() => op.done(), 1200);
      toast('清理任务仍在后台运行，请稍后再看结果');
    } else if (finalSnap.state === 'done' || (!finalSnap.error && !finalSnap.cancelled && finalSnap.state !== 'failed')) {
      const res = finalSnap.result || {};
      const freed = Number(res.freedBytes || 0);
      const removed = Number(res.removedFiles || 0);
      op.done();
      toast(removed > 0 ? `已清理 ${removed} 个未引用缓存文件，释放 ${s2FmtBytes(freed)}` : '没有需要清理的缓存，照片存储已经很干净');
    } else {
      const msg = finalSnap.error || (finalSnap.cancelled ? '清理已取消' : '清理未完成');
      op.failManual('照片缓存清理未完成', msg);
    }
    btn.disabled = false;
  };
}

// ---------- 自动同步界面辅助 ----------
function s2FmtBytes(n) {
  n = Number(n) || 0;
  if (n >= 1024 * 1024 * 1024) return (n / 1073741824).toFixed(1) + ' GB';
  if (n >= 1024 * 1024) return (n / 1048576).toFixed(1) + ' MB';
  if (n >= 1024) return Math.round(n / 1024) + ' KB';
  return Math.round(n) + ' B';
}

function syncFmtDuration(secs) {
  secs = Math.max(0, Math.round(Number(secs) || 0));
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  const mm = String(m).padStart(2, '0');
  const ss = String(s).padStart(2, '0');
  return h > 0 ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
}

function syncFmtDurationMs(ms) {
  return syncFmtDuration((Number(ms) || 0) / 1000);
}

function syncEtaText(d) {
  // 未建立连接或还在连接/身份核对阶段不估剩余时间（连接耗时取决于网络，按 4% 外推纯属误导）。
  if (d && (d.connected === false || (Number(d.step) || 1) < 2)) return '估算中…';
  const phase = (d && d.phase) || '';
  if (d && d.indeterminate) return '对方接收中';
  const eta = Number(d && d.eta_secs) || 0;
  // 本地核对落盘阶段如实显示核对进度/估算，不再误报「即将完成」。
  if (phase === '照片收尾') {
    if (Number(d.total) > 0 && Number(d.done) >= Number(d.total)) return '收尾即将完成';
    if (eta > 0) return syncFmtDuration(eta);
    return '正在核对落盘';
  }
  if (eta > 0) return syncFmtDuration(eta);
  if (Number(d && d.bytes_total) > 0 && Number(d && d.bytes_done) >= Number(d && d.bytes_total)) return '即将完成';
  if ((Number(d && d.percent) || 0) >= 95) return '即将完成';
  return '估算中…';
}

function syncPhaseText(d) {
  const phase = (d && d.phase) || '准备中';
  if (phase === '同步照片' && d && d.indeterminate) {
    const sentParts = [`已向对方发送 ${d.done || 0} 张`];
    if (Number(d.bytes_done) > 0) sentParts.push(s2FmtBytes(d.bytes_done));
    return sentParts.join(' · ');
  }
  const parts = [phase === '照片收尾' ? '核对落盘照片' : phase];
  if (phase === '拉取记录' || phase === '推送记录' || phase === '接收记录' || phase === '发送记录') {
    if (Number(d.total) > 0) parts.push(`${d.done || 0}/${d.total} 条`);
    else if (Number(d.done) > 0) parts.push(`已处理 ${d.done} 条`);
  } else if (phase === '拉取初始数据') {
    if (Number(d.bytes_total) > 0) parts.push(`${s2FmtBytes(d.bytes_done)} / ${s2FmtBytes(d.bytes_total)}`);
  } else if (phase === '同步照片') {
    if (Number(d.total) > 0) parts.push(`${d.done || 0}/${d.total} 张`);
    if (Number(d.bytes_total) > 0) parts.push(`${s2FmtBytes(d.bytes_done)} / ${s2FmtBytes(d.bytes_total)}`);
  } else if (phase === '照片收尾') {
    if (Number(d.total) > 0) parts.push(`${d.done || 0}/${d.total} 项`);
  }
  return parts.join(' · ');
}

function syncStepHtml(step) {
  const labels = ['连接设备', '同步记录', '同步照片', '完成'];
  const cur = Math.max(1, Math.min(4, Number(step) || 1));
  return labels.map((label, i) => {
    const n = i + 1;
    const cls = n < cur ? 'done' : (n === cur ? 'active' : '');
    const mark = n < cur ? '✓' : String(n);
    return `<span class="sync-step ${cls}"><i>${mark}</i>${esc(label)}</span>`;
  }).join('');
}

function syncPeerLabel(d) {
  const name = (d && (d.peer_name || d.peer)) || '对端电脑';
  const addr = d && d.peer_addr ? `（${d.peer_addr}）` : '';
  return `${name}${addr}`;
}

// ---------- 通用进度组件：非瞬时操作都用它，锁界面 + 进度条 + 明细 ----------
// 隐藏进度遮罩（beginOperation.done() 用）。渲染逻辑已并入 beginOperation。
function hideProgress() {
  const box = $('#wbProgressMask');
  if (box) box.classList.add('hidden');
}

// 给非瞬时操作套一层「锁界面 + 进度 + 明细」：
// 返回 {set(phase,percent,detail), setTitle(text), done()}。set 可多次调用追加明细。
// 标题可随进度更新（如「已上传 5/16」），否则大标题会一直停在开始时写的 0/N。
// 普通进度保留最近 50 条并自动滚到底部；带 ✓ / ✗ 的行分别标色；finishManual 展示完整结果并由用户点「知道了」关闭。
function beginOperation(title) {
  const state = { title, phase: '准备中', percent: 0, details: [], manualDone: false, failed: false, retryFn: null, cancelFn: null, cancelRequested: false, cancelHint: '正在逐张处理，可随时停止剩余部分', cancelLabel: '取消剩余' };
  const detailHtml = (d) => {
    const cls = d.startsWith('✓') ? ' progress-ok'
      : (d.startsWith('✗') ? ' progress-bad'
        : (d.startsWith('↷') ? ' progress-skip' : ''));
    return `<div class="${cls.trim()}">${esc(d)}</div>`;
  };
  let box = $('#wbProgressMask');
  if (!box) {
    box = document.createElement('div');
    box.id = 'wbProgressMask';
    box.className = 'progress-mask';
    document.body.appendChild(box);
  }
  // 骨架只建一次：后续 set() 只改文字与进度条宽度，不再每 200ms 重建 innerHTML（旧写法会让进度条 transition 失效、文字无法选中复制）。
  box.innerHTML = `
    <div class="progress-card">
      <div class="progress-title"></div>
      <div class="progress-phase"></div>
      <div class="progress-track"><i></i></div>
      <div class="progress-pct"></div>
      <div class="progress-detail"></div>
      <div class="toolbar progress-ok-bar" style="margin-top:14px" hidden></div>
    </div>`;
  box.classList.remove('hidden');
  const card = box.querySelector('.progress-card');
  const titleEl = box.querySelector('.progress-title');
  const phaseEl = box.querySelector('.progress-phase');
  const barEl = box.querySelector('.progress-track i');
  const pctEl = box.querySelector('.progress-pct');
  const detailEl = box.querySelector('.progress-detail');
  const barWrap = box.querySelector('.progress-ok-bar');
  let lastDetailSig = '';

  const render = () => {
    const pct = Math.max(0, Math.min(100, Math.round(state.percent)));
    titleEl.textContent = state.title;
    phaseEl.textContent = state.phase;
    barEl.style.width = pct + '%';
    pctEl.textContent = pct + '%';
    card.classList.toggle('is-error', !!state.failed);
    const list = state.manualDone ? state.details : state.details.slice(-50);
    const sig = list.join('\n');
    if (sig !== lastDetailSig) {
      lastDetailSig = sig;
      detailEl.innerHTML = list.map(detailHtml).join('');
      detailEl.scrollTop = detailEl.scrollHeight;
    }
    if (state.manualDone) {
      barWrap.hidden = false;
      const wantRetry = typeof state.retryFn === 'function';
      const sigBtn = (wantRetry ? 'retry' : 'plain') + (state.failed ? '-fail' : '-ok');
      if (barWrap.dataset.built !== sigBtn) {
        barWrap.dataset.built = sigBtn;
        barWrap.innerHTML = `${wantRetry ? '<button type="button" class="btn" id="wbProgressRetry">重试</button>' : ''}<div class="spacer"></div><button type="button" class="btn primary" id="wbProgressOk">${state.failed ? '关闭' : '知道了'}</button>`;
        barWrap.querySelector('#wbProgressOk').onclick = () => { state.manualDone = false; hideProgress(); };
        if (wantRetry) {
          barWrap.querySelector('#wbProgressRetry').onclick = () => {
            const fn = state.retryFn;
            state.manualDone = false;
            hideProgress();
            if (fn) { try { fn(); } catch (_) { /* 重试内部自行提示 */ } }
          };
        }
      }
    } else if (typeof state.cancelFn === 'function') {
      barWrap.hidden = false;
      const sigKey = 'cancel:' + (state.cancelRequested ? '1' : '0');
      if (barWrap.dataset.built !== sigKey) {
        barWrap.dataset.built = sigKey;
        barWrap.innerHTML = `<span class="muted" style="font-size:12px">${esc(state.cancelHint)}</span><div class="spacer"></div><button type="button" class="btn" id="wbProgressCancel" ${state.cancelRequested ? 'disabled' : ''}>${state.cancelRequested ? '正在停止…' : esc(state.cancelLabel)}</button>`;
        const cancelBtn = barWrap.querySelector('#wbProgressCancel');
        if (cancelBtn) {
          cancelBtn.onclick = () => {
            if (state.cancelRequested) return;
            state.cancelRequested = true;
            render();
            if (state.cancelFn) { try { state.cancelFn(); } catch (_) { /* 取消回调不抛 */ } }
          };
        }
      }
    } else if (!barWrap.hidden) {
      barWrap.hidden = true;
      barWrap.dataset.built = '';
      barWrap.innerHTML = '';
    }
  };
  render();
  return {
    set(phase, percent, detail) {
      if (phase !== undefined) state.phase = phase;
      if (percent !== undefined) state.percent = percent;
      if (detail !== undefined && detail !== '') state.details.push(detail);
      render();
    },
    setTitle(text) {
      if (text) state.title = text;
      render();
    },
    setDetails(list) {
      state.details = Array.isArray(list) ? list.map((x) => String(x)) : [];
      render();
    },
    failManual(newTitle, reason, opts) {
      const o = opts || {};
      if (newTitle) state.title = newTitle;
      state.phase = reason || '操作未完成';
      state.percent = 100;
      state.failed = true;
      state.manualDone = true;
      if (reason) state.details.push('✗ ' + reason);
      state.retryFn = typeof o.onRetry === 'function' ? o.onRetry : null;
      render();
      const okBtn = $('#wbProgressOk');
      if (okBtn) okBtn.focus();
    },
    finishManual(newTitle, newPhase) {
      state.failed = false;
      state.retryFn = null;
      if (newTitle) state.title = newTitle;
      if (newPhase) state.phase = newPhase;
      state.percent = 100;
      state.manualDone = true;
      render();
      const okBtn = $('#wbProgressOk');
      if (okBtn) okBtn.focus();
    },
    onCancel(fn) {
      state.cancelFn = typeof fn === 'function' ? fn : null;
      state.cancelRequested = false;
      render();
    },
    cancelText(hint, label) {
      if (hint) state.cancelHint = hint;
      if (label) state.cancelLabel = label;
      render();
    },
    isCancelRequested() { return !!state.cancelRequested; },
    done() { state.manualDone = false; state.failed = false; state.retryFn = null; state.cancelFn = null; state.cancelRequested = false; hideProgress(); },
  };
}

// ==================== 统一任务进度（后端每隔几百毫秒可查） ====================
// 为什么要有这一层：所有"会跑几秒以上"的动作都先在界面出现进度卡，
// 边跑边刷新阶段/百分比/明细，结束后给结果或可读失败原因。用户不会再有
// "点了一下没反应 / 突然就完成了 / 不知道是不是卡死"的感觉。
// 后端约定：
//   POST 时带上 task=<id>，后端据此登记进度；
//   GET /api/progress?task=<id> 返回 {running, phase, percent, details, error, result}。
function newTaskId(prefix) {
  return (prefix || 't') + '-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 8);
}

/// 把后端任务进度刷到进度卡上；只在值变化时重绘，避免每 200ms 都重排 DOM。
function watchTaskProgress(op, taskId, opts) {
  const o = opts || {};
  let stopped = false;
  let lastDetailsSig = '';
  let lastPercent = -1;
  let lastPhase = '';
  let lastFile = '';
  const tick = async () => {
    if (stopped) return;
    try {
      const r = await api('/api/progress?task=' + encodeURIComponent(taskId));
      if (stopped) return; // C14：停止后晚到的在途轮询响应直接丢弃，不覆盖已写入的失败原因与明细。
      // 后端 /api/progress 直接返回任务快照（不是 {ok,data} 包装）。
      const st = (r && (r.state || r.running !== undefined)) ? r : (r && r.data ? r.data : null);
      if (st && st.state !== 'idle') {
        if (st.phase && st.phase !== lastPhase) { lastPhase = st.phase; }
        const pct = (typeof st.percent === 'number') ? st.percent : undefined;
        if (pct !== undefined && pct !== lastPercent) lastPercent = pct;
        const details = Array.isArray(st.details) ? st.details : [];
        // 后端明细超过 200 条会截掉头部，自增下标游标会永远错位；改为尾部 50 条整体重绘（内部逐条 HTML 转义）。
        const tail = details.slice(-50).map((x) => String(x));
        const sig = tail.join('\n');
        if (sig !== lastDetailsSig) {
          lastDetailsSig = sig;
          if (typeof op.setDetails === 'function') op.setDetails(tail);
          else tail.forEach((line) => op.set(undefined, undefined, line));
        }
        const shown = st.phase || '';
        if (shown !== lastFile) {
          lastFile = shown;
          // 阶段里带"3/120"这类进度时，卡片大标题也跟着走。
          if (o.title) op.setTitle(o.title(countFromPhase(shown)));
        }
        op.set(st.phase || '处理中', pct !== undefined ? pct : undefined);
        if (o.onSnapshot) o.onSnapshot(st);
        if (st.state === 'done' || st.state === 'failed') { stopped = true; return; }
      }
    } catch (e) { /* 服务重启中，继续等 */ }
    if (!stopped) setTimeout(tick, 200);
  };
  tick();
  return () => { stopped = true; };
}

/// 从「正在处理照片（3/120）」里取 "3/120"，用于大标题。
function countFromPhase(phase) {
  const m = String(phase || '').match(/\((\d+)\s*\/\s*(\d+)\)/) || String(phase || '').match(/(\d+)\s*\/\s*(\d+)/);
  return m ? `${m[1]} / ${m[2]}` : '';
}

/// 跑一个带进度的写操作：立刻显示进度卡 → 发请求（带 taskId）→ 请求返回后收尾。
/// 返回后端原始响应（{ok,error,data}）。
/// @param {string} title 进度卡大标题
/// @param {string} path  接口路径
/// @param {object|function} bodyOrFn 请求体，或 (taskId)=>({...}) 生成函数
async function runTask(title, path, bodyOrFn, opts) {
  const o = opts || {};
  const taskId = newTaskId(o.prefix || 'op');
  const op = beginOperation(title);
  op.set(o.firstPhase || '准备中', 1);
  op.setTitle(title);
  const body = (typeof bodyOrFn === 'function') ? bodyOrFn(taskId) : Object.assign({}, bodyOrFn || {}, { task: taskId });
  const stop = watchTaskProgress(op, taskId, {
    title: (count) => count ? `${title}：${count}` : title,
    onSnapshot: o.onSnapshot,
  });
  let r;
  try {
    r = await api(path, body, 0, o.timeoutMs);
  } catch (e) {
    r = { ok: false, error: String((e && e.message) || e) };
  }
  // 让最后一批明细有机会刷上屏（后端可能刚写完进度就返回了）。
  await new Promise((res) => setTimeout(res, 60));
  stop();
  if (r && r.ok) {
    op.set('已完成', 100, o.doneDetail ? o.doneDetail(r) : '✓ 完成');
    setTimeout(() => op.done(), o.holdMs || 500);
  } else {
    const msg = (r && r.error) || '操作失败';
    op.failManual(`${title} · 未完成`, msg, o.retry ? { onRetry: o.retry } : {});
  }
  return r;
}

async function renderBldConfig(bname, buildings, proj, target) {
  const b = buildings.find(x => x['名称'] === bname);
  if (!b) return;
  const oldMap = {};
  (b['系统'] || []).forEach(s => { oldMap[s['名称']] = s; });
  const stdKeys = Object.keys(S.standard);
  // 项目里以前自定义过、但不在标准库里的系统也要列出来，避免保存时被删掉
  const extraKeys = (b['系统'] || []).map(s => s['名称']).filter(n => n && !stdKeys.includes(n));
  const systemKeys = [...stdKeys, ...extraKeys];
  const area = $(target || '#bldConfig');
  if (!area) return;
  area.innerHTML = `
    <div class="card">
      <div class="card-title" style="margin-bottom:10px">勾选该楼栋包含的系统</div>
      <div class="check-grid">
        ${systemKeys.map(k => `<label class="check-item">
          <input type="checkbox" data-sname="${esc(k)}" ${oldMap[k] ? 'checked' : ''}>
          <span>${esc(k)}</span></label>`).join('')}
      </div>
      <div class="toolbar"><button class="btn primary" id="saveBldCfg">💾 保存「${esc(bname)}」的系统配置</button></div>
    </div>`;

  $('#saveBldCfg').onclick = async () => {
      const btn = document.getElementById('saveBldCfg');
      if (!btn || btn.disabled) return;
      btn.disabled = true;
      try {
      const checked = Array.from(area.querySelectorAll('[data-sname]:checked')).map(el => el.dataset.sname);
      const newSystems = checked.map(sname => ({ '名称': sname }));
      const data = {
        ...proj,
        '楼栋': buildings.map(x => x['名称'] === bname ? { ...x, '系统': newSystems } : x),
      };
      const r = await api('/api/project/save', { project: S.project, name: S.project, data });
      if (r.ok) toast('已保存'); else toast(r.error, true);
      } finally {
          btn.disabled = false;
      }
  };
}

// ==================== 弹窗 ====================
// 全局规则：弹窗只能靠用户点「取消 / 关闭 / 保存」关闭，点遮罩不关闭。
// 原因：编辑类弹窗（尤其新增隐患）里敲了半天的文字，一旦误点遮罩或误操作就
// 整窗消失、白填一场。需要「点外面就关」的场景（如放大看图）显式传 dismissable。
let _modalReturnFocus = null;
let _modalProgress = false;
let _modalOnClose = null;
function showModal(html, opts) {
  const o = opts || {};
  // 若前一个弹窗未走 closeModal 就被新弹窗替换（例如 showModal 直接覆盖 #modalBox），先落盘其草稿。
  if (_activeDraftFlush) {
    const prevFlush = _activeDraftFlush;
    _activeDraftFlush = null;
    try { prevFlush(); } catch (_) { /* 忽略 */ }
  }
  const box = $('#modalBox');
  box.className = 'modal' + (o.cls ? ' ' + o.cls : '');
  const closeBtnHtml = o.noClose ? '' : '<button type="button" class="modal-x" data-close-modal title="关闭" aria-label="关闭弹窗">×</button>';
  box.innerHTML = closeBtnHtml + html;
  // 统一三段式结构：右上角 × 悬浮在卡片上；其余正文放进独立滚动的 .modal-body；
  // 最底部的操作工具条（含按钮的末子 .toolbar）移入固定底栏 .modal-foot。
  // 这样按钮条不再作为 sticky 覆盖层压住「现场照片」等正文文字（对所有 showModal 弹窗统一生效）。
  const toolbars = Array.from(box.querySelectorAll('.toolbar')).filter((el) => {
    const p = el.parentElement;
    return p && p.lastElementChild === el && !!el.querySelector('button, .btn, input[type=button], input[type=submit]');
  });
  const footBar = toolbars.length ? toolbars[toolbars.length - 1] : null;
  const body = document.createElement('div');
  body.className = 'modal-body';
  Array.from(box.childNodes).forEach((node) => {
    if (node.nodeType === 1 && (node.classList.contains('modal-x') || node === footBar)) return;
    body.appendChild(node);
  });
  box.appendChild(body);
  if (footBar) {
    const foot = document.createElement('div');
    foot.className = 'modal-foot';
    footBar.style.margin = '0';
    foot.appendChild(footBar);
    box.appendChild(foot);
  }
  box.setAttribute('role', 'dialog');
  box.setAttribute('aria-modal', 'true');
  _modalDismissable = !!o.dismissable;
  _modalProgress = !!o.progress;
  _modalOnClose = typeof o.onClose === 'function' ? o.onClose : null;
  _modalReturnFocus = document.activeElement;
  $('#modalMask').classList.remove('hidden');
  // 打开就把焦点放进弹窗（排除右上角 ×），键盘用户不用先 Tab 过整个背景页面。
  const first = box.querySelector('input:not([type=hidden]), textarea, select, button:not(.modal-x), [tabindex]:not([tabindex="-1"])');
  if (first) first.focus();
}
function closeModal() {
  // 先落盘草稿再隐藏遮罩（承租 isCurrentEditorModal 依赖遮罩可见判断当前弹窗归属）；幂等且内部清防抖 timer。
  const flush = _activeDraftFlush;
  _activeDraftFlush = null;
  try { if (flush) flush(); } catch (_) { /* 忽略 */ }
  $('#modalMask').classList.add('hidden');
  _modalDismissable = false;
  _modalProgress = false;
  const onClose = _modalOnClose;
  _modalOnClose = null;
  stopSyncDialogTimers();
  // 弹窗里注册的粘贴落点随弹窗一起失效，避免关窗后 Ctrl+V 还往上一个承租单位传照片。
  if (photoPasteFallback && photoPasteFallback.target && photoPasteFallback.target.kind === 'tenant') {
    clearPhotoPasteFallback();
  }
  _tenantEditorPhotoRefresh = null;
  // 关闭后焦点回到打开它的按钮，避免键盘用户"飘"在页面顶端。
  if (_modalReturnFocus && typeof _modalReturnFocus.focus === 'function') {
    try { _modalReturnFocus.focus(); } catch (_) { /* 元素可能已被重绘移除 */ }
  }
  _modalReturnFocus = null;
  if (onClose) { try { onClose(); } catch (_) { /* 关闭回调异常不影响弹窗已关闭 */ } }
}
let _modalDismissable = false;
$('#modalMask').onclick = (e) => {
  // 默认点遮罩不关闭；仅 dismissable 的弹窗允许点遮罩关闭。
  // 导出进行中无论如何都不关闭（进度和结果会丢）。
  if (e.target.id !== 'modalMask') return;
  if (_exportDialog && _exportDialog.busy) return;
  if (_modalDismissable) closeModal();
};

// 这些弹窗的「关闭」统一走 closeModal()，不能裸写 DOM 隐藏：
// 否则 _modalDismissable 不复位、同步弹窗的定时器也不会停。
document.addEventListener('click', (e) => {
  const btn = e.target && e.target.closest && e.target.closest('[data-close-modal]');
  if (!btn) return;
  try { if (_activeDraftFlush) _activeDraftFlush(); } catch (_) { /* 忽略 */ }
  closeModal();
});

// 键盘规则：Esc 按「确认框 → 大图预览 → 筛选面板 → 普通弹窗」逐层关闭；
// 正在运行的进度弹窗/进度遮罩不响应 Esc，避免误丢正在执行的任务状态。
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') {
    // A15：输入法按 Esc 是取消候选词，绝不因此销毁编辑弹窗丢表单。
    if (e.isComposing || e.keyCode === 229) return;
    const confirms = document.querySelectorAll('.confirm-mask');
    if (confirms.length) {
      const no = confirms[confirms.length - 1].querySelector('[data-no]');
      if (no) { e.preventDefault(); no.click(); }
      return;
    }
    // 任务中心独立浮层：关掉它绝不碰底下的业务编辑弹窗草稿。
    const tcMask = document.getElementById('taskDetailMask');
    if (tcMask && !tcMask.classList.contains('hidden')) {
      e.preventDefault();
      if (typeof window.closeTaskCenterModal === 'function') window.closeTaskCenterModal();
      return;
    }
    const lightbox = document.querySelector('.lightbox:not(.hidden), #lightbox:not(.hidden)');
    if (lightbox) {
      e.preventDefault();
      const closeLb = lightbox.querySelector('[data-close-lightbox], .lightbox-close');
      if (closeLb) closeLb.click(); else lightbox.remove();
      return;
    }
    const pop = document.getElementById('wtFilterPop');
    if (pop) {
      const x = pop.querySelector('#lfClose');
      if (x) { e.preventDefault(); x.click(); }
      return;
    }
    const progMask = $('#wbProgressMask');
    if (progMask && !progMask.classList.contains('hidden')) {
      e.preventDefault();
      const okBtn = progMask.querySelector('#wbProgressOk');
      if (okBtn) okBtn.click();
      return;
    }
    const mask = $('#modalMask');
    if (mask && !mask.classList.contains('hidden')) {
      e.preventDefault();
      const exportRunning = !!(_exportDialog && _exportDialog.busy) || !!$('#expStop');
      if (_modalProgress || exportRunning) {
        if (!e.repeat && exportRunning) toast('正在生成文件，如需取消请点击「停止生成」');
        return;
      }
      try { if (_activeDraftFlush) _activeDraftFlush(); } catch (_) { /* 忽略 */ }
      closeModal();
    }
    return;
  }
  if (e.key !== 'Tab') return;
  // 焦点陷阱按「最上层浮层优先」：确认框 → 进度遮罩 → 普通弹窗。
  // 旧版只看 #modalMask，导致弹窗里再开确认框时按 Tab 会跑到下面的弹窗或背景页面。
  const confirms = document.querySelectorAll('.confirm-mask');
  if (confirms.length) { trapTabFocus(confirms[confirms.length - 1], e); return; }
  const photoLbMask = document.getElementById('photoLightboxMask');
  if (photoLbMask) { trapTabFocus(photoLbMask, e); return; }
  const progMask = $('#wbProgressMask');
  if (progMask && !progMask.classList.contains('hidden')) {
    if (progMask.querySelector('button:not([disabled])')) trapTabFocus(progMask, e);
    else e.preventDefault();
    return;
  }
  const mask = $('#modalMask');
  if (!mask || mask.classList.contains('hidden')) return;
  trapTabFocus($('#modalBox'), e);
});

function trapTabFocus(container, e) {
  if (!container) return;
  const items = Array.from(container.querySelectorAll('button, [href], input, select, textarea, [tabindex]:not([tabindex="-1"])'))
    .filter((el) => !el.disabled && el.offsetParent !== null);
  if (!items.length) { e.preventDefault(); return; }
  const first = items[0];
  const last = items[items.length - 1];
  const active = document.activeElement;
  const outside = !container.contains(active);
  if (e.shiftKey && (active === first || outside)) { e.preventDefault(); last.focus(); }
  else if (!e.shiftKey && (active === last || outside)) { e.preventDefault(); first.focus(); }
}

// ==================== 统一导出弹窗 ====================
// 所有导出都走这里：选择范围 → 真实进度 → 结果（打开位置 / 下载副本）。
let _exportDialog = null;

function exportTaskId() {
  return 'exp_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 8);
}

function exportFmtSize(n) {
  const kb = (Number(n) || 0) / 1024;
  if (kb >= 1024) return (kb / 1024).toFixed(1) + ' MB';
  return Math.max(1, Math.round(kb)) + ' KB';
}

function exportHeadHtml(cfg, icon, titleOverride) {
  return `<div class="export-head">
    <div class="export-icon">${icon || cfg.icon || '📄'}</div>
    <div class="export-head-text">
      <h3>${esc(titleOverride || cfg.title)}</h3>
      ${cfg.summary ? `<div class="muted">${cfg.summary}</div>` : ''}
    </div>
  </div>`;
}

/// 让用户自己选保存位置：可粘贴路径，也可点「选择文件夹」打开 Windows 目录选择框。
/// 返回 { dir, name }；取消返回 null。
async function askSaveLocation(defaultName, onCancel) {
  const def = await api('/api/downloads/default');
  const defaultDir = def.ok && def.data ? (def.data.dir || '') : '';
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value, reopenOnCancel) => {
      if (settled) return;
      settled = true;
      closeModal();
      if (!value && reopenOnCancel && onCancel) onCancel();
      resolve(value);
    };
    showModal(`
      <h3>选择保存位置</h3>
      <div class="muted" style="margin:6px 0 10px">默认保存到程序目录下的 downloads 文件夹（整个文件夹可随时拷走）；也可以点「选择文件夹」另存到你自己的位置。</div>
      <label class="field" style="margin-bottom:10px">文件名
        <input class="inp" id="saveName" value="${esc(defaultName || '')}">
      </label>
      <label class="field">保存到
        <span class="card-row" style="gap:8px">
          <input class="inp grow" id="saveDir" style="min-width:0" value="${esc(defaultDir)}">
          <button class="btn" id="savePick" type="button">选择文件夹…</button>
        </span>
      </label>
      <div class="toolbar" style="margin-top:14px"><div class="spacer"></div>
        <button class="btn" id="saveCancel" type="button">取消</button>
        <button class="btn primary" id="saveOk" type="button">确定</button>
      </div>`, {
      onClose: () => {
        if (settled) return;
        settled = true;
        if (onCancel) onCancel();
        resolve(null);
      },
    });
    $('#savePick').onclick = async () => {
      const r = await api('/api/pick-folder', {});
      if (r.ok && r.data && r.data.dir) $('#saveDir').value = r.data.dir;
      else toast(r.error || '已取消选择', true);
    };
    $('#saveCancel').onclick = () => finish(null, true);
    $('#saveOk').onclick = () => {
      const dir = ($('#saveDir').value || '').trim();
      const name = ($('#saveName').value || '').trim();
      if (!dir || !name) { toast('请填好文件名和保存位置', true); return; }
      if (/[\\/:*?"<>|]/.test(name)) { toast('文件名不能包含 \\ / : * ? " < > |', true); return; }
      finish({ dir, name }, false);
    };
  });
}

function openExportDialog(cfg) {
  _exportDialog = { busy: false, stopping: false, cfg };
  showModal(`${exportHeadHtml(cfg, cfg.icon)}
    ${cfg.optionsHtml || ''}
    <div class="toolbar export-actions"><div class="spacer"></div>
      <button class="btn" id="expCancel">取消</button>
      <button class="btn primary" id="expStart">开始生成</button>
    </div>`);
  $('#expCancel').onclick = () => { if (_exportDialog && !_exportDialog.busy) closeModal(); };
  const startBtn = $('#expStart');
  startBtn.onclick = async () => {
    if (startBtn.disabled) return;
    startBtn.disabled = true;
    try {
      // 先读选项再切到进度态，避免弹窗内容被替换后读不到范围选择。
      const prepared = cfg.prepare ? await cfg.prepare() : null;
      if (prepared === false) { startBtn.disabled = false; return; }
      const ok = await runExportDialog(cfg, prepared);
      // 导出进行中切到进度弹窗，保持禁用；未成功发起或失败/取消时恢复可点。
      if (!ok) startBtn.disabled = false;
    } catch (e) {
      startBtn.disabled = false;
      toast((e && e.message) || '未能发起导出', true);
    }
  };
}

function showExportProgress(cfg, pct, phase, details, sec) {
  showModal(`${exportHeadHtml(cfg, cfg.icon, cfg.progressTitle)}
    <div class="export-progress">
      <div class="progress-phase" id="expPhase">${esc(phase || '准备中…')}</div>
      <div class="progress-track"><i id="expBar" style="width:${pct || 1}%"></i></div>
      <div class="progress-pct" id="expPct">${pct || 1}%</div>
      <div class="progress-detail" id="expDetail">${(details || []).slice(-20).map((d) => `<div>${esc(d)}</div>`).join('')}</div>
      <div class="muted" id="expElapsed">已用时 ${sec || 0} 秒</div>
      <div class="toolbar" style="margin-top:10px"><span class="spacer"></span>
        <button class="btn sm danger" id="expStop">停止生成</button>
      </div>
    </div>`, { progress: true, noClose: true });
  const stop = $('#expStop');
  if (stop) stop.onclick = async () => {
    if (stop.disabled) return;
    stop.disabled = true;
    stop.textContent = '正在停止…';
    if (_exportDialog) _exportDialog.stopping = true;
    const ph = $('#expPhase');
    if (ph) ph.textContent = '正在停止…';
    const taskId = _exportDialog && _exportDialog.task;
    if (!taskId) return;
    // 两个取消快路径都在请求锁外执行，同时调用确保导出器与统一任务表都收到取消。
    const results = await Promise.all([
      api('/api/export/cancel', { task: taskId }),
      api('/api/progress/cancel', { task: taskId }),
    ]);
    const anyOk = results.some((x) => x && x.ok);
    if (!anyOk && _exportDialog && _exportDialog.busy) {
      _exportDialog.stopping = false;
      stop.disabled = false;
      stop.textContent = '停止生成';
      if (ph) ph.textContent = '停止请求未成功，可重试';
      toast(results[0].error || results[1].error || '停止失败，请重试', true);
    }
  };
}

function updateExportProgress(pct, phase, details, sec) {
  const v = Math.max(1, Math.min(100, Number(pct) || 0));
  const bar = $('#expBar');
  if (bar) bar.style.width = v + '%';
  const p = $('#expPct');
  if (p) p.textContent = v + '%';
  const ph = $('#expPhase');
  if (ph && phase) ph.textContent = phase;
  const box = $('#expDetail');
  if (box && Array.isArray(details)) {
    box.innerHTML = details.slice(-20).map((d) => `<div>${esc(d)}</div>`).join('');
    box.scrollTop = box.scrollHeight;
  }
  const el = $('#expElapsed');
  if (el) el.textContent = `已用时 ${sec || 0} 秒`;
}

async function runExportDialog(cfg, prepared) {
  if (_exportDialog) { _exportDialog.busy = true; _exportDialog.stopping = false; }
  const dialogRef = _exportDialog;
  const task = exportTaskId();
  if (dialogRef) dialogRef.task = task;
  const t0 = Date.now();
  let finished = false;
  let checkingExportProgress = false;
  showExportProgress(cfg, 1, '准备中…', [], 0);
  const elapsedSec = () => Math.max(0, Math.round((Date.now() - t0) / 1000));
  const finishCancelled = () => {
    if (finished) return;
    finished = true;
    clearInterval(poll);
    if (dialogRef) { dialogRef.busy = false; dialogRef.stopping = false; }
    showExportCancelled(cfg, Math.max(1, elapsedSec()));
  };
  // 查锁外的统一任务进度接口：后端把每个阶段写进同一个任务；取消 flag 与失败态都在这里可见。
  const poll = setInterval(() => {
    if (finished) return;
    api('/api/progress?task=' + encodeURIComponent(task)).then((p) => {
      if (finished) return;
      const st = (p && p.state) ? p : (p && p.data && typeof p.data === 'object' ? p.data : null);
      if (!st) return;
      const stopping = !!(dialogRef && dialogRef.stopping && st.running !== false);
      updateExportProgress(
        typeof st.percent === 'number' ? st.percent : 1,
        stopping ? '正在停止…' : (st.phase || '正在导出…'),
        Array.isArray(st.details) ? st.details : [],
        st.elapsed_secs || elapsedSec()
      );
      const stoppedState = st.state === 'failed' || st.state === 'done' || st.done === true || st.running === false;
      if ((st.cancelled === true && stoppedState) || st.error === '已停止生成') finishCancelled();
    }).catch(() => { /* 轮询失败不影响导出本身 */ });
    // 兼容 /api/export/progress 的 {cancelled, done}：只在已点停止后异步查，带短超时且不阻塞上面的快路径。
    if (dialogRef && dialogRef.stopping && !checkingExportProgress) {
      checkingExportProgress = true;
      api('/api/export/progress?task=' + encodeURIComponent(task), undefined, 0, 2000)
        .then((ep) => {
          if (finished || !ep) return;
          const ed = ep.data && typeof ep.data === 'object' ? ep.data : ep;
          if (ed && ed.cancelled === true && ed.done === true) finishCancelled();
        })
        .catch(() => {})
        .finally(() => { checkingExportProgress = false; });
    }
  }, 300);
  let r;
  try {
    r = await cfg.run(task, prepared);
  } catch (e) {
    r = { ok: false, error: String((e && e.message) || e) };
  }
  clearInterval(poll);
  if (finished) return false;
  finished = true;
  if (dialogRef) { dialogRef.busy = false; dialogRef.stopping = false; }
  const sec = Math.max(1, elapsedSec());
  const cancelFlag = !!(r && (r.cancelled === true || (r.data && r.data.cancelled === true)));
  const stopMsg = String((r && r.error) || (r && r.data && r.data.error) || '');
  if (r && r.ok && !cancelFlag) {
    showExportResult(cfg, r.data || {}, sec);
    return true;
  }
  if (cancelFlag || stopMsg === '已停止生成' || (dialogRef && dialogRef.stopping && /已停止|已取消/.test(stopMsg))) {
    showExportCancelled(cfg, sec);
    return false;
  }
  showExportError(cfg, stopMsg || '导出失败', sec);
  return false;
}

function showExportCancelled(cfg, sec) {
  if (_exportDialog) _exportDialog.busy = false;
  showModal(`${exportHeadHtml(cfg, '⏹', '已停止生成')}
    <div class="alert info">已停止生成，没有保留半成品文件。</div>
    <div class="muted">已用时 ${sec} 秒。可以直接关闭，或重新开始导出。</div>
    <div class="toolbar export-actions"><div class="spacer"></div>
      <button class="btn" id="expClose">关闭</button>
      <button class="btn primary" id="expStart">开始导出</button>
    </div>`, { dismissable: true });
  $('#expClose').onclick = closeModal;
  $('#expStart').onclick = () => openExportDialog(cfg);
}

function showExportResult(cfg, data, sec) {
  const isDownload = cfg.kind === 'download';
  const filename = data.filename || '';
  const erIcon = isDownload ? '📦' : (cfg.kind === 'zip' ? '🗜️' : '📄');
  showModal(`${exportHeadHtml(cfg, '✅', cfg.resultTitle)}
    <div class="export-result">
      <div class="er-icon">${erIcon}</div>
      <div class="er-info">
        <div class="er-name">${esc(filename)}</div>
        <div class="er-meta">${exportFmtSize(data.size)} · 用时 ${sec} 秒</div>
        ${data.notice ? `<div class="alert warn" style="margin:8px 0 0">${esc(data.notice)}</div>` : ''}
        <div class="er-path">${isDownload
          ? `已保存到：${esc(data.path || '你选择的文件夹')}`
          : '保存位置：程序目录下的 outputs 文件夹；点「下载副本」可自选保存位置'}</div>
      </div>
    </div>
    <div id="expCopyBox" class="export-copy hidden"></div>
    <div class="toolbar export-actions"><div class="spacer"></div>
      ${isDownload
        ? `<button class="btn primary" id="expOpenFolder">📂 打开所在文件夹</button>`
        : `<button class="btn primary" id="expReveal">📂 打开文件位置</button>
           <button class="btn" id="expDownload">⬇️ 下载副本</button>`}
      <button class="btn" id="expAgain">↻ 再生成</button>
      <button class="btn" id="expClose">关闭</button>
    </div>
    <div class="export-recent">
      <div class="muted" style="margin-bottom:4px">最近导出</div>
      <div id="expRecent" class="muted">加载中…</div>
    </div>
    <div class="export-recent">
      <div class="muted" style="margin-bottom:4px">最近下载的副本</div>
      <div id="expDownloads" class="muted">加载中…</div>
    </div>`);
  $('#expClose').onclick = closeModal;
  $('#expAgain').onclick = () => openExportDialog(cfg);
  if ($('#expReveal')) {
    $('#expReveal').onclick = async () => {
      const r = await api('/api/outputs/reveal', { file: filename });
      if (!r.ok) toast(r.error || '打开文件位置失败', true);
    };
  }
  if ($('#expDownload')) {
    $('#expDownload').onclick = async () => {
      const restore = () => showExportResult(cfg, data, sec);
      const loc = await askSaveLocation(filename, restore);
      if (!loc) return;
      const r = await api('/api/outputs/download-copy', { file: filename, dir: loc.dir, name: loc.name });
      if (!r.ok) {
        restore();
        toast(r.error || '下载副本失败', true);
        return;
      }
      restore();
      renderExportCopy(r.data || {});
      loadDownloadRecent();
      toast('副本已保存到你选的文件夹', true);
    };
  }
  if ($('#expOpenFolder')) {
    $('#expOpenFolder').onclick = async () => {
      const path = data.path || '';
      const r = path
        ? await api('/api/file/reveal', { path })
        : await api('/api/downloads/open', {});
      if (!r.ok) toast(r.error || '打开所在文件夹失败', true);
    };
  }
  loadExportRecent();
  loadDownloadRecent();
}

// 下载副本成功后，把「副本在哪、怎么打开」直接放在结果页里，
// 不再让用户猜文件去了哪里。
function renderExportCopy(d) {
  const box = $('#expCopyBox');
  if (!box) return;
  box.classList.remove('hidden');
  box.innerHTML = `<div class="export-copy-title">✅ 已保存副本</div>
    <div class="export-copy-row">
      <button type="button" class="link-btn" id="expCopyOpen">${esc(d.filename || '')}</button>
      <span class="muted">${exportFmtSize(d.size)}</span>
    </div>
    <div class="export-copy-path">位置：${esc(d.path || '')}</div>
    <div class="toolbar" style="margin-top:8px"><div class="spacer"></div>
      <button class="btn sm" id="expCopyReveal">📍 定位副本</button>
    </div>`;
  $('#expCopyOpen').onclick = async () => {
    const r = await api('/api/file/open', { path: d.path || '' });
    if (!r.ok) toast(r.error || '打开文件失败', true);
  };
  $('#expCopyReveal').onclick = async () => {
    const r = await api('/api/file/reveal', { path: d.path || '' });
    if (!r.ok) toast(r.error || '打开文件位置失败', true);
  };
}

async function loadDownloadRecent() {
  const box = $('#expDownloads');
  if (!box) return;
  const r = await api('/api/downloads/list');
  if (!r.ok) {
    box.textContent = '读取下载记录失败：' + (r.error || '接口错误');
    return;
  }
  if (!Array.isArray(r.data) || !r.data.length) {
    box.textContent = '还没有下载过副本。';
    return;
  }
  box.innerHTML = r.data.slice(0, 5).map((f) => `<div class="export-recent-row">
    <button type="button" class="link-btn name" data-opendl="${esc(f.path)}" title="打开 ${esc(f.filename)}">${esc(f.filename)}</button>
    <span class="muted">${exportFmtSize(f.size)}</span>
    <button class="btn sm" data-reealdl="${esc(f.path)}">定位</button>
  </div>`).join('');
  box.querySelectorAll('[data-opendl]').forEach((btn) => {
    btn.onclick = async () => {
      const rr = await api('/api/file/open', { path: btn.dataset.opendl });
      if (!rr.ok) toast(rr.error || '打开文件失败', true);
    };
  });
  box.querySelectorAll('[data-reealdl]').forEach((btn) => {
    btn.onclick = async () => {
      const rr = await api('/api/file/reveal', { path: btn.dataset.reealdl });
      if (!rr.ok) toast(rr.error || '打开文件位置失败', true);
    };
  });
}

function showExportError(cfg, message, sec) {
  if (message === '已停止生成') { showExportCancelled(cfg, sec); return; }
  showModal(`${exportHeadHtml(cfg, '⚠️', cfg.errorTitle || cfg.title)}
    <div class="alert err">${esc(message)}</div>
    <div class="muted">已用时 ${sec} 秒。如需重试，点「重新生成」。</div>
    <div class="toolbar export-actions"><div class="spacer"></div>
      <button class="btn" id="expClose">关闭</button>
      <button class="btn primary" id="expRetry">↻ 重新生成</button>
    </div>`);
  $('#expClose').onclick = closeModal;
  $('#expRetry').onclick = () => openExportDialog(cfg);
}

async function loadExportRecent() {
  const box = $('#expRecent');
  if (!box) return;
  const r = await api('/api/outputs/list');
  if (!r.ok) {
    box.textContent = '读取导出记录失败：' + (r.error || '接口错误');
    return;
  }
  if (!Array.isArray(r.data) || !r.data.length) {
    box.textContent = '还没有导出记录。';
    return;
  }
  box.innerHTML = r.data.slice(0, 5).map((f) => `<div class="export-recent-row">
    <span class="name" title="${esc(f.filename)}">${esc(f.filename)}</span>
    <span class="muted">${exportFmtSize(f.size)}</span>
    <button class="btn sm" data-reveal="${esc(f.filename)}">打开位置</button>
  </div>`).join('');
  box.querySelectorAll('[data-reveal]').forEach((btn) => {
    btn.onclick = async () => {
      const rr = await api('/api/outputs/reveal', { file: btn.dataset.reveal });
      if (!rr.ok) toast(rr.error || '打开文件位置失败', true);
    };
  });
}

// 操作结果提示统一走右下角 toast（旧版 flash 在顶部居中、toast 在右下角，两套位置让用户找不到提示）。
function flash(msg, type) {
  return toast(msg, type === 'err');
}

// 居中的确认框。WebView2 会把原生 confirm() 画在窗口顶部横条上，所以统一用
// 页面内的浮层；独立于 #modalMask，编辑弹窗里再弹确认也不会把原弹窗冲掉。
function askConfirm(message, opts) {
  const o = opts || {};
  return new Promise((resolve) => {
    const mask = document.createElement('div');
    mask.className = 'confirm-mask';
    mask.setAttribute('role', 'dialog');
    mask.setAttribute('aria-modal', 'true');
    mask.innerHTML = `<div class="confirm-box">
      <div class="confirm-body">
        <h3>${esc(o.title || '请确认')}</h3>
        <div class="confirm-msg">${esc(message)}</div>
      </div>
      <div class="toolbar confirm-foot"><div class="spacer"></div>
        <button type="button" class="btn" data-no>${esc(o.cancelText || '取消')}</button>
        <button type="button" class="btn ${o.danger ? 'danger' : 'primary'}" data-yes>${esc(o.okText || '确定')}</button>
      </div></div>`;
    const done = (val) => { mask.remove(); resolve(val); };
    mask.querySelector('[data-no]').onclick = () => done(false);
    mask.querySelector('[data-yes]').onclick = () => done(true);
    mask.onclick = (e) => { if (e.target === mask) done(false); };
    document.body.appendChild(mask);
    // 危险操作默认聚焦「取消」，避免顺手回车直接删除。
    mask.querySelector(o.danger ? '[data-no]' : '[data-yes]').focus();
  });
}

function askPrompt(message, defaultValue, opts) {
  const o = opts || {};
  return new Promise((resolve) => {
    const mask = document.createElement('div');
    mask.className = 'confirm-mask';
    mask.setAttribute('role', 'dialog');
    mask.setAttribute('aria-modal', 'true');
    mask.innerHTML = `<div class="confirm-box">
      <div class="confirm-body">
        <h3>${esc(o.title || '请输入')}</h3>
        <div class="confirm-msg">${esc(message)}</div>
        <input class="inp" data-input value="${esc(defaultValue || '')}">
      </div>
      <div class="toolbar confirm-foot"><div class="spacer"></div>
        <button type="button" class="btn" data-no>取消</button>
        <button type="button" class="btn primary" data-yes>确定</button>
      </div></div>`;
    const input = mask.querySelector('[data-input]');
    const done = (ok) => { mask.remove(); resolve(ok ? input.value : null); };
    mask.querySelector('[data-no]').onclick = () => done(false);
    mask.querySelector('[data-yes]').onclick = () => done(true);
    // 输入类确认框不响应点遮罩：已经敲进去的内容不能因为误点旁边就整窗消失，
    // 只能明确点「取消 / 确定」。纯确认框（askConfirm）保留点遮罩=取消，便于快速放弃。
    input.onkeydown = (e) => { if (e.key === 'Enter') { e.preventDefault(); done(true); } };
    document.body.appendChild(mask);
    input.focus();
    if (input.select) input.select();
  });
}

async function showLog(date) {
  // 切日期会整窗重绘，先记住关键字过滤，重绘后恢复。
  const prevFilter = $('#logFilter') ? $('#logFilter').value : '';
  const qs = '?lines=1000' + (date ? `&date=${encodeURIComponent(date)}` : '');
  const r = await api('/api/log/tail' + qs);
  if (!r.ok) { toast(r.error || '读取日志失败', true); return; }
  const d = r.data || {};
  const dates = Array.isArray(d.dates) ? d.dates : [];
  showModal(`
    <h3>📜 运行日志</h3>
    <div class="alert info">按天记录保存、删除、导出、同步和接口访问。遇到问题可复制或打开文件夹，把当天日志发给维护人员。</div>
    <div class="card-row" style="gap:8px;flex-wrap:wrap;margin-bottom:10px">
      <select id="logDate" class="select" style="max-width:170px">
        <option value="">最近 1000 行</option>
        ${dates.map(x => `<option value="${esc(x)}" ${x === d.date ? 'selected' : ''}>${esc(x)}</option>`).join('')}
      </select>
      <input id="logFilter" class="inp" placeholder="过滤关键字：删除、项目名、ERROR…" style="flex:1;min-width:180px">
      <button class="btn sm" id="logCopy">复制</button>
      <button class="btn sm" id="logOpen">打开文件夹</button>
    </div>
    <textarea id="logText" class="inp" style="height:380px;font-size:12px;font-family:monospace" readonly>${esc(d.text || '')}</textarea>
    <div class="muted" id="logCount" style="margin-top:6px"></div>
    <div class="toolbar"><div class="spacer"></div>
      <button class="btn" data-close-modal>关闭</button></div>
  `);
  const ta = $('#logText');
  const count = $('#logCount');
  const original = d.text || '';
  const updateCount = () => {
    if (count) count.textContent = `共 ${ta.value ? ta.value.split('\n').length : 0} 行`;
  };
  updateCount();
  if (prevFilter) {
    $('#logFilter').value = prevFilter;
    const kw = prevFilter.trim().toLowerCase();
    ta.value = kw ? original.split('\n').filter((l) => textSearchMatch(l, kw)).join('\n') : original;
    updateCount();
  }
  $('#logFilter').oninput = (e) => {
    const kw = e.target.value.trim().toLowerCase();
    ta.value = kw
      ? original.split('\n').filter((l) => textSearchMatch(l, kw)).join('\n')
      : original;
    updateCount();
  };
  $('#logDate').onchange = (e) => showLog(e.target.value);
  $('#logCopy').onclick = async () => {
    try {
      await navigator.clipboard.writeText(ta.value);
      toast('日志已复制');
    } catch {
      // WebView2 个别情况下拒绝剪贴板权限，退回选区复制
      ta.removeAttribute('readonly');
      ta.select();
      document.execCommand('copy');
      ta.setAttribute('readonly', '');
      toast('日志已复制');
    }
  };
  $('#logOpen').onclick = async () => {
    const rr = await api('/api/log/open', {});
    if (!rr.ok) toast(rr.error || '打开文件夹失败', true);
  };
}

// 回收站：列出被删除的项目，可恢复或永久删除
async function showTrash() {
  const r = await api('/api/trash/list');
  if (!r.ok) { toast(r.error || '读取回收站失败', true); return; }
  // 后端 trash_list 返回 data 数组：[{ entry, name, deleted_at: null, files, bytes }]。
  const items = Array.isArray(r.data) ? r.data : [];
  const fmtSize = (b) => {
    const n = Math.max(0, Number(b) || 0);
    if (n < 1024) return Math.round(n) + ' B';
    if (n < 1048576) return (n / 1024).toFixed(1) + ' KB';
    if (n < 1073741824) return (n / 1048576).toFixed(1) + ' MB';
    return (n / 1073741824).toFixed(1) + ' GB';
  };
  const total = items.reduce((s, it) => s + (Number(it.bytes) || 0), 0);
  const totalFiles = items.reduce((s, it) => s + (Number(it.files) || 0), 0);
  const rows = items.length
    ? items.map((it) => {
      const timeText = it.deleted_at ? `删除于 ${esc(it.deleted_at)} · ` : '保留至手动清理 · ';
      return `
        <div class="trash-row" data-entry="${esc(it.entry)}">
          <div class="trash-main">
            <b>${esc(it.name || it.entry)}</b>
            <span class="muted">${timeText}${Number(it.files) || 0} 个文件 · ${fmtSize(it.bytes)}</span>
          </div>
          <button class="btn sm" data-restore="${esc(it.entry)}">恢复</button>
          <button class="btn sm danger" data-purge="${esc(it.entry)}">永久删除</button>
        </div>`;
    }).join('')
    : '<div class="muted" style="padding:14px 0">回收站是空的。</div>';

  showModal(`
    <h3>🗑️ 回收站</h3>
    <div class="alert info">删除项目只是在本机做已删除标记并从列表隐藏，文件仍留在原数据目录（不会搬走），点「恢复」即可原样放回继续使用。点「永久删除」才会真正删除磁盘上的照片文件，操作不可撤销。</div>
    ${items.length ? `<div class="muted" style="margin-bottom:10px">共 ${items.length} 个项目（${totalFiles} 个文件），占用 ${fmtSize(total)}</div>` : ''}
    <div class="trash-list">${rows}</div>
    <div class="toolbar"><div class="spacer"></div>
      <button class="btn" data-close-modal>关闭</button></div>
  `);

  document.querySelectorAll('[data-restore]').forEach((btn) => {
    btn.onclick = async () => {
      const entry = btn.dataset.restore;
      const row = btn.closest('.trash-row');
      const label = row ? row.querySelector('b').textContent : entry;
      if (!(await askConfirm(`恢复项目「${label}」？它会重新出现在项目列表里，原有记录和照片继续可用。`, { okText: '恢复' }))) return;
      btn.disabled = true;
      btn.textContent = '恢复中…';
      const res = await api('/api/trash/restore', { entry });
      if (!res.ok) {
        btn.disabled = false;
        btn.textContent = '恢复';
        toast(res.error || '恢复失败', true);
        return;
      }
      toast('已恢复');
      await reloadProjects();
      showTrash();
    };
  });

  document.querySelectorAll('[data-purge]').forEach((btn) => {
    btn.onclick = async () => {
      const entry = btn.dataset.purge;
      const row = btn.closest('.trash-row');
      const label = row ? row.querySelector('b').textContent : entry;
      if (!(await askConfirm(`永久删除「${label}」？\n\n这会永久删除磁盘上的照片文件释放空间，防复活标记会保留，操作不可撤销。\n如果还需要备份，请先关闭窗口到「备份与恢复」生成一份备份再删。`, { okText: '永久删除', danger: true }))) return;
      btn.disabled = true;
      btn.textContent = '删除中…';
      const res = await runTask(`永久删除「${label}」`, '/api/trash/purge',
        (task) => ({ entry, task }));
      if (!res.ok) {
        btn.disabled = false;
        btn.textContent = '永久删除';
        return;
      }
      toast('已永久删除照片文件');
      // 重新拉一次，保持列表与磁盘一致
      showTrash();
    };
  });
}
// 异常类型库（后端 /api/anomaly-types）目前没有任何录入界面实际使用，
// 只保留后端与数据文件兼容旧备份，前端不再提供入口，避免出现「能编辑但没用」的功能。

// ==================== 启动 ====================
async function reloadProjects() {
  let r = _earlyProjectsResp;
  _earlyProjectsResp = null;
  if (!r || !Array.isArray(r.data)) r = await api('/api/projects');
  S.projects = r.data || [];
  const sel = $('#projectSelect');
  sel.innerHTML = S.projects.map(p => `<option value="${esc(p)}" ${p === S.project ? 'selected' : ''}>${esc(p)}</option>`).join('');
  if (!S.projects.includes(S.project)) {
    S.project = S.projects[0] || '';
    S.tenantMonth = '';
    S.tenantDate = '';
    T = null;
  }
  sel.value = S.project;
  updateSidebarQr();
}

/// 侧边栏场所码：仅当当前项目名含「亳州学院」时显示（亳州学院南湖校区的数据）。
/// 其他项目一律隐藏。点图片弹窗放大查看（此弹窗允许点遮罩关闭，看图更顺手）。
function updateSidebarQr() {
  const box = document.getElementById('sidebarQr');
  if (!box) return;
  const show = /亳州学院/.test(String(S.project || ''));
  box.hidden = !show;
  if (!show) return;
  const btn = document.getElementById('sidebarQrBtn');
  if (btn && !btn._bound) {
    btn._bound = true;
    btn.onclick = () => {
      showModal(`<h3>消防安全场所码</h3>
        <div style="text-align:center"><img src="/project-qr.png" alt="亳州学院消防安全场所码" style="display:block;margin:0 auto;max-width:100%;max-height:calc(84vh - 170px);width:auto;height:auto;border-radius:8px"></div>
        <div class="muted" style="margin-top:14px;text-align:center;font-size:13px;font-weight:600;letter-spacing:.5px;color:var(--text-2)">消防安全场所码·亳州学院</div>
        <div class="toolbar" style="margin-top:14px"><div class="spacer"></div>
          <button type="button" class="btn" id="qrClose">关闭</button></div>`, { dismissable: true });
      $('#qrClose').onclick = closeModal;
    };
  }
}

// ==================== 登录 ====================
function showBootMask(text) {
  const mask = document.getElementById('bootMask');
  if (!mask) return;
  const label = mask.querySelector('.boot-mask-text');
  if (label) label.textContent = text || '正在启动工作台…';
  mask.classList.remove('hidden');
}

function hideBootMask() {
  const mask = document.getElementById('bootMask');
  if (mask) mask.classList.add('hidden');
}

// 本机免登录：不再有登录页。自动登录都恢复不了时，只显示一条可排查的错误，
// 不把用户挡在登录表单前面。
function showStartupError(msg) {
  hideBootMask();
  const app = document.getElementById('appRoot');
  const main = document.getElementById('main');
  if (app) app.hidden = false;
  if (main) {
    main.innerHTML = `<div class="alert err" style="max-width:560px;margin:40px auto">
      ${esc(msg || '无法自动进入工作台')}<br><br>
      请先把工作台完全关掉（任务栏右下角托盘图标 → 关闭）再重新打开。<br>
      如果还是进不去：可能是数据文件损坏，可以到「💾 备份与恢复」用最近的备份恢复；不确定怎么弄，就把 <code>data\\logs</code> 里当天的日志发给维护人员。
    </div>`;
  }
}

function showApp() {
  const app = document.getElementById('appRoot');
  if (app) app.hidden = false;
}

// ---------- 界面缩放（Ctrl + 滚轮 / Ctrl + 加减） ----------
// WebView2 自带的缩放没有百分比提示，用户不知道当前是几成。
// 这里自己接管，统一缩放根元素，并在右下角短暂显示当前百分比。
const ZOOM_KEY = 'wb_ui_zoom';
const ZOOM_MIN = 0.6;
const ZOOM_MAX = 2.0;
let _zoomTimer = null;
let _zoomLevel = 1;

function zoomBadge(text) {
  let el = document.getElementById('zoomBadge');
  if (!el) {
    el = document.createElement('div');
    el.id = 'zoomBadge';
    el.className = 'zoom-badge';
    document.body.appendChild(el);
  }
  el.textContent = text;
  el.classList.add('show');
  if (_zoomTimer) clearTimeout(_zoomTimer);
  _zoomTimer = setTimeout(() => el.classList.remove('show'), 1300);
}

function applyZoom(level, show) {
  const clamped = Math.min(ZOOM_MAX, Math.max(ZOOM_MIN, Math.round(level * 100) / 100));
  _zoomLevel = clamped;
  document.documentElement.style.zoom = clamped === 1 ? '' : String(clamped);
  try { localStorage.setItem(ZOOM_KEY, String(clamped)); } catch (e) { /* 本地存储被禁用时忽略 */ }
  const hint = document.getElementById('zoomHint');
  if (hint) hint.textContent = `本机运行 · 数据在本机 · 缩放 ${Math.round(clamped * 100)}%`;
  if (show) zoomBadge(`界面缩放 ${Math.round(clamped * 100)}%`);
}

function initZoom() {
  let saved = 1;
  try {
    const v = parseFloat(localStorage.getItem(ZOOM_KEY) || '1');
    if (Number.isFinite(v)) saved = v;
  } catch (e) { /* 忽略 */ }
  applyZoom(saved, false);

  window.addEventListener('wheel', (e) => {
    if (!e.ctrlKey) return;
    e.preventDefault();
    // 向上滚放大、向下滚缩小；每格 10%，按住不放也足够平滑。
    const step = e.deltaY < 0 ? 0.1 : -0.1;
    applyZoom(_zoomLevel + step, true);
  }, { passive: false });

  window.addEventListener('keydown', (e) => {
    if (!e.ctrlKey) return;
    if (e.key === '0') {
      e.preventDefault();
      applyZoom(1, true);
    } else if (e.key === '+' || e.key === '=') {
      e.preventDefault();
      applyZoom(_zoomLevel + 0.1, true);
    } else if (e.key === '-' || e.key === '_') {
      e.preventDefault();
      applyZoom(_zoomLevel - 0.1, true);
    }
  });
}


// 内置简明帮助：非专业用户不用去翻 USER-GUIDE.md 也能看懂第一步做什么。
function showHelp() {
  showModal(`
    <h3>❓ 使用帮助</h3>
    <div class="alert info">按下面的顺序用，数据只保存在本机，不用联网。</div>
    <ol style="line-height:2;padding-left:22px">
      <li><b>先建项目和楼栋</b>：基础信息管理 → 新建项目 → 加楼栋 → 点「编辑」勾选系统（决定导出报告内容）。</li>
      <li><b>录消防实测</b>：消防维保实测记录 → 新增楼栋实测 → 登记异常、传照片 → 保存。</li>
      <li><b>承租月检</b>：承租单位月检查 → 点该户「编辑」录入问题，粘贴或选择照片 → 点「保存本户」立即写入本机并自动同步。</li>
      <li><b>每日消防巡检</b>：按天看当天全部工作照片（本页上传 + 当天实测/月检自动汇集，重复照片自动跳过）；在此登记的隐患与隐患台账同步，这里只导出照片包，隐患请到隐患台账导出。</li>
      <li><b>看台账、销号</b>：隐患台账 → 填销号日期和整改人 → 可导出 Excel。</li>
      <li><b>导出报告</b>：在实测/承租页点导出，完成后可打开位置、下载副本。实测这边没录齐会先提醒缺哪几栋，可选「去补录」或「照样导出」。</li>
      <li><b>备份和换电脑</b>：备份与恢复 → 生成备份 zip；新电脑打开后 → 恢复备份。这一页还能看到数据目录在哪并一键打开；下面「② 恢复与维护」里的「🧹 数据体检」可列出历次测试留下的项目（只列不删，点了才进回收站）。</li>
      <li><b>多台电脑同步</b>：左下角自动同步默认开启，同一 WiFi 下自动发现并同步（不用手动点）；左下角状态条和左下方进度卡可查看进度/点「重试」，电脑连不上时本机照常使用、联网后自动补同步；异地网络可在同步详情里填一次虚拟 IP。</li>
    </ol>
    <p class="muted">详细手册见程序目录里的 USER-GUIDE.md；出问题可看「备份与恢复 → 运行日志」。</p>
    <div class="alert info" style="margin-top:10px">运行产生的下载、临时文件、窗口缓存都在程序目录里，不会写到系统下载/AppData/临时目录。需要桌面图标时，点下面按钮创建/更新。</div>
    <div class="toolbar">
      <button class="btn" id="helpShortcut" type="button">创建桌面快捷方式</button>
      <span class="spacer"></span>
      <button class="btn primary" id="helpClose">知道了</button>
    </div>
  `);
  const b = $('#helpClose');
  if (b) b.onclick = closeModal;
  const sc = $('#helpShortcut');
  if (sc) sc.onclick = async () => {
    sc.disabled = true;
    const r = await api('/api/shortcut/create', {});
    sc.disabled = false;
    if (r.ok) toast('桌面快捷方式已创建/更新');
    else toast(r.error || '创建桌面快捷方式失败', true);
  };
}

async function boot() {
  // ?page= 直达参数已在文件顶部统一解析，这里只负责接线和加载数据。
  document.querySelectorAll('.nav-item').forEach(el => {
    el.onclick = () => go(el.dataset.page);
    // 侧栏是 <a> 没有 href，原生 Tab 到不了；补上键盘可达与 Enter/空格激活。
    el.setAttribute('tabindex', '0');
    el.setAttribute('role', 'button');
    el.onkeydown = (ev) => {
      if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); el.click(); }
    };
  });
  const helpBtn = document.getElementById('helpBtn');
  if (helpBtn) helpBtn.onclick = showHelp;
  const themeBtn = document.getElementById('themeToggle');
  if (themeBtn) themeBtn.onclick = cycleThemeMode;
  updateThemeToggle();
  // 先确认会话有效，再加载业务数据。
  // 先确认会话有效，再加载业务数据。
  // 先确认会话有效，再加载业务数据。
  // 没有会话就本机自动登录（默认路径）；连自动登录都失败才回登录页。
  // 升级/重启后的头几秒，服务端可能还在迁移数据或刚绑定端口，
  // 这时请求会失败。以前只试一次就弹登录页，看起来像“更新后要重新登录、还卡住”。
  let ready = false;
  const bootDeadline = Date.now() + 12000;
  while (Date.now() < bootDeadline) {
    ready = await ensureSession();
    if (!ready) ready = await autoLogin();
    if (ready) break;
    await new Promise((r) => setTimeout(r, 400));
  }
  if (!ready) {
    showStartupError('工作台启动较慢，暂时无法自动进入');
    return;
  }
  // 会话有效（页面刷新或“记住密码”自动登录）时必须主动切到工作台。
  // 否则 index.html 默认显示的登录页会一直盖在已加载的数据上。
  showApp();
  $('#projectSelect').onchange = async (e) => {
    const val = e.target.value;
    if (val === S.project) { e.target.value = S.project; return; }
    if (!(await prepareRouteLeave({ verb: '切换项目' }))) {
      e.target.value = S.project;
      return;
    }
    S.project = val;
    // 切换项目时退出编辑态，避免把 A 项目的楼栋/记录带到 B 项目里保存
    S.editing = null;
    S.records = {};
    S.tenantMonth = '';
    S.tenantDate = '';
    T = null;
    L = null;
    saveState();
    updateSidebarQr();
    render();
  };
  // 项目列表（复用会话探测结果）、标准库、短语库、备注库全部并行拉取（替代原来 5 次串行往返），完成后立即渲染首屏。
  await Promise.all([
    reloadProjects(),
    (async () => {
      const std = await api('/api/standard');
      if (std.ok) {
        S.standard = std.data || {};
      } else {
        S.standard = {};
        if (!std.silent) toast('标准系统库读取失败：' + (std.error || '未知错误'), true);
      }
    })(),
    (async () => {
      const lib = await api('/api/tenant/library');
      if (lib.ok) applyTenantLibrary(lib.data);
    })(),
    (async () => {
      if (!NOTE_LIBRARY) {
        const nr = await api('/api/note/library');
        if (nr.ok && Array.isArray(nr.data)) NOTE_LIBRARY = nr.data;
      }
    })(),
  ]);
  await render();
  // 首屏已经画好，这时候才揭开启动遮罩：之前登录页会先闪一下。
  hideBootMask();
  // 浏览器真正空闲时后台预取一次台账到内存（一次性，不轮询），用户首次点「隐患台账」即可 0 等待直接呈现。
  const prewarmLedger = async () => {
    try {
      if (!S.project || L || S.page === 'ledger') return;
      const projAtStart = S.project;
      const r = await api('/api/ledger?slim=1&project=' + encodeURIComponent(projAtStart));
      if (r.ok && !L && S.project === projAtStart) {
        L = ledgerState(projAtStart, r.data);
        _ledgerFresh = true;
      }
    } catch (_) { /* 预取失败静默忽略，正常点进台账页会再拉 */ }
  };
  if (typeof window.requestIdleCallback === 'function') window.requestIdleCallback(() => { prewarmLedger(); }, { timeout: 3000 });
  else setTimeout(() => { prewarmLedger(); }, 1200);
  // 后台查更新（不阻塞）
  checkUpdate();
  initVersionBox();
  initSyncBar();
  initOverlayLayout();
  initZoom();
  // 定时自动检测新版本：只提醒，绝不自动升级。
  // 升级必须用户点「立即更新」确认，避免正在录入数据时被擅自重启、没来得及保存。
  setInterval(() => {
    if (S.page === 'login') return; // 未登录时不检测
    checkUpdate();
  }, 2 * 60 * 60 * 1000);
  // 服务存活检测：15 秒一次足够，窗口在后台时不检测，切回前台立刻补一次。
  setInterval(watchServer, 15000);
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) watchServer();
  });
}

// 检查更新是否正在进行，避免手动连点叠加请求。
let updateChecking = false;

/// 检查更新时的阶段进度：阶段 + 明细，而不是一条空转的进度条。
/// 网络查版本没有真实百分比，用阶段推进 + 明细把每一步交代清楚。
// 后端把联网查版本放到了后台线程（接口立即返回 checking=true）：
// 这里轮询到有结果为止，期间界面其它请求照常处理，不会转圈。
async function waitVersionCheck(maxMs) {
  const deadline = Date.now() + (maxMs || 30000);
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 800));
    try {
      const r = await fetch('/api/version?check=1', { headers: { 'X-Session': sessionToken() }, cache: 'no-store' });
      if (!r.ok) continue;
      const j = await r.json();
      if (j && j.data && !j.data.checking) return j;
    } catch (e) { /* 网络抖动继续等，超时按不可达处理 */ }
  }
  return null;
}

let _dismissedUpdateVersion = '';

// 非模态检查更新进度提示：放在右下角通知栈里，实时更新阶段/进度，不锁全屏鼠标、不清空已有提示。
function beginCheckUpdateToast() {
  const el = toast('正在检查更新…', false, { progress: true });
  if (!el) return null;
  const wrap = document.createElement('div');
  wrap.className = 'toast-progress-wrap';
  wrap.innerHTML = '<div class="toast-progress-bar"><i style="width:8%"></i></div><div class="toast-progress-sub">准备检查</div>';
  el.appendChild(wrap);
  const apiObj = {
    set(title, pct, sub) {
      if (!el.isConnected) return;
      const t = el.querySelector('.toast-msg');
      if (t && title) t.textContent = title;
      const i = el.querySelector('.toast-progress-bar i');
      if (i && typeof pct === 'number') i.style.width = Math.max(0, Math.min(100, pct)) + '%';
      const s = el.querySelector('.toast-progress-sub');
      if (s && sub !== undefined) s.textContent = sub;
    },
    close() {
      if (el.isConnected) removeToastItem(el, true);
    },
    finish(title, ok) {
      if (!el.isConnected) return;
      clearTimeout(el._timer);
      el._timer = null;
      el.classList.remove('sticky-item', 'progress-toast');
      if (!ok && !el.classList.contains('err')) {
        el.classList.add('err');
        const ico = document.createElement('span');
        ico.className = 'toast-err-ico';
        ico.textContent = '!';
        el.insertBefore(ico, el.firstChild);
      }
      const t = el.querySelector('.toast-msg');
      if (t) t.textContent = title;
      const w = el.querySelector('.toast-progress-wrap');
      if (w) w.remove();
      el._startedAt = Date.now();
      el._timer = setTimeout(() => removeToastItem(el), ok ? 3600 : 8000);
      layoutOverlays();
    },
  };
  return apiObj;
}

async function checkUpdate(manual) {
  const bar = $('#updateBar');
  if (updateChecking) {
    if (manual) toast('正在检查更新，请稍候…');
    return;
  }
  updateChecking = true;
  // 手动检查用右下角进度提示展示实时阶段；不再用 beginOperation 全屏锁死界面，也不隐藏已有 toast。
  const prog = manual ? beginCheckUpdateToast() : null;
  // 手动检查自动多试几次：办公楼网络/代理常有瞬时抖动，
  // 以前失败一次就提示“请稍后再试”，于是用户要反复点很多次。
  const attempts = manual ? 3 : 2;
  let lastReason = 'neterr';
  try {
    for (let i = 1; i <= attempts; i++) {
      if (i === 1) {
        if (prog) prog.set('正在检查更新…', 22, '正在查询线上最新版本');
      } else {
        if (prog) prog.set(`正在重试检查更新（${i}/${attempts}）…`, 22 + i * 8, `第 ${i} 次请求更新服务（共 ${attempts} 次）`);
        await new Promise((r) => setTimeout(r, i === 2 ? 1200 : 2500));
      }
      let v = null;
      let r = null;
      try {
        r = await fetch('/api/version?check=1', { headers: { 'X-Session': sessionToken() }, cache: 'no-store' });
      } catch (e) {
        lastReason = 'neterr';
        if (prog) prog.set('正在检查更新…', 30, '连接失败，准备自动重试');
        continue;
      }
      if (!r.ok) {
        lastReason = 'neterr';
        if (prog) prog.set('正在检查更新…', 30, '更新服务返回异常，准备自动重试');
        continue;
      }
      try { v = await r.json(); } catch (e) {
        lastReason = 'neterr';
        if (prog) prog.set('正在检查更新…', 30, '返回内容解析失败，准备自动重试');
        continue;
      }
      if (!v || !v.data) {
        lastReason = 'neterr';
        if (prog) prog.set('正在检查更新…', 30, '返回内容为空，准备自动重试');
        continue;
      }
      if (v.data.checking) {
        // 联网检查在后台线程进行，接口已立即返回；轮询等结果，期间页面其它请求不受影响。
        if (prog) prog.set('正在检查更新…', 35, '已提交查询，等待线上版本返回…');
        v = await waitVersionCheck(manual ? 60000 : 30000);
        if (!v) {
          lastReason = 'unreachable';
          if (prog) prog.set('正在检查更新…', 35, '线上版本查询超时，准备自动重试');
          continue;
        }
      }
      const cur = v.data.current, latest = v.data.latest;
      if (prog) prog.set('已获取线上版本', 96, `当前 v${cur}，线上 v${latest || '未知'}`);
      if (v.data.update_configured === false) {
        if (bar) { bar.classList.add('hidden'); layoutOverlays(); }
        if (prog) prog.finish(`当前是本地构建版 v${cur}，不用管更新，不影响使用`, true);
        else if (manual) toast('当前是本地构建版 v' + cur + '，不用管更新，不影响使用');
        return;
      }
      if (v.data.update_reachable === false) {
        lastReason = 'unreachable';
        if (prog) prog.set('正在检查更新…', 35, '暂时连不上更新服务，准备自动重试');
        continue;
      }
      if (latest && latest !== cur) {
        if (bar) {
          bar.classList.remove('hidden');
          bar.innerHTML = `<div class="update-bar-row">
            <span class="update-bar-text">🎉 发现新版本 v${esc(latest)}（当前 v${esc(cur)}）</span>
            <span class="spacer"></span>
            <button class="btn sm primary" type="button" id="goUpdate">立即更新</button>
            <button class="toast-close" type="button" id="dismissUpdateBar" title="稍后提醒" aria-label="关闭更新提示">×</button>
          </div>`;
          const btn = $('#goUpdate');
          if (btn) btn.onclick = doUpdate;
          const dismiss = $('#dismissUpdateBar');
          if (dismiss) dismiss.onclick = () => {
            bar.classList.add('hidden');
            _dismissedUpdateVersion = latest;
            layoutOverlays();
          };
          layoutOverlays();
        }
        if (prog) prog.finish(`发现新版本 v${latest}（当前 v${cur}），可点右下角提示更新`, true);
        // 同一版本被用户手动关掉更新条后，后台 2 小时轮询不再反复弹同一提醒。
        if (!manual && bar && _dismissedUpdateVersion === latest) {
          bar.classList.add('hidden');
          layoutOverlays();
        } else if (manual) {
          _dismissedUpdateVersion = '';
        }
      } else {
        if (bar) { bar.classList.add('hidden'); layoutOverlays(); }
        if (prog) prog.finish('已是最新版本 v' + cur, true);
        else if (manual) toast('已是最新版本 v' + cur);
      }
      return;
    }
    // 所有尝试都失败：只把这一条进度提示变为失败结果，不再重复弹第二条错误 toast。
    const failMsg = lastReason === 'unreachable'
      ? `检查更新失败：未能连接更新服务（已自动重试 ${attempts - 1} 次），请稍后再试`
      : '检查更新失败：无法连接更新服务，请稍后再试';
    if (prog) prog.finish(failMsg, false);
    else if (manual) toast(failMsg, true);
    // 自动/后台检查失败保持静默（不弹常驻横幅），断网或未开代理不影响本机使用。
  } catch (e) {
    const msg = '检查更新失败：无法连接服务（' + ((e && e.message) || '网络异常') + '）';
    if (prog) prog.finish(msg, false);
    else if (manual) toast(msg, true);
  } finally {
    updateChecking = false;
  }
}

// 服务是否已关闭（托盘“彻底关闭”/进程退出时置为 true）。
// 声明必须在 doUpdate 之前：doUpdate 里的更新流程会主动置 true，
// 避免旧进程退出瞬间被 watchServer 误判成“工作台已关闭”而弹提示。
let serverGone = false;

// 更新失败时在右下角更新条给出原因与「重试」，直到用户关闭或更新成功，不用用户再回去找入口。
function showUpdateError(msg) {
  const bar = $('#updateBar');
  if (!bar) { toast(msg, true); return; }
  bar.classList.remove('hidden');
  bar.innerHTML = `<div class="update-bar-msg">⚠️ ${esc(msg)}</div>
    <div class="update-bar-btns"><span class="spacer"></span>
      <button class="btn sm primary" type="button" id="retryUpdate">重试更新</button>
      <button class="btn sm" type="button" id="closeUpdateErr">知道了</button>
    </div>`;
  const b = $('#retryUpdate');
  if (b) b.onclick = doUpdate;
  const c = $('#closeUpdateErr');
  if (c) c.onclick = () => { bar.classList.add('hidden'); layoutOverlays(); };
  layoutOverlays();
}

/// 轮询后端更新状态，把阶段、百分比、明细实时反映到进度卡上。
/// `/api/update/apply` 是同步阻塞的，前端只能靠这个接口看到“卡在哪一步”。
function startUpdateStatusPolling(op, onSnapshot) {
  let stopped = false;
  let lastDetailCount = 0;
  const tick = async () => {
    if (stopped) return;
    try {
      const r = await fetch('/api/update/status', { headers: { 'X-Session': sessionToken() }, cache: 'no-store' });
      if (r.ok) {
        const j = await r.json();
        const st = j && j.data;
        if (st) {
          op.set(st.phase || '正在更新', st.percent || 0);
          // 更新条也要跟着阶段走，否则一直停在「正在更新…」像卡死。
          const up = $('#upText');
          if (up) up.textContent = st.phase || '正在更新…';
          const details = Array.isArray(st.details) ? st.details : [];
          // 只把新增的明细追加进去，避免每次轮询重复刷屏。
          for (let i = lastDetailCount; i < details.length; i += 1) op.set(undefined, undefined, details[i]);
          lastDetailCount = details.length;
          if (typeof onSnapshot === 'function') onSnapshot(st);
        }
      }
    } catch (e) { /* 服务正在退出/重启时连不上，继续等 */ }
    if (!stopped) setTimeout(tick, 500);
  };
  tick();
  return () => { stopped = true; };
}

/// 更新前先停住自动同步，并等当前这一轮收尾（最多 60 秒）。
/// 同步是「每个文件写完整临时文件再改名」，所以停在哪一轮都不会留下半截
/// 文件；恢复后下一轮按清单只补缺的文件，等同于断点续传，不会产生垃圾碎片。
async function pauseSyncForUpdate(op) {
  try {
    await api('/api/sync2/pause', { paused: true });
  } catch (e) {
    return false; // 同步服务没起来：不影响更新
  }
  const started = Date.now();
  let ticks = 0;
  while (Date.now() - started < 60000) {
    const r = await api('/api/sync2/status');
    if (r.ok && !(r.data || {}).running) return true;
    ticks += 1;
    if (op && ticks % 4 === 0) {
      const sec = Math.round((Date.now() - started) / 1000);
      op.set('暂停自动同步', 5, `等当前一轮同步安全收尾（已等 ${sec} 秒）…`);
    }
    await new Promise((res) => setTimeout(res, 800));
  }
  // 超时也继续更新：文件级同步没有「写一半」的状态，下轮会接着补。
  return false;
}

/// 更新失败 / 取消 / 已是最新时恢复同步；成功重启后新进程本身就没有暂停标志。
async function resumeSyncAfterUpdate() {
  try {
    await api('/api/sync2/pause', { paused: false });
  } catch (e) { /* 服务正在退出或重启时忽略 */ }
}

// 自动更新：显示阶段与明细进度、锁住页面；升级时旧进程会退出，故改为轮询等待新版本起来
async function doUpdate() {
  const bar = $('#updateBar');
  if (!bar) return;
  // 进度统一放在居中进度卡里（含阶段、百分比、明细），更新条只留一句状态，
  // 免得两处进度互相打架。
  bar.classList.remove('hidden');
  bar.innerHTML = '<span id="upText">正在更新…</span>';

  const op = beginOperation('正在更新程序');
  let cancelledByUser = false;
  op.cancelText('已下载完成的文件会保留，下次更新自动复用', '取消下载');
  op.onCancel(async () => {
    cancelledByUser = true;
    try { await api('/api/update/cancel', {}); } catch (_) { /* 取消请求不抛 */ }
    setTimeout(async () => {
      op.done();
      await resumeSyncAfterUpdate();
      toast('已取消更新下载；已下载的部分已保留，下次更新直接复用');
    }, 300);
  });
  op.set('准备更新', 2, '正在启动更新流程');
  // 更新会替换 exe 并重启，先让自动同步安全停住，避免它同时写 data。
  op.set('暂停自动同步', 4, '正在等当前一轮同步收尾');
  await pauseSyncForUpdate(op);
  op.set('准备更新', 6, '同步已暂停，开始下载新版本');
  let finished = false;
  const stopPoll = startUpdateStatusPolling(op, (st) => {
    if (cancelledByUser) return;
    if (st.error && !finished) {
      finished = true;
      stopPoll();
      resumeSyncAfterUpdate();
      op.set('更新失败', 100, '✗ ' + st.error);
      setTimeout(() => { op.done(); showUpdateError(st.error); }, 900);
    }
  });
  try {
    const r = await fetch('/api/update/apply', { method: 'POST', headers: { 'X-Session': sessionToken() } });
    const j = await r.json().catch(() => ({ ok: false }));
    if (cancelledByUser) { stopPoll(); return; } // 用户主动取消：忽略后台返回，不再弹错误框
    if (!j.ok && !j.data) {
      finished = true;
      stopPoll();
      await resumeSyncAfterUpdate();
      op.done();
      showUpdateError(j.error || '更新失败');
      return;
    }
    if (!j.data || !j.data.restarting) {
      // 已是最新：不用重启
      finished = true;
      stopPoll();
      await resumeSyncAfterUpdate();
      op.set('已是最新版本', 100, `✓ 当前已是最新版本 v${j.data ? j.data.current : ''}`);
      setTimeout(() => op.done(), 800);
      toast('已是最新版本');
      return;
    }

    // 真的要升级：旧进程会立刻退出，exe 被替换后再由脚本拉起新版本。
    // 这段时间页面必然断开，所以改为主动轮询“新服务是否起来”。
    finished = true;
    stopPoll();
    op.set('正在重启并替换程序', 96, '✓ 新版本已下载并校验，正在重启程序');
    op.set('等待新版本启动', 97, '程序会自动重启；旧窗口关闭后也可手动重新打开');
    const latest = j.data.latest;
    // 主动断开服务存活探测，避免误报“工作台已关闭”
    serverGone = true;
    const started = Date.now();
    let waited = 0;
    const waitUp = setInterval(async () => {
      waited += 1;
      const sec = Math.round((Date.now() - started) / 1000);
      // 等待期间每几秒在明细里报一次等待时长，避免看起来卡住。
      if (waited % 6 === 0) op.set('等待新版本启动', 98, `已等待 ${sec} 秒，程序重启中…`);
      if (Date.now() - started > 180000) {
        clearInterval(waitUp);
        resumeSyncAfterUpdate();
        op.set('未能自动重连', 100, '✗ 更新完成但未能自动连上新版本');
        setTimeout(() => op.done(), 1200);
        toast('更新完成但未能自动重连，请重新打开工作台', true);
        return;
      }
      try {
        const vr = await fetch('/api/version', { cache: 'no-store' });
        if (vr.ok) {
          const vj = await vr.json();
          const now = vj && vj.data && vj.data.current;
          // 版本号变了说明新程序已起来
          if (now && latest && now === latest) {
            clearInterval(waitUp);
            op.set('更新完成', 100, `✓ 新版本 v${now} 已启动，正在刷新页面`);
            setTimeout(() => location.reload(), 600);
          }
        }
      } catch (e) { /* 服务还没起来，继续等 */ }
    }, 1500);
  } catch (e) {
    finished = true;
    stopPoll();
    if (cancelledByUser) return;
    await resumeSyncAfterUpdate();
    op.set('更新失败', 100, '✗ ' + (e.message || '未知错误'));
    setTimeout(() => op.done(), 900);
    showUpdateError('更新失败：' + e.message);
  }
}

// 服务被关闭时（托盘“彻底关闭”/进程退出），页面自动提示并关闭
// serverGone 已在 doUpdate 之前声明
async function watchServer() {
  if (serverGone || document.hidden || window._itmUpdateRestarting) return;
  try {
    const r = await fetch('/api/version', { headers: { 'X-Session': sessionToken() } });
    if (r.ok) return;
  } catch (e) { /* 连不上，视为已关闭 */ }
  serverGone = true;
  if (document.getElementById('serverGone')) return;
  const d = document.createElement('div');
  d.id = 'serverGone';
  d.className = 'server-gone';
  d.innerHTML = '<div class="server-gone-inner"><b>工作台已关闭</b><div class="muted" style="margin-top:8px">网页将在 3 秒后自动关闭，重新启动程序后再打开即可。</div></div>';
  document.body.appendChild(d);
  setTimeout(() => { try { window.close(); } catch (e) {} }, 3000);
}

// 侧边栏版本号 + 检查更新
function initVersionBox() {
  const box = document.getElementById('versionText');
  if (!box) return;
  // 版本号不硬编码，统一由后端 /api/version 回填，避免发版时漏改导致显示旧版本。
  box.innerHTML = '⚙️ 版本 <span id="verNum">…</span> · <button class="link-btn" id="checkUpdateBtn" style="font-size:12px">检查更新</button>';
  const b = document.getElementById('checkUpdateBtn');
  if (b) b.onclick = () => checkUpdate(true);
  fetch('/api/version', { headers: { 'X-Session': sessionToken() } })
    .then((r) => r.json())
    .then((j) => {
      const n = document.getElementById('verNum');
      if (n && j && j.data && j.data.current) n.textContent = j.data.current;
    })
    .catch(() => {});
}

// ---------- 左下角同步状态 + 底部悬浮同步进度 + 极简自动同步弹窗 ----------
let _syncBarTimer = null;
let _syncFastTimer = null;
let _syncBarVisibilityBound = false;
let _syncStatus = {};
let _syncHudWasRunning = false;
let _syncHudActive = false;
let _syncHudHideTimer = null;
let _syncDialogTimer = null;
let _syncProbeTimer = null;
let _syncDialogSeq = 0;
let _pendingSyncRefresh = false;
let _syncTickBusy = false;
let _lastSyncDataVersion = null;
let _syncDataDirty = false;

async function fetchSyncStatus() {
  try {
    const r = await api('/api/sync2/status');
    if (r && r.ok && r.data) return r.data;
  } catch (e) { /* 服务重启时忽略 */ }
  return null;
}

function stopSyncDialogTimers() {
  if (_syncDialogTimer) { clearInterval(_syncDialogTimer); _syncDialogTimer = null; }
  if (_syncProbeTimer) { clearInterval(_syncProbeTimer); _syncProbeTimer = null; }
  _syncDialogSeq += 1;
}

async function syncTickNow(force) {
  if (_syncTickBusy) return;
  if (!force && document.hidden) return;
  _syncTickBusy = true;
  try {
    const d = await fetchSyncStatus();
    if (d) {
      _syncStatus = d;
      renderSyncBar(d);
      handleSyncState(d);
      if ($('#syncDetailBody')) renderSyncDialog(d);
      else if (_syncDialogTimer || _syncProbeTimer) stopSyncDialogTimers();
    }
  } finally {
    _syncTickBusy = false;
  }
}

function initSyncBar() {
  const bar = $('#syncBar');
  if (!bar) return;
  bar.onclick = () => showSyncDetail();
  const toggle = $('#syncGlobalToggle');
  if (toggle) {
    toggle.onchange = () => applySyncEnabled(toggle.checked);
  }
  syncTickNow(true);
  if (_syncBarTimer) clearInterval(_syncBarTimer);
  _syncBarTimer = setInterval(() => syncTickNow(false), 1000);
  if (!_syncBarVisibilityBound) {
    _syncBarVisibilityBound = true;
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden) syncTickNow(true);
    });
  }
}

let _syncToggleBusy = false;
/// 任意界面都可点的同步开关：关闭立即暂停，打开立即恢复并同步。
async function applySyncEnabled(enabled) {
  if (_syncToggleBusy) return;
  _syncToggleBusy = true;
  const sideToggle = $('#syncGlobalToggle');
  const dlgToggle = $('#sdEnableToggle');
  if (sideToggle) sideToggle.disabled = true;
  if (dlgToggle) dlgToggle.disabled = true;
  try {
    const r = await api('/api/sync2/config/save', { enabled: !!enabled, auto_discover: true });
    if (!r.ok) {
      toast(r.error || '设置失败', true);
      if (sideToggle) sideToggle.checked = !enabled;
      if (dlgToggle) dlgToggle.checked = !enabled;
      syncTickNow(true);
      return;
    }
    toast(enabled ? '自动同步已开启，正在恢复同步…' : '自动同步已关闭，已立即暂停同步');
    if (!enabled) {
      // 关闭后立即收起同步进度（不再等下一轮状态）。
      const hud = $('#syncHud');
      if (hud) hud.classList.add('hidden');
      _syncHudActive = false;
      _syncHudWasRunning = false;
      _syncHudMode = 'idle';
      _syncHudDismissed = false;
      _syncManualPendingSince = 0;
      if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }
      stopSyncFastPoll();
    }
    await syncTickNow(true);
  } finally {
    _syncToggleBusy = false;
    if (sideToggle) sideToggle.disabled = false;
    if (dlgToggle) dlgToggle.disabled = false;
  }
}

function renderSyncBar(d) {
  const dot = $('#syncDot');
  const text = $('#syncBarText');
  if (!dot || !text) return;
  // 侧边栏常驻开关状态与后端保持一致（任意界面都能看到/点击）。
  const sideToggle = $('#syncGlobalToggle');
  if (sideToggle && !_syncToggleBusy && sideToggle.checked !== !!d.enabled) {
    sideToggle.checked = !!d.enabled;
  }
  const sideLabel = $('#syncSwitchLabel');
  if (sideLabel) {
    const want = d.enabled ? '自动同步已开启' : '自动同步已关闭';
    if (sideLabel.textContent !== want) sideLabel.textContent = want;
  }
  const sideRow = $('#syncSwitchRow');
  if (sideRow) {
    const cls = 'sync-switch-row' + (d.enabled ? ' is-on' : ' is-off');
    if (sideRow.className !== cls) sideRow.className = cls;
  }
  let label;
  let cls = 'sync-dot';
  let barTitle = '点击查看同步详情';
  if (d.paused) {
    label = '同步已暂停（更新程序）';
    cls += ' wait';
  } else if (d.running && !d.connected) {
    // 还在 TCP 连接/握手阶段（尚未真正连上）：如实写「正在连接」，不冒充「同步中 4%」。
    label = `正在连接 ${d.peer_name || '对方电脑'}…`;
    cls += ' syncing';
    barTitle = `正在连接 ${d.peer_name || '对方电脑'}，尚未开始传输数据`;
  } else if (d.running) {
    label = d.indeterminate ? '同步中 · 正在向对方发送照片' : `同步中 ${d.percent || 0}% · ${d.phase || '同步中'}`;
    cls += ' syncing';
  } else if (!d.enabled) {
    label = '自动同步已关闭';
    cls += ' off';
  } else if (d.sync_failed && d.error_kind === 'security') {
    label = '同步被拒绝 · 点击查看';
    cls += ' error';
    barTitle = d.last_error || '安全校验未通过，点击查看原因';
  } else if ((d.online_count || 0) > 0) {
    // 实时在线状态优先于上一次会话遗留的 connect 失败标志（与「同步电脑」列表的在线状态保持一致）。
    label = `同步 · 在线 ${d.online_count} 台`;
    cls += ' ok';
    barTitle = d.sync_failed && d.last_error
      ? `当前有 ${d.online_count} 台局域网设备在线，会自动重试同步（上次连接提示：${d.last_error}）`
      : '设备在线，点击查看同步详情';
  } else if (d.sync_failed && d.error_kind === 'connect') {
    // 对端没开机/不在同一网络/未开启同步是常见网络状态，不用刺眼红灯吓唬用户。
    label = '等待对方上线 · 点击查看';
    cls += ' wait';
    barTitle = d.last_error || '暂时连不上对方电脑，会自动重试';
  } else if (d.sync_failed) {
    label = '同步失败 · 点击查看';
    cls += ' error';
    barTitle = d.last_error || '上次同步未完成，点击查看详情';
  } else if ((d.peer_count || 0) > 0) {
    label = '同步 · 等待其他电脑上线';
    cls += ' wait';
  } else {
    label = '自动同步 · 等待其他电脑';
    cls += ' wait';
  }
  if (dot.className !== cls) dot.className = cls;
  if (text.textContent !== label) text.textContent = label;
  const barEl = $('#syncBar');
  if (barEl && barEl.title !== barTitle) barEl.title = barTitle;
  // 待处理字段冲突提示：只在 d.conflicts > 0 时出现，点击打开同步详情里的冲突收件箱。
  let conflictLink = $('#syncConflictLink');
  if (!conflictLink) {
    const bar = $('#syncBar');
    if (bar && bar.parentElement) {
      conflictLink = document.createElement('button');
      conflictLink.type = 'button';
      conflictLink.id = 'syncConflictLink';
      conflictLink.className = 'sync-conflict-link hidden';
      conflictLink.onclick = (e) => { e.preventDefault(); e.stopPropagation(); showSyncDetail(); };
      bar.insertAdjacentElement('afterend', conflictLink);
    }
  }
  if (conflictLink) {
    const rawN = Number(d && d.conflicts);
    const n = Number.isFinite(rawN) && rawN > 0 ? Math.floor(rawN) : 0;
    conflictLink.classList.toggle('hidden', n <= 0);
    const labelText = n > 0 ? `${n} 条数据冲突待确认 ›` : '';
    if (conflictLink.textContent !== labelText) conflictLink.textContent = labelText;
  }
}

function startSyncFastPoll() {
  if (_syncFastTimer) return;
  _syncFastTimer = setInterval(() => { if (!document.hidden) syncTickNow(true); }, 250);
}

function stopSyncFastPoll() {
  if (_syncFastTimer) { clearInterval(_syncFastTimer); _syncFastTimer = null; }
}

// 同步提示统一规则（简洁、不打扰、绝不弹两次）：
// 1) 后台自动同步：只有本轮确有业务数据传输（d.has_work = true，后端按增量记录/差集照片字节判定）
//    才在屏幕最下方居中浮出一条轻量进度条；空核对、只握手不更新、对方来读本机数据一律全程静默。
// 2) 进度条鼠标穿透（pointer-events:none），不锁页面、不抢焦点；同一轮原地更新不重建，绝不重复弹出。
// 3) 用户手动点「立即同步 / 重试」：立即显示同一条底部轻量进度条；完成或「已是最新」短暂提示后自动消失；
//    仅手动触发的失败给出可点击的紧凑重试提示；后台自动同步失败绝不弹窗（侧栏状态条照常显示）。
function handleSyncState(d) {
  if (d && typeof d.data_version === 'number') {
    if (_lastSyncDataVersion === null) {
      _lastSyncDataVersion = d.data_version;
    } else if (d.data_version !== _lastSyncDataVersion) {
      _lastSyncDataVersion = d.data_version;
      _syncDataDirty = true;
    }
  }
  const running = !!(d && d.running && d.enabled && !d.paused);
  if (running) {
    const connected = !!d.connected;
    const user = !!d.user_initiated;
    if (!connected) {
      _syncManualPendingSince = 0;
      if (user) {
        // 手动发起的会话连接阶段如实显示「正在查找/连接」，后端没连上就不冒充传输进度。
        if (_syncHudMode === 'done') { /* 覆盖上一轮已结束提示 */ }
        if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }
        _syncHudWasRunning = true;
        showSyncHud(d);
        startSyncFastPoll();
      } else {
        // 后台自动连接/握手中：不弹任何进度提示。
        stopSyncFastPoll();
      }
    } else if (user) {
      if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }
      _syncManualPendingSince = 0;
      _syncHudWasRunning = true;
      _syncHudDismissed = false;
      showSyncHud(d);
      startSyncFastPoll();
    } else {
      // 后台自动同步已连上：只有确有真实业务数据在传才浮出底部轻条。
      if (d.has_work) {
        if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }
        _syncHudWasRunning = true;
        _syncHudAutoShown = true;
        showSyncHud(d);
        startSyncFastPoll();
      } else if (!_syncHudAutoShown) {
        stopSyncFastPoll();
      }
    }
  } else {
    stopSyncFastPoll();
    // 手动点「立即同步」后后端先做局域网广播发现（约 1.8s），这段时间 running=false 是查找中而非结束。
    if (_syncManualPendingSince) {
      if (Date.now() - _syncManualPendingSince < 5000) {
        if (_syncHudMode === 'running') startSyncFastPoll();
        return;
      }
      _syncManualPendingSince = 0;
      if (!_syncHudWasRunning) {
        _syncHudAutoShown = false;
        finishSyncHud({
          sync_failed: true, no_peer_found: true, error_kind: 'connect', user_initiated: true,
          last_error: '请确认另一台电脑已打开工作台、开启自动同步并连接同一网络',
          elapsed_ms: 0, peer_addr: '',
        });
        return;
      }
    }
    _syncHudDismissed = false;
    // 正在跟踪的会话结束：只收尾一次（隐藏进度条或切换短暂结果），不重复触发。
    if (_syncHudWasRunning || _syncHudMode === 'running') {
      _syncHudWasRunning = false;
      finishSyncHud(d);
    } else if (_syncHudMode === 'running') {
      // 手动点击后立即失败（没采到 running=true 那一帧）也要交代结果。
      finishSyncHud(d);
    }
  }
  // 一轮数据落库后统一刷新；有未保存编辑时延后刷新。
  if (_syncDataDirty && !d.running && !hasUnsavedWork() && !dailyTypingInProgress()) {
    _syncDataDirty = false;
    refreshAfterSync().catch(() => { _syncDataDirty = true; });
  }
}

let _syncHudMode = 'idle'; // 'idle' | 'running' | 'done' | 'error'
let _syncHudDismissed = false;
let _syncHudAutoShown = false;
let _syncManualPendingSince = 0;

function ensureSyncHud() {
  let hud = $('#syncHud');
  if (!hud) {
    hud = document.createElement('div');
    hud.id = 'syncHud';
    hud.className = 'sync-hud hidden';
    hud.innerHTML = `
      <button type="button" class="sync-hud-close" id="shClose" title="关闭提示" aria-label="关闭同步提示">×</button>
      <div class="sync-hud-line">
        <span class="sync-hud-title" id="shTitle">正在同步</span>
        <span class="sync-hud-sub" id="shSub">准备中…</span>
        <span class="sync-hud-pct" id="shPct">0%</span>
      </div>
      <div class="sync-progress-track"><i id="shBar" style="width:0%"></i></div>
      <div class="sync-hud-actions" id="shActions" hidden>
        <button type="button" class="btn sm" id="shDetailBtn">同步详情</button>
        <span class="spacer"></span>
        <button type="button" class="btn sm primary" id="shRetryBtn">重试</button>
      </div>`;
    document.body.appendChild(hud);
    $('#shClose').onclick = (e) => { e.stopPropagation(); hideSyncHudByUser(); };
    $('#shRetryBtn').onclick = async (e) => {
      e.stopPropagation();
      const addr = hud.dataset.retryAddr || '';
      retrySyncFromHud(addr);
    };
    $('#shDetailBtn').onclick = (e) => { e.stopPropagation(); showSyncDetail(); };
  }
  return hud;
}

function hideSyncHudByUser() {
  if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }
  const hud = $('#syncHud');
  if (hud) hud.classList.add('hidden');
  if (_syncHudMode === 'running') _syncHudDismissed = true;
  _syncHudMode = 'idle';
  _syncHudActive = false;
}

function syncSetText(sel, text) {
  const el = $(sel);
  if (el && el.textContent !== text) el.textContent = text;
}

function showSyncHud(d) {
  const hud = ensureSyncHud();
  // 已处于手动失败卡片展示中时，不被后台空跑的自动同步覆盖；后台真实数据传输才允许替换。
  if (_syncHudMode === 'error' && !d.user_initiated && !d.has_work) return;
  _syncHudMode = 'running';
  _syncHudActive = true;
  const connecting = !d.connected;
  hud.classList.remove('hidden', 'is-done', 'is-error');
  hud.classList.toggle('is-connecting', connecting);
  hud.classList.remove('is-interactive');
  const pct = Math.max(0, Math.min(100, Number(d.percent) || 0));
  const actions = $('#shActions');
  if (actions) actions.hidden = true;
  const closeBtn = $('#shClose');
  if (closeBtn) closeBtn.hidden = true;

  if (connecting) {
    syncSetText('#shTitle', '正在准备同步');
    syncSetText('#shSub', d._finding ? '正在查找附近电脑…' : '正在连接对方电脑…');
    syncSetText('#shPct', '');
  } else if (d.indeterminate) {
    syncSetText('#shTitle', '正在同步照片');
    syncSetText('#shSub', syncPhaseText(d));
    syncSetText('#shPct', '');
  } else {
    syncSetText('#shTitle', '正在同步');
    syncSetText('#shSub', syncPhaseText(d));
    syncSetText('#shPct', pct + '%');
  }
  const bar = $('#shBar');
  if (bar) bar.style.width = (connecting ? 100 : pct) + '%';
}

function syncFailCopy(d) {
  const kind = d.error_kind || '';
  const err = String(d.last_error || '');
  if (d.no_peer_found) {
    return { title: '暂未发现其他电脑', sub: err || '请确认另一台电脑已打开工作台并连接同一网络' };
  }
  if (kind === 'security') {
    return { title: '已拒绝同步（安全保护）', sub: err || '对方身份密钥发生变化，为保护数据未同步' };
  }
  if (kind === 'connect') {
    const peerOff = err.includes('未开启');
    const busy = err.includes('正在同步');
    return {
      title: '未能连上对方电脑',
      sub: (peerOff || busy) ? err : '对方可能未开机、不在同一网络或防火墙拦截，本机数据不受影响',
    };
  }
  return { title: '同步未完成', sub: err || '同步中途出错，可点击重试' };
}

async function retrySyncFromHud(addr) {
  const target = (addr && addr.includes(':')) ? addr : '';
  const hud = $('#syncHud');
  if (hud) hud.dataset.retryAddr = '';
  _syncHudDismissed = false;
  _syncManualPendingSince = target ? 0 : Date.now();
  _syncHudWasRunning = true;
  showSyncHud({
    running: true, connected: false, direction: 'out', user_initiated: true, _finding: !target,
  });
  startSyncFastPoll();
  const r = await api('/api/sync2/run', target ? { addr: target } : {});
  if (!r.ok) {
    _syncManualPendingSince = 0;
    _syncHudWasRunning = false;
    finishSyncHud({ sync_failed: true, error_kind: 'connect', last_error: r.error || '启动同步失败', user_initiated: true });
    return;
  }
  syncTickNow(true);
}

function finishSyncHud(d) {
  const hud = ensureSyncHud();
  _syncHudWasRunning = false;
  _syncHudAutoShown = false;
  if (_syncHudHideTimer) { clearTimeout(_syncHudHideTimer); _syncHudHideTimer = null; }

  const hideNow = () => {
    hud.classList.add('hidden');
    _syncHudMode = 'idle';
    _syncHudActive = false;
  };
  // 用户主动关闭同步开关/暂停：安静收起。
  if (d.cancelled || (!d.enabled && !d.sync_failed) || d.paused) {
    hideNow();
    return;
  }

  const failed = !!d.sync_failed;
  const user = !!d.user_initiated;
  const changed = !!d.data_changed;

  if (!user) {
    // 后台自动同步结束：失败静默；无新数据静默收起；只有收到了对端新数据才短暂亮 1.5 秒轻提示。
    if (failed || _syncHudMode === 'error') {
      if (failed) hideNow();
      return;
    }
    if (!changed) {
      hideNow();
      return;
    }
  }

  hud.classList.remove('hidden', 'is-connecting');
  hud.classList.toggle('is-error', failed);
  hud.classList.toggle('is-done', !failed);
  const bar = $('#shBar');
  if (bar) bar.style.width = failed ? Math.max(8, Number(d.percent) || 12) + '%' : '100%';
  const actions = $('#shActions');
  const closeBtn = $('#shClose');

  if (failed) {
    // 只有手动触发的失败才允许停在这里（带重试按钮），避免后台网络抖动反复弹窗。
    if (!user) { hideNow(); return; }
    _syncHudMode = 'error';
    hud.classList.add('is-interactive');
    const copy = syncFailCopy(d);
    syncSetText('#shTitle', copy.title);
    syncSetText('#shSub', copy.sub);
    syncSetText('#shPct', '');
    hud.dataset.retryAddr = String(d.peer_addr || '');
    if (actions) actions.hidden = false;
    if (closeBtn) closeBtn.hidden = false;
  } else {
    _syncHudMode = 'done';
    hud.classList.remove('is-interactive');
    if (actions) actions.hidden = true;
    if (closeBtn) closeBtn.hidden = true;
    syncSetText('#shTitle', user ? (changed ? '同步完成' : '数据已是最新') : '已收到新数据');
    syncSetText('#shSub', changed ? '新数据已同步到本机' : '两台电脑内容一致，无需传输');
    syncSetText('#shPct', '');
    const stayMs = user ? (changed ? 2000 : 1800) : 1500;
    _syncHudHideTimer = setTimeout(() => {
      _syncHudHideTimer = null;
      if (_syncHudMode !== 'done') return;
      hideNow();
    }, stayMs);
  }
  if ($('#syncDetailBody')) loadSyncHistory();
}

async function refreshAfterSync() {
  if (hasUnsavedWork()) {
    _pendingSyncRefresh = true;
    toast('已收到同步的新数据；保存或关闭当前编辑后会自动刷新');
    return;
  }
  _pendingSyncRefresh = false;
  try { await reloadProjects(); } catch (e) { /* 忽略 */ }
  if (S.page === 'login') return;
  await render();
}

// ---------- 同步弹窗（开箱即用：没有发现/连接/确认/勾选步骤） ----------
async function showSyncDetail() {
  stopSyncDialogTimers();
  const seq = ++_syncDialogSeq;
  const d = (await fetchSyncStatus()) || {};
  if (seq !== _syncDialogSeq) return;
  _syncStatus = d;
  const addrs = Array.isArray(d.manual_peers) ? d.manual_peers.join(' ') : '';
  showModal(`
    <div class="card-row" style="align-items:center">
      <h3 style="margin:0">🔄 自动同步</h3>
      <div class="spacer"></div>
      <span id="sdSummary" class="sync-summary" style="margin-top:0"></span>
    </div>
    <div class="muted" style="margin-top:4px" id="sdLocal"></div>
    <div class="alert warn" id="sdAlert" hidden style="margin-top:10px"></div>
    <div id="sdStatus" class="sync-status-card"></div>
    <div id="syncDetailBody">
      <div id="sdConflicts" hidden></div>
      <div id="sdDevices"></div>
      <div class="card" style="margin-top:12px">
        <div class="card-title">最近同步记录</div>
        <div class="sync-hist-list" id="sdHistory"><div class="muted">加载中…</div></div>
      </div>
    </div>
    <details class="sync-fold" style="margin-top:12px">
      <summary>跨网络连接（虚拟 IP）</summary>
      <div class="sd-remote-row" style="margin-top:8px">
        <input id="sdAddrs" class="inp" type="text" style="width:240px;min-width:0" placeholder="对方虚拟 IP，多个用逗号隔开" value="${esc(addrs)}">
        <button class="btn primary" id="sdConnect">添加并同步</button>
      </div>
      <div id="sdAddrResults" style="margin-top:8px"></div>
    </details>
    <div class="toolbar" style="margin-top:12px">
      <label class="check-item"><input type="checkbox" id="sdEnableToggle" ${d.enabled ? 'checked' : ''}><span>自动同步</span></label>
      <button class="btn" id="sdSync">立即同步</button>
      <span class="spacer"></span>
      <button class="btn" id="sdClose">关闭</button>
    </div>
  `);
  const closeBtn = $('#sdClose');
  if (closeBtn) closeBtn.onclick = () => { stopSyncDialogTimers(); closeModal(); };
  const connectBtn = $('#sdConnect');
  if (connectBtn) connectBtn.onclick = () => connectAddrsInDialog();
  const syncBtn = $('#sdSync');
  if (syncBtn) syncBtn.onclick = () => triggerSyncNow();
  const toggle = $('#sdEnableToggle');
  if (toggle) toggle.onchange = () => toggleSyncMaster(toggle.checked);

  // 冲突收件箱：每次打开重置上次已知状态计数，事件用委托绑定在常驻容器上，重绘列表不掉事件。
  _conflictItems = [];
  _conflictStatusCount = null;
  const conflictBox = $('#sdConflicts');
  if (conflictBox) {
    conflictBox.hidden = true;
    conflictBox.onclick = async (e) => {
      const refreshBtn = e.target && e.target.closest ? e.target.closest('#sdRefreshConflicts') : null;
      if (refreshBtn) {
        if (refreshBtn.disabled) return;
        refreshBtn.disabled = true;
        try { await loadConflicts(); } finally { refreshBtn.disabled = false; }
        return;
      }
      const btn = e.target && e.target.closest ? e.target.closest('[data-conflict-idx]') : null;
      if (!btn || btn.disabled) return;
      const item = _conflictItems[Number(btn.dataset.conflictIdx)];
      if (!item) return;
      const adopt = btn.dataset.conflictAdopt === '1';
      const card = btn.closest('.conflict-item');
      const cardBtns = card ? Array.from(card.querySelectorAll('button')) : [btn];
      cardBtns.forEach((b) => { b.disabled = true; });
      try {
        const r = await api('/api/conflict/resolve', {
          entity_id: item.entity_id,
          field: item.field,
          loser_device: item.loser_device,
          loser_seq: item.loser_seq,
          adopt,
        });
        if (!r || !r.ok) {
          cardBtns.forEach((b) => { b.disabled = false; });
          toast((r && r.error) || '处理冲突失败', true);
          return;
        }
        toast('已处理该冲突');
        _conflictItems = _conflictItems.filter((x) => !(String(x.entity_id) === String(item.entity_id)
          && String(x.field) === String(item.field)
          && String(x.loser_device) === String(item.loser_device)
          && Number(x.loser_seq) === Number(item.loser_seq)));
        renderConflictBox();
        syncTickNow(true);
      } catch (err) {
        cardBtns.forEach((b) => { b.disabled = false; });
        toast((err && err.message) || '处理冲突失败', true);
      }
    };
  }

  renderSyncDialog(d);
  loadSyncHistory();
  _syncDialogTimer = setInterval(() => {
    if (!document.hidden) syncTickNow(true);
  }, 1000);
  _syncProbeTimer = setInterval(() => {
    if (!document.hidden) probeSyncPeers();
  }, 5000);
  probeSyncPeers();
}

async function probeSyncPeers() {
  try {
    const r = await api('/api/sync2/peers/probe', {});
    if (r && r.ok && $('#syncDetailBody')) syncTickNow(true);
  } catch (e) { /* 页面关闭时忽略 */ }
}

let _syncHistExpanded = new Set();
let _syncHistEverRendered = false;
let _syncHistLastFetchMs = 0;

function syncHistFmtDur(ms) {
  const n = Number(ms) || 0;
  if (n <= 0) return '';
  if (n < 1000) return `${n} ms`;
  return syncFmtDuration(n / 1000);
}

function syncHistBytes(b) {
  const n = Number(b) || 0;
  if (n <= 0) return '0 B';
  return s2FmtBytes(n);
}

async function loadSyncHistory(force = true) {
  if (!$('#sdHistory')) return;
  const now = Date.now();
  if (!force && now - _syncHistLastFetchMs < 1500) return;
  _syncHistLastFetchMs = now;
  try {
    const hist = await api('/api/sync2/history');
    const box = $('#sdHistory');
    if (!box) return;
    const items = hist && hist.ok && Array.isArray(hist.data) ? hist.data.slice(0, 30) : [];
    if (!_syncHistEverRendered) {
      _syncHistEverRendered = true;
      if (items[0]) _syncHistExpanded.add(String(items[0].id || items[0].ts || '0'));
    }
    const html = syncHistHtml(items, _syncStatus || {});
    if (box.dataset.sig !== html) {
      box.dataset.sig = html;
      box.innerHTML = html;
      bindSyncHistToggles(box);
    }
  } catch (e) { /* 忽略 */ }
}

function bindSyncHistToggles(box) {
  box.querySelectorAll('[data-hist-toggle]').forEach((btn) => {
    btn.onclick = (e) => {
      e.preventDefault();
      e.stopPropagation();
      const id = String(btn.dataset.histToggle || '');
      const itemEl = btn.closest('.shx-item');
      if (!itemEl) return;
      const panel = itemEl.querySelector('.shx-detail');
      const isOpen = !!(panel && !panel.hidden);
      if (panel) panel.hidden = isOpen;
      if (isOpen) _syncHistExpanded.delete(id); else _syncHistExpanded.add(id);
      const count = Number(btn.dataset.histCount || 0);
      btn.textContent = isOpen ? `展开过程明细（${count} 条）▾` : '收起过程明细 ▴';
    };
  });
}

function syncHistHtml(items, status = {}) {
  if (!items.length) return '<div class="muted" style="padding:6px 0">还没有同步记录。两台电脑之间传过数据、手动点过「立即同步」或发生过同步失败时，这里会列出带时间、设备、收发数量和完整过程的明细。</div>';
  const deviceList = Array.isArray(status.computers) ? status.computers : [];
  const peerText = (it) => {
    const name = String(it.peer_name || it.peer || '').trim();
    const addr = String(it.peer_addr || '').trim();
    const host = addr ? addr.split(':')[0] : '';
    if (name && host && host !== name) return `${name}（${host}）`;
    return name || addr || '对方电脑';
  };
  return items.map((it, idx) => {
    // 兼容旧字段（kind 可能为 发送/接收/发送失败/安全拒绝）
    const kindRaw = String(it.kind || it.action || '');
    const statusKey = it.status || (kindRaw.includes('失败') ? 'error' : (kindRaw === '安全拒绝' ? 'security' : 'ok'));
    const statusMeta = statusKey === 'error'
      ? { label: '同步失败', pill: 'pill-bad', box: 'shx-error' }
      : statusKey === 'security'
        ? { label: '安全拒绝', pill: 'pill-bad', box: 'shx-error' }
        : statusKey === 'cancelled'
          ? { label: '已暂停/取消', pill: 'pill-muted', box: 'shx-cancel' }
          : { label: '同步完成', pill: 'pill-ok', box: 'shx-ok' };
    const id = String(it.id || `${it.ts || ''}-${idx}`);
    const isOpen = _syncHistExpanded.has(id);
    const dirText = it.direction === 'out' ? '本机 → 对方（本机发起）' : it.direction === 'in' ? '对方 → 本机（对方发起）' : '';
    const trig = it.user_initiated ? '手动同步' : '自动同步';
    const st = it.stats || {};
    const recordsIn = Number(st.records_in) || 0;
    const recordsOut = Number(st.records_out) || 0;
    const photosIn = Number(st.photos_in) || 0;
    const photosOut = Number(st.photos_out) || 0;
    const bytesIn = Number(st.bytes_in) || 0;
    const bytesOut = Number(st.bytes_out) || 0;
    const photosSkipped = Number(st.photos_skipped) || 0;
    const note = String(it.note || it.detail || '').trim();
    const errText = String(it.error || (statusKey === 'error' ? note : '')).trim();
    const details = Array.isArray(it.details) ? it.details.filter(Boolean) : [];
    const legacyItems = Array.isArray(it.items) ? it.items.filter(Boolean).map((x) => String(x)) : [];
    const detailCount = details.length || legacyItems.length;
    const timelineHtml = details.length
      ? `<ul class="shx-timeline">${details.map((d) => `<li>${esc(String(d))}</li>`).join('')}</ul>`
      : (legacyItems.length
        ? `<ul class="shx-timeline">${legacyItems.map((d) => `<li>${esc(d)}</li>`).join('')}</ul>`
        : '<div class="muted" style="font-size:12px">本次会话未产生更细的步骤日志（失败发生在连接建立前或立即结束）。</div>');
    return `<div class="shx-item ${statusMeta.box}">
      <div class="shx-head">
        <span class="pill ${statusMeta.pill}">${statusMeta.label}</span>
        ${dirText ? `<span class="shx-dir">${esc(dirText)}</span>` : ''}
        <b class="shx-peer" title="${esc(peerText(it))}">↔ ${esc(peerText(it))}</b>
        <span class="muted shx-trigger">${trig}</span>
        <span class="spacer"></span>
        <span class="shx-time">${esc(String(it.date_time || it.time || ''))}</span>
        ${it.duration_ms ? `<span class="muted shx-dur">用时 ${syncHistFmtDur(it.duration_ms)}</span>` : ''}
      </div>
      ${it.stats ? `<div class="shx-stats">
        <span class="shx-stat">记录：收 <b>${recordsIn}</b> / 发 <b>${recordsOut}</b> 条</span>
        <span class="shx-stat">照片：收 <b>${photosIn}</b> / 发 <b>${photosOut}</b> 张</span>
        ${(bytesIn > 0 || bytesOut > 0) ? `<span class="shx-stat">流量：↓ ${syncHistBytes(bytesIn)} / ↑ ${syncHistBytes(bytesOut)}</span>` : ''}
        ${photosSkipped > 0 ? `<span class="shx-stat shx-skip">未同步照片 ${photosSkipped} 张</span>` : ''}
      </div>` : ''}
      ${note ? `<div class="shx-note">${esc(note)}</div>` : ''}
      ${errText ? `<div class="shx-errline">原因：${esc(errText)}</div>` : ''}
      ${it.notice && it.notice !== errText ? `<div class="shx-notice muted">提示：${esc(String(it.notice))}</div>` : ''}
      <div class="shx-foot">
        <button type="button" class="btn sm shx-toggle" data-hist-toggle="${esc(id)}" data-hist-count="${detailCount}">${isOpen ? '收起过程明细 ▴' : `展开过程明细（${detailCount} 条）▾`}</button>
      </div>
      <div class="shx-detail"${isOpen ? '' : ' hidden'}>
        <div class="shx-kv muted">${esc([it.peer_addr ? `对端地址：${it.peer_addr}` : '', dirText ? `方向：${dirText}` : '', `触发：${trig}`].filter(Boolean).join(' ｜ '))}</div>
        ${timelineHtml}
      </div>
    </div>`;
  }).join('');
}

function syncDevicesHtml(d) {
  const computers = Array.isArray(d.computers) ? d.computers : [];
  const others = computers.filter((c) => !c.isSelf);
  const discovered = Array.isArray(d.discovered) ? d.discovered : [];
  const pairedIds = new Set(others.map((c) => c.device));
  const fresh = discovered.filter((p) => !pairedIds.has(p.device_id));
  const rows = [];
  others.forEach((c) => {
    const syncing = !!c.syncing || (d.running && d.peer_name && (c.name || '') === d.peer_name);
    const online = !!c.online || syncing;
    const tag = syncing ? '同步中' : (online ? (c.lanOnline ? '在线 · 局域网' : '在线 · 远程') : '离线');
    const tagCls = syncing ? 'pill-warn' : (online ? 'pill-ok' : 'pill-bad');
    const ips = [];
    if (c.lanAddr) ips.push('局域网 ' + c.lanAddr);
    if (c.remoteAddr) ips.push('远程 ' + c.remoteAddr);
    rows.push(`<div class="pc-row">
      <span class="pc-name" title="${esc(c.name || '')}">${esc(c.name || '未命名电脑')}</span>
      <span class="pill ${tagCls}">${tag}</span>
      <span class="pc-ip">${esc(ips.join(' · ') || '地址未知')}</span>
      <span class="pc-act"><button class="peer-del-btn" type="button" data-addr="${esc(c.device || '')}" title="只是从配对列表移除，不会删除任何数据">移除</button></span>
    </div>`);
  });
  fresh.forEach((p) => {
    rows.push(`<div class="pc-row pc-row-new">
      <span class="pc-name" title="${esc(p.name || '')}">${esc(p.name || '附近电脑')}</span>
      <span class="pill pill-muted">发现新电脑 · 自动连接</span>
      <span class="pc-ip">${esc(p.addr || '')}</span>
      <span class="pc-act"></span>
    </div>`);
  });
  const body = rows.length
    ? rows.join('')
    : '<div class="muted" style="padding:8px 0">还没有其他电脑：在另一台电脑打开工作台，连同一个 WiFi 或虚拟网络即可自动同步。</div>';
  return `<div class="card" style="margin-top:12px">
    <div class="card-row" style="align-items:baseline">
      <div class="card-title" style="margin:0">同步电脑（${others.length}）</div>
      <div class="spacer"></div>
      <div class="muted">在线 ${others.filter((c) => c.online).length} 台</div>
    </div>
    <div class="pc-row pc-head"><span>设备名称</span><span>状态</span><span>地址</span><span></span></div>
    ${body}
  </div>`;
}

function bindSyncDeviceRemove(box) {
  box.querySelectorAll('.peer-del-btn').forEach((btn) => {
    btn.onclick = async () => {
      const addr = String(btn.dataset.addr || '');
      if (!addr) return;
      const ok = await askConfirm(`移除这台已配对电脑？\n\n只是把它从配对列表里去掉，不会删除本机或对方的数据。以后在同一个网络下打开工作台会自动重新配对。`, { okText: '移除', danger: true });
      if (!ok) return;
      const r = await api('/api/sync2/peer/remove', { addr });
      if (!r.ok) { toast(r.error || '移除失败', true); return; }
      toast('已移除');
      syncTickNow(true);
    };
  });
}

let _conflictItems = [];
let _conflictStatusCount = null;
let _conflictLoading = false;
let _conflictLoadQueued = false;

function conflictDisplayValue(v) {
  if (v == null || v === '') return '（空）';
  if (typeof v === 'string') {
    const t = v.trim();
    if ((t.startsWith('{') && t.endsWith('}')) || (t.startsWith('[') && t.endsWith(']'))) {
      try { return JSON.stringify(JSON.parse(t)); } catch (_) { /* 不是 JSON 就按原文显示 */ }
    }
    return v;
  }
  try { return JSON.stringify(v); } catch (_) { return String(v); }
}

function conflictCardHtml(it, idx) {
  const isDel = it.field === 'deleted';
  const label = isDel ? '记录删除冲突' : String(it.field_label || it.field || '字段冲突');
  const key = String(it.entity_key || it.entity_id || '');
  const shortKey = key.length > 36 ? key.slice(0, 36) + '…' : key;
  const curVal = conflictDisplayValue(it.winner_value);
  const peerVal = conflictDisplayValue(it.loser_value);
  return `<div class="conflict-item">
    <div class="conflict-head">
      <b>${esc(label)}</b>
      <span class="muted conflict-key" title="${esc(key)}">${esc(shortKey)}</span>
    </div>
    ${isDel ? '<div class="muted conflict-tip">这条记录在一台电脑被删除、同时另一台电脑有修改：「恢复并保留修改」会恢复记录并采用并发修改；「保持删除」则维持删除。</div>' : ''}
    <div class="conflict-vals">
      <div class="conflict-val"><span class="muted">当前值</span><div>${esc(curVal)}</div></div>
      <div class="conflict-val"><span class="muted">对方值</span><div>${esc(peerVal)}</div></div>
    </div>
    <div class="conflict-ops">
      <button type="button" class="btn sm primary" data-conflict-adopt="1" data-conflict-idx="${idx}">${isDel ? '恢复并保留修改' : '采用对方值'}</button>
      <button type="button" class="btn sm" data-conflict-adopt="0" data-conflict-idx="${idx}">${isDel ? '保持删除' : '保留当前值'}</button>
    </div>
  </div>`;
}

function renderConflictBox() {
  const box = $('#sdConflicts');
  if (!box) return;
  if (!_conflictItems.length) {
    if (!box.hidden || box.innerHTML) {
      box.innerHTML = '';
      box.dataset.sig = '';
    }
    box.hidden = true;
    return;
  }
  const html = `<div class="card conflict-panel">
    <div class="card-row" style="align-items:center;margin-bottom:6px">
      <div class="card-title" style="margin:0">数据修改冲突（${_conflictItems.length}）</div>
      <div class="spacer"></div>
      <button type="button" class="btn sm" id="sdRefreshConflicts">刷新冲突</button>
    </div>
    <div class="conflict-list">${_conflictItems.map(conflictCardHtml).join('')}</div>
  </div>`;
  box.hidden = false;
  if (box.dataset.sig !== html) {
    box.dataset.sig = html;
    box.innerHTML = html;
  }
}

async function loadConflicts() {
  if (_conflictLoading) { _conflictLoadQueued = true; return; }
  _conflictLoading = true;
  try {
    const r = await api('/api/conflicts');
    if (r && r.ok && r.data) {
      _conflictItems = Array.isArray(r.data.items)
        ? r.data.items
        : (Array.isArray(r.data) ? r.data : []);
      renderConflictBox();
    }
  } finally {
    _conflictLoading = false;
    if (_conflictLoadQueued) {
      _conflictLoadQueued = false;
      loadConflicts();
    }
  }
}

function syncConflictsFromStatus(d) {
  if (!$('#sdConflicts')) return;
  const raw = Number(d && d.conflicts);
  const count = Number.isFinite(raw) && raw >= 0 ? Math.floor(raw) : 0;
  if (_conflictStatusCount === null || count !== _conflictStatusCount) {
    const first = _conflictStatusCount === null;
    _conflictStatusCount = count;
    // 首次打开或 d.conflicts 变化时才拉取；平时不每秒重拉、不闪用户正在点的按钮。
    if (first || count > 0 || _conflictItems.length) loadConflicts();
  }
}

function renderSyncDialog(d) {
  if (!$('#syncDetailBody')) return;
  syncConflictsFromStatus(d);
  const summary = $('#sdSummary');
  if (summary) {
    let bits;
    let cls = 'sync-summary';
    if (d.paused) { bits = '⏸ 已暂停'; cls += ' is-paused'; }
    else if (d.running) { bits = d.indeterminate ? '🔄 正在发送照片…' : `🔄 同步中 ${d.percent || 0}%`; cls += ' is-running'; }
    else if (!d.enabled) { bits = '未开启'; }
    else if (d.sync_failed && d.error_kind === 'security') { bits = '同步被拒绝'; cls += ' is-bad'; }
    else if ((d.online_count || 0) > 0) bits = `已连接 ${d.online_count} 台`;
    else if (d.sync_failed) { bits = '上次同步未成功'; cls += ' is-bad'; }
    else bits = '自动同步已开启';
    if (summary.textContent !== bits) summary.textContent = bits;
    if (summary.className !== cls) summary.className = cls;
  }
  const local = $('#sdLocal');
  if (local) {
    const ips = Array.isArray(d.local_ips) && d.local_ips.length ? d.local_ips.join(' / ') : '未获取到本机 IP';
    const text = `${d.name || '本机'} · ${ips}`;
    if (local.textContent !== text) local.textContent = text;
  }
  const alert = $('#sdAlert');
  if (alert) {
    const msg = d.server_failure || '';
    if (msg) { alert.textContent = msg; alert.style.display = ''; }
    else { alert.style.display = 'none'; }
  }
  const toggle = $('#sdEnableToggle');
  if (toggle && !_syncToggleBusy && toggle.checked !== !!d.enabled) toggle.checked = !!d.enabled;

  const statusBox = $('#sdStatus');
  if (statusBox) {
    let html;
    if (d.running && !d.connected) {
      html = `<div class="sync-mini-head"><b>正在连接 ${esc(d.peer_name || '对方电脑')}…</b><span>尚未开始传输数据</span></div>
        <div class="sync-progress-track is-indet" style="margin-top:8px"><i style="width:30%"></i></div>
        <div class="sync-mini-meta"><span>建立加密连接中</span><span>已用 ${syncFmtDurationMs(d.elapsed_ms)}</span></div>`;
    } else if (d.running) {
      const pct = Math.max(0, Math.min(100, Number(d.percent) || 0));
      if (d.indeterminate) {
        html = `<div class="sync-mini-head"><b>正在同步数据</b><span>${esc(syncPhaseText(d))}</span></div>
          <div class="sync-progress-track is-indet" style="margin-top:8px"><i style="width:35%"></i></div>
          <div class="sync-mini-meta"><span>正在发送照片</span><span>已用 ${syncFmtDurationMs(d.elapsed_ms)}</span><span>${esc(syncEtaText(d))}</span></div>`;
      } else {
        html = `<div class="sync-mini-head"><b>正在同步数据</b><span>${esc(syncPhaseText(d))}</span></div>
          <div class="sync-progress-track" style="margin-top:8px"><i style="width:${pct}%"></i></div>
          <div class="sync-mini-meta"><span>${pct}%</span><span>已用 ${syncFmtDurationMs(d.elapsed_ms)}</span><span>剩余 ${syncEtaText(d)}</span></div>`;
      }
    } else if (d.paused) {
      html = '<div class="alert info" style="margin:0">⏸ 已暂停：正在更新程序。更新完成或失败后会自动继续同步；已传完的数据不会重传。</div>';
    } else if (!d.enabled) {
      html = '<div class="muted">自动同步已关闭，本机数据仍安全保存在本地。打开开关后会自动发现附近电脑并双向同步。</div>';
    } else {
      const lines = [];
      lines.push('<div class="sync-auto-line"><b>✓ 自动同步已开启</b><span class="muted">打开软件后会自动发现附近电脑、自动配对并双向同步，不需要手动操作。</span></div>');
      if (d.last_sync) {
        lines.push(`<div class="muted">上次同步：${esc(d.last_sync_text || '刚刚')}</div>`);
      }
      if (d.last_result) {
        lines.push(`<div style="margin-top:4px">${esc(d.last_result)}</div>`);
      } else {
        lines.push('<div class="muted">还没有同步过；让另一台电脑打开工作台并连到同一个网络即可自动同步。</div>');
      }
      if (d.last_error) lines.push(`<div class="alert warn" style="margin:8px 0 0">上次失败：${esc(d.last_error)}</div>`);
      html = lines.join('');
    }
    if (statusBox.dataset.sig !== html) { statusBox.dataset.sig = html; statusBox.innerHTML = html; }
  }

  loadSyncHistory(false);
  const devBox = $('#sdDevices');
  if (devBox) {
    const html = syncDevicesHtml(d);
    if (devBox.dataset.sig !== html) {
      devBox.dataset.sig = html;
      devBox.innerHTML = html;
      bindSyncDeviceRemove(devBox);
    }
  }
}

async function triggerSyncNow() {
  // 用户手动点「立即同步」：立刻弹出连接态进度卡（左下角，不挡操作列），后续阶段由轮询实时接管。
  _syncHudDismissed = false;
  _syncManualPendingSince = Date.now();
  _syncHudWasRunning = true;
  showSyncHud({
    running: true, connected: false, direction: 'out', user_initiated: true, _finding: true,
    peer_name: '附近电脑', peer_addr: '', step: 1, elapsed_ms: 0,
    details: ['正在广播查找附近电脑…'],
  });
  startSyncFastPoll();
  const r = await api('/api/sync2/run', {});
  if (!r.ok) {
    _syncManualPendingSince = 0;
    _syncHudWasRunning = false;
    finishSyncHud({ sync_failed: true, error_kind: 'connect', last_error: r.error || '启动同步失败', user_initiated: true, elapsed_ms: 0, details: [] });
    return;
  }
  syncTickNow(true);
}

async function toggleSyncMaster(checked) {
  await applySyncEnabled(checked);
}

async function connectAddrsInDialog() {
  const box = $('#sdAddrs');
  const text = ((box && box.value) || '').trim();
  if (!text) { toast('请先填对方电脑的虚拟 IP', true); return; }
  const btn = $('#sdConnect');
  const out = $('#sdAddrResults');
  if (btn) { btn.disabled = true; btn.textContent = '正在添加…'; }
  try {
    const r = await api('/api/sync2/direct/connect-addrs', { addrs: text });
    if (!r.ok) {
      toast(r.error || '连接失败', true);
      if (out) out.innerHTML = '';
      return;
    }
    const d = r.data || {};
    if (box && Array.isArray(d.manual_peers)) box.value = d.manual_peers.join(', ');
    const rows = (d.results || []).map((x) => {
      const label = x.self ? '本机' : (x.ok ? '已添加' : '无效');
      const cls = x.self ? 'pill-muted' : (x.ok ? 'pill-ok' : 'pill-bad');
      const note = x.self ? '本机地址，已跳过' : (x.ok ? (x.note || '已加入自动同步') : (x.error || ''));
      return `<div class="sync-test-row">
        <span class="pill ${cls}">${label}</span>
        <b>${esc(x.addr)}</b>
        <span class="muted">${esc(note)}</span>
      </div>`;
    }).join('');
    if (out) out.innerHTML = rows || '<div class="muted">没有识别到地址</div>';
    if (d.ok_count) toast(`已加入自动同步，正在连接…`);
    else if (d.self_count) toast('已跳过本机地址');
    else toast('没有有效地址，请检查格式', true);
    syncTickNow(true);
  } catch (e) {
    toast('添加失败，请稍后重试', true);
  } finally {
    if (btn) { btn.disabled = false; btn.textContent = '添加并同步'; }
  }
}

// 关标签页/刷新前提示未保存的承租检查数据
// ==================== 全局拖拽上传总闸门与落点状态机 ====================
// 铁律：凡拖入窗口一律 preventDefault，绝不漏给 WebView2 默认「打开文件 / 弹新窗口看图片 / 导航走」行为。
// 所有落点判定、高亮胶囊、drop 分发集中在这一个状态机里完成（不用捕获 stopPropagation 截断元素监听）；
// 入口函数在事件触发时读取 window.handleDropForZone / window.snapshotDropEntries（由后加载的 ui-task-runners.js 提供）。
let _dropDragDepth = 0;
let _dropDragActive = false;
let _dropLastDragOverAt = 0;
let _dropHighlightEls = [];

function isFileDragEvent(e) {
  const dt = e && e.dataTransfer;
  if (!dt) return false;
  const types = Array.from(dt.types || []);
  if (types.indexOf('Files') >= 0) return true;
  if (dt.files && dt.files.length > 0) return true;
  const items = Array.from(dt.items || []);
  return items.length > 0 && items.some((it) => it && it.kind === 'file');
}
window.isFileDragEvent = isFileDragEvent;

function isDropOverlayVisible(el) {
  if (!el) return false;
  if (el.isConnected === false) return false;
  if (el.hidden === true) return false;
  if (el.classList && el.classList.contains('hidden')) return false;
  if (el.style && el.style.display === 'none') return false;
  return true;
}

function readDropAttr(el, dataKey, attrName) {
  if (!el) return '';
  if (el.dataset && el.dataset[dataKey] !== undefined) return String(el.dataset[dataKey]);
  return el.getAttribute ? String(el.getAttribute(attrName) || '') : '';
}

function isModalMaskOpenForDrop() {
  return isDropOverlayVisible(document.getElementById('modalMask'));
}

function findVisibleTenantEditorRoot() {
  if (!isModalMaskOpenForDrop()) return null;
  const root = document.getElementById('teEditorRoot');
  if (!isDropOverlayVisible(root)) return null;
  const box = document.getElementById('modalBox');
  if (box && typeof box.contains === 'function' && !box.contains(root)) return null;
  return root;
}

function hasBlockingTopOverlayForDrop() {
  const confirms = document.querySelectorAll ? Array.from(document.querySelectorAll('.confirm-mask') || []) : [];
  if (confirms.some((m) => isDropOverlayVisible(m))) return true;
  if (isDropOverlayVisible(document.getElementById('taskDetailMask'))) return true;
  if (isDropOverlayVisible(document.getElementById('photoLightboxMask'))) return true;
  if (isDropOverlayVisible(document.getElementById('dailyLinkMask'))) return true;
  if (isDropOverlayVisible(document.getElementById('wbProgressMask'))) return true;
  return false;
}

// 拖拽目标判定纯函数：返回 { zone: 'daily'|'fire'|'tenant'|'restore'|null, reason }
function resolveDropZone(targetEl) {
  const closeOverlayReason = '请先关闭当前弹窗或浮层，再把文件拖到上传区（本次未上传）';
  // 1. 上层遮挡浮层（确认框、任务中心、灯箱、每日选照片选择器、进度遮罩）优先于一切落点
  if (hasBlockingTopOverlayForDrop()) return { zone: null, reason: closeOverlayReason };

  const t = targetEl || null;
  const closest = (sel) => (t && typeof t.closest === 'function' ? t.closest(sel) : null);

  // 2. 普通业务弹窗 / 承租编辑弹窗开着时，绝不允许落到背景页面或背景恢复区
  if (isModalMaskOpenForDrop()) {
    const teRoot = findVisibleTenantEditorRoot();
    if (teRoot) {
      const hitRoot = closest('#teEditorRoot');
      if (hitRoot && hitRoot === teRoot) return { zone: 'tenant', reason: '' };
      return { zone: null, reason: '请把照片拖进当前承租编辑弹窗内（或先关闭弹窗），本次未上传' };
    }
    return { zone: null, reason: closeOverlayReason };
  }

  // 3. 备份 zip 拖入区（无遮挡、无业务弹窗盖住时才接受）
  if (closest('#dataRestoreDrop')) return { zone: 'restore', reason: '' };

  const curS = (typeof S !== 'undefined' && S) ? S : {};
  const mainEl = document.getElementById('main');
  const inMain = (el) => {
    if (!el) return false;
    if (!mainEl || typeof mainEl.contains !== 'function') return true;
    return el === mainEl || mainEl.contains(el);
  };

  // 4. 楼栋实测编辑页：必须落在照片上传虚线框 / .photo-uploader 内
  if (curS.page === 'fire' && curS.editing) {
    const fireDrop = document.getElementById('firePhotoDrop');
    if (isDropOverlayVisible(fireDrop)) {
      const hitDrop = closest('#firePhotoDrop');
      const hitUploader = closest('.photo-uploader');
      if ((hitDrop && inMain(hitDrop)) || (hitUploader && inMain(hitUploader))) return { zone: 'fire', reason: '' };
      return { zone: null, reason: '请拖到「现场照片」虚线框区域上传（本次文件未上传）' };
    }
  }

  // 5. 每日消防巡检页：必须落在「每日巡检照片」卡片 #dhUploadCard 内（下方隐患输入区不收）
  if (curS.page === 'daily') {
    const dhCard = document.getElementById('dhUploadCard');
    if (isDropOverlayVisible(dhCard)) {
      if (closest('#dhUploadCard')) return { zone: 'daily', reason: '' };
      return { zone: null, reason: '请把照片/视频拖到上方「每日巡检照片」卡片区域（本次未上传）' };
    }
  }

  return { zone: null, reason: '当前页面没有照片上传位置。请进入「楼栋实测编辑页」「承租检查弹窗」或「每日消防巡检」后再拖入（文件未上传，浏览器不会打开它）' };
}
window.resolveDropZone = resolveDropZone;

// drop 瞬间锁死的目标上下文快照（绝不读闭包旧 idx；承租按 owner project/month/tenant 快照身份）
function snapshotDropContextForZone(zone) {
  const curS = (typeof S !== 'undefined' && S) ? S : {};
  if (zone === 'daily') {
    const curD = (typeof D !== 'undefined') ? D : null;
    const date = (curD && curD.date) || curS.dailyDate || '';
    const project = curS.project || (curD && curD.project) || '';
    return { zone: 'daily', kind: 'daily', project, date, label: `${project} · 每日消防巡检 · ${date}` };
  }
  if (zone === 'fire') {
    const project = curS.project || '';
    const month = curS.month || '';
    const building = (curS.editing && curS.editing.building) || '';
    return { zone: 'fire', kind: 'fire', project, month, building, label: `${project} · ${building} · ${month} 实测` };
  }
  if (zone === 'tenant') {
    const root = findVisibleTenantEditorRoot();
    const project = readDropAttr(root, 'ownerProject', 'data-owner-project') || curS.project || '';
    const curT = (typeof T !== 'undefined') ? T : null;
    const month = readDropAttr(root, 'ownerMonth', 'data-owner-month') || (curT && curT.month) || '';
    const tenant = readDropAttr(root, 'ownerTenant', 'data-owner-tenant');
    return {
      zone: 'tenant', kind: 'tenant', project, month, tenant,
      editorInstance: readDropAttr(root, 'editorInstance', 'data-editor-instance'),
      label: `承租 ${tenant} · ${month}`,
    };
  }
  return { zone: String(zone || ''), label: '' };
}
window.snapshotDropContextForZone = snapshotDropContextForZone;

function getDropGuideBannerEl(create) {
  let el = document.getElementById('dropGuideBanner');
  if (!el && create && typeof document.createElement === 'function' && document.body) {
    el = document.createElement('div');
    el.id = 'dropGuideBanner';
    el.className = 'drop-guide-banner hidden';
    el.setAttribute('role', 'status');
    el.setAttribute('aria-live', 'polite');
    el.style.pointerEvents = 'none';
    el.style.zIndex = '12000';
    el.style.display = 'none';
    document.body.appendChild(el);
  }
  return el || null;
}

function clearDropZoneHighlights() {
  for (const el of _dropHighlightEls) {
    try { if (el && el.classList) el.classList.remove('drop-zone-over'); } catch (_) {}
  }
  _dropHighlightEls = [];
  if (document.querySelectorAll) {
    try {
      document.querySelectorAll('.drop-zone-over').forEach((el) => { if (el && el.classList) el.classList.remove('drop-zone-over'); });
    } catch (_) {}
  }
  const restoreDrop = document.getElementById('dataRestoreDrop');
  if (restoreDrop && restoreDrop.classList) restoreDrop.classList.remove('is-drag');
}

function clearDropDragVisuals() {
  _dropDragDepth = 0;
  _dropDragActive = false;
  clearDropZoneHighlights();
  const banner = getDropGuideBannerEl(false);
  if (banner) {
    banner.classList.remove('is-ok', 'is-warn');
    banner.classList.add('hidden');
    banner.style.display = 'none';
    banner._renderKey = '';
    banner._mode = '';
    banner.title = '';
  }
}
window.clearDropDragVisuals = clearDropDragVisuals;

function buildDropBannerInfo(zone, reason) {
  const curS = (typeof S !== 'undefined' && S) ? S : {};
  if (zone === 'daily') {
    const curD = (typeof D !== 'undefined') ? D : null;
    const project = curS.project || (curD && curD.project) || '';
    const date = (curD && curD.date) || curS.dailyDate || '';
    return {
      kind: 'ok', key: 'daily|' + project + '|' + date,
      mainHtml: '松手上传到：' + esc(project) + ' · 每日消防巡检 · <strong class="drop-guide-date">' + esc(date) + '</strong>',
      subText: '支持照片（JPG/PNG/BMP）与 MP4/MOV 视频，可拖整个文件夹',
      highlightEls: [document.getElementById('dhUploadCard')].filter(Boolean),
    };
  }
  if (zone === 'fire') {
    const project = curS.project || '';
    const month = curS.month || '';
    const building = (curS.editing && curS.editing.building) || '';
    const fd = document.getElementById('firePhotoDrop');
    const up = fd && fd.closest ? fd.closest('.photo-uploader') : null;
    return {
      kind: 'ok', key: 'fire|' + project + '|' + month + '|' + building,
      mainHtml: '松手上传到：' + esc(project) + ' · ' + esc(building) + ' · ' + esc(month) + ' 实测照片',
      subText: '仅收照片（JPG/PNG/BMP）；视频请去「每日消防巡检」页上传',
      highlightEls: up && up !== fd ? [fd, up] : [fd].filter(Boolean),
    };
  }
  if (zone === 'tenant') {
    const root = findVisibleTenantEditorRoot();
    const curT = (typeof T !== 'undefined') ? T : null;
    const tenant = readDropAttr(root, 'ownerTenant', 'data-owner-tenant');
    const month = readDropAttr(root, 'ownerMonth', 'data-owner-month') || (curT && curT.month) || '';
    const td = document.getElementById('teDrop');
    const up = td && td.closest ? td.closest('.photo-uploader') : null;
    return {
      kind: 'ok', key: 'tenant|' + tenant + '|' + month,
      mainHtml: '松手上传到承租：' + esc(tenant) + ' · ' + esc(month),
      subText: '仅收照片（JPG/PNG/BMP）；视频请去「每日消防巡检」页上传',
      highlightEls: up && up !== td ? [td, up].filter(Boolean) : [td].filter(Boolean),
    };
  }
  if (zone === 'restore') {
    return {
      kind: 'ok', key: 'restore',
      mainHtml: '松手恢复备份文件（仅支持 .zip 备份包）',
      subText: '单个备份包不超过 4GB；恢复前会先弹窗请你确认，不会直接覆盖数据',
      highlightEls: [document.getElementById('dataRestoreDrop')].filter(Boolean),
    };
  }
  return {
    kind: 'warn', key: 'warn|' + String(reason || '').slice(0, 16),
    mainHtml: '此位置不是照片上传区',
    subText: '拖到高亮虚线框内松手上传；当前位置松手不会上传',
    highlightEls: [],
  };
}

function renderDropDragVisual(targetEl) {
  const dz = resolveDropZone(targetEl);
  const info = buildDropBannerInfo(dz.zone, dz.reason);
  const banner = getDropGuideBannerEl(true);
  if (banner) {
    if (banner._renderKey !== info.key || banner._mode !== info.kind) {
      banner.classList.remove('is-ok', 'is-warn', 'hidden');
      banner.classList.add('drop-guide-banner', info.kind === 'ok' ? 'is-ok' : 'is-warn');
      banner.style.display = '';
      banner.innerHTML = '<div class="drop-guide-main">' + info.mainHtml + '</div><div class="drop-guide-sub">' + esc(info.subText) + '</div>';
      banner.title = dz.reason || '';
      banner._renderKey = info.key;
      banner._mode = info.kind;
    } else {
      banner.classList.remove('hidden');
      banner.style.display = '';
    }
  }
  const nextEls = info.highlightEls || [];
  const sameSet = nextEls.length === _dropHighlightEls.length && nextEls.every((el, i) => el === _dropHighlightEls[i]);
  if (!sameSet) {
    clearDropZoneHighlights();
    nextEls.forEach((el) => { if (el && el.classList) el.classList.add('drop-zone-over'); });
    _dropHighlightEls = nextEls.slice();
  }
}

document.addEventListener('dragenter', (e) => {
  e.preventDefault();
  if (!isFileDragEvent(e)) return;
  _dropDragDepth += 1;
  _dropDragActive = true;
  renderDropDragVisual(e.target);
});
document.addEventListener('dragover', (e) => {
  e.preventDefault();
  if (!isFileDragEvent(e)) return;
  _dropLastDragOverAt = Date.now();
  if (!_dropDragActive) { _dropDragActive = true; _dropDragDepth = Math.max(1, _dropDragDepth); }
  renderDropDragVisual(e.target);
});
document.addEventListener('dragleave', (e) => {
  if (!_dropDragActive) return;
  if (e.relatedTarget) {
    // 仍在窗口内部子元素之间移动时不清高亮（防子元素进出闪烁与计数错乱）
    if (typeof document.contains === 'function' && document.contains(e.relatedTarget)) return;
    _dropDragDepth = Math.max(0, _dropDragDepth - 1);
    if (_dropDragDepth <= 0) clearDropDragVisuals();
    return;
  }
  const x = Number(e.clientX), y = Number(e.clientY);
  const w = Number(window.innerWidth) || 0, h = Number(window.innerHeight) || 0;
  const outside = (Number.isFinite(x) && Number.isFinite(y)) && (x <= 0 || y <= 0 || (w > 0 && x >= w) || (h > 0 && y >= h));
  if (outside || Date.now() - _dropLastDragOverAt > 250) clearDropDragVisuals();
});
document.addEventListener('dragend', () => clearDropDragVisuals());
if (typeof window.addEventListener === 'function') {
  window.addEventListener('blur', () => clearDropDragVisuals());
}
document.addEventListener('visibilitychange', () => { if (document.hidden) clearDropDragVisuals(); });

document.addEventListener('drop', (e) => {
  e.preventDefault(); // 第一行永远拦截默认行为：任何分支都不允许浏览器打开文件或导航
  const dt = e.dataTransfer;
  const target = e.target;
  const fileDrag = isFileDragEvent(e);
  clearDropDragVisuals(); // drop 后计数、高亮、胶囊立即全部复位
  if (!fileDrag) return;

  const dz = resolveDropZone(target);
  if (!dz || !dz.zone) {
    const reason = (dz && dz.reason) || '当前位置不能上传文件（本次未上传）';
    // 使用固定 key 原地合并连续误投提示，不刷屏不连弹
    try { toast(reason, true, { duration: 4500, key: 'drop-zone-reject' }); } catch (_) {}
    return;
  }

  if (dz.zone === 'restore') {
    const filesSnap = Array.from((dt && dt.files) || []);
    Promise.resolve(handleRestoreZipDrop(filesSnap)).catch((err) => {
      toast('处理备份文件时出错：' + ((err && err.message) || err), true, { duration: 6000 });
    });
    return;
  }

  // 同步锁死目标快照与 entries 快照（在任何 await 之前！）
  const ctxSnap = snapshotDropContextForZone(dz.zone);
  const entriesSnapshot = (typeof window !== 'undefined' && typeof window.snapshotDropEntries === 'function')
    ? window.snapshotDropEntries(dt)
    : { entries: [], files: Array.from((dt && dt.files) || []), hasEntries: false };
  const fallbackFiles = Array.from((dt && dt.files) || []);
  const runner = (typeof window !== 'undefined') ? window.handleDropForZone : null;
  if (typeof runner !== 'function') {
    toast('上传组件尚未就绪，请稍后再试（本次文件未上传）', true, { duration: 5000 });
    return;
  }
  Promise.resolve(runner(dz.zone, ctxSnap, entriesSnapshot, fallbackFiles)).catch((err) => {
    toast('处理拖入文件时出错：' + ((err && err.message) || err), true, { duration: 7000 });
  });
});

// 备份 zip 预检纯函数：恰好 1 个、.zip 后缀、0 < size <= 4GB
function precheckRestoreZipFiles(fileList) {
  const files = Array.from(fileList || []);
  if (!files.length) return { ok: false, reason: '没有收到备份文件，请拖入 1 个 .zip 备份包' };
  if (files.length > 1) return { ok: false, reason: '请一次只拖入 1 个备份 zip 文件（本次未恢复）' };
  const f = files[0];
  const name = String((f && f.name) || '');
  if (!/\.zip$/i.test(name)) {
    return { ok: false, reason: '这里只接收 .zip 备份文件（日常照片/视频请拖到对应巡检页上传）' };
  }
  const size = Number(f && f.size) || 0;
  if (size <= 0) return { ok: false, reason: '备份 zip 是空文件（0 字节），可能未下载完整，本次未恢复' };
  if (size > 4 * 1024 * 1024 * 1024) return { ok: false, reason: '备份包超过 4GB 当前恢复上限，本次未恢复' };
  return { ok: true, file: f };
}
window.precheckRestoreZipFiles = precheckRestoreZipFiles;

// #dataRestoreDrop 拖入 zip 统一接管：预检通过后优先赋给原生 input.files 并触发 change 更新标签，
// 再直接调用与「开始恢复数据」按钮完全相同的 doRestoreFile（不依赖原生 input 默认 drop 行为）。
async function handleRestoreZipDrop(fileList) {
  const pre = precheckRestoreZipFiles(fileList);
  if (!pre.ok) {
    toast(pre.reason, true, { duration: 5500, key: 'restore-drop-precheck' });
    return { ok: false, reason: pre.reason };
  }
  const f = pre.file;
  const input = document.getElementById('dataRestoreFile');
  const btn = document.getElementById('dataRestoreBtn');
  const lbl = document.getElementById('dataRestoreFileLabel');
  const dropBox = document.getElementById('dataRestoreDrop');
  let assigned = false;
  if (input) {
    try {
      if (typeof DataTransfer !== 'undefined') {
        const dt = new DataTransfer();
        dt.items.add(f);
        input.files = dt.files;
        assigned = !!(input.files && input.files[0] === f);
      }
    } catch (_) { assigned = false; }
    try {
      if (typeof Event !== 'undefined' && input.dispatchEvent) input.dispatchEvent(new Event('change', { bubbles: true }));
    } catch (_) {}
  }
  if (dropBox && dropBox.classList) { dropBox.classList.remove('is-drag'); dropBox.classList.add('has-file'); }
  const sizeText = (typeof s2FmtBytes === 'function') ? s2FmtBytes(f.size) : ((f.size / 1048576).toFixed(1) + ' MB');
  if (lbl && (!assigned || String(lbl.textContent || '').indexOf(f.name) < 0)) {
    lbl.textContent = `已选择：${f.name}（${sizeText}）`;
  }
  toast(`已通过预检：${f.name}（${sizeText}），请确认后开始恢复`, false, { duration: 4000 });
  return doRestoreFile(f, input, btn);
}
window.handleRestoreZipDrop = handleRestoreZipDrop;

// 拖拽/外部上传完成后或撤销照片后，只刷新对应落点的照片墙 DOM（绝不重绘表单输入与未保存问题项标签）。
async function refreshDropTargetPhotosDom(zone, ctxSnap) {
  const ctx = ctxSnap || {};
  if (zone === 'daily') {
    if (typeof invalidateDailyVideoCovers === 'function') { try { invalidateDailyVideoCovers(); } catch (_) {} }
    const curS = (typeof S !== 'undefined' && S) ? S : null;
    const curD = (typeof D !== 'undefined') ? D : null;
    // 只有仍在同一项目同一日期的每日页才做页内刷新；跨页/跨日只弹结果汇总，不动新页面
    if (!curS || curS.page !== 'daily' || curS.project !== ctx.project || !curD || String(curD.date) !== String(ctx.date)) return false;
    if (typeof reloadDailyKeep === 'function') { await reloadDailyKeep(); return true; }
    return false;
  }
  if (zone === 'fire') {
    const curS = (typeof S !== 'undefined' && S) ? S : null;
    if (!curS || curS.page !== 'fire' || curS.project !== ctx.project || curS.month !== ctx.month
      || !curS.editing || curS.editing.building !== ctx.building) return false;
    if (typeof _fireEditorPhotoRefresh === 'function' && _fireEditorPhotoRefresh) {
      await _fireEditorPhotoRefresh();
      return true;
    }
    return false;
  }
  if (zone === 'tenant') {
    const curT = (typeof T !== 'undefined') ? T : null;
    if (!curT || curT.project !== ctx.project || curT.month !== ctx.month) return false;
    const idx = curT.rows ? curT.rows.findIndex((r) => r && r.name === ctx.tenant) : -1;
    if (idx < 0) return false;
    if (typeof syncTenantEditorPhotosFromDisk === 'function') {
      await syncTenantEditorPhotosFromDisk(idx);
    } else {
      const lr = await api(`/api/tenant/photos?project=${encodeURIComponent(ctx.project)}&month=${encodeURIComponent(ctx.month)}&tenant=${encodeURIComponent(ctx.tenant)}`);
      if (lr && lr.ok && Array.isArray(lr.data) && curT && curT.project === ctx.project && curT.month === ctx.month && curT.rows[idx]) {
        curT.rows[idx].rec._photos = lr.data;
      }
    }
    // await 之后再次核对当前项目/月与弹窗 owner，绝不把旧户照片画进新弹窗
    if (typeof T === 'undefined' || !T || T.project !== ctx.project || T.month !== ctx.month) return false;
    _photoCacheVersion = Date.now();
    if (typeof updateTenantRow === 'function' && T.rows[idx]) updateTenantRow(idx);
    const root = findVisibleTenantEditorRoot();
    if (!root) return false;
    if (readDropAttr(root, 'ownerProject', 'data-owner-project') !== String(ctx.project)
      || readDropAttr(root, 'ownerMonth', 'data-owner-month') !== String(ctx.month)
      || readDropAttr(root, 'ownerTenant', 'data-owner-tenant') !== String(ctx.tenant)) return false;
    if (typeof _tenantEditorPhotoRefresh === 'function' && _tenantEditorPhotoRefresh) {
      _tenantEditorPhotoRefresh(); // app.js 中已绑定为 renderPhotoWallOnly（只重绘 #tePhotoWrap）
      return true;
    }
    return false;
  }
  return false;
}
window.refreshDropTargetPhotosDom = refreshDropTargetPhotosDom;

// 外部（拖拽）实测照片上传完成汇总入口：安全局部刷新 #photoGrid + 带 expect_hash 的照片撤销汇总
async function refreshAfterExternalFireUpload(r, ctxSnap) {
  if (!r) return;
  const ctx = ctxSnap || {};
  _photoCacheVersion = Date.now();
  await refreshDropTargetPhotosDom('fire', ctx);
  notifyUploadResultSummary(r, {
    endpoint: '/api/photo/delete',
    isDaily: false,
    makeBaseBody: () => ({ project: ctx.project, month: ctx.month, building: ctx.building }),
    onAfterUndo: async () => { await refreshDropTargetPhotosDom('fire', ctx); },
  });
}
window.refreshAfterExternalFireUpload = refreshAfterExternalFireUpload;


window.addEventListener('beforeunload', (e) => {
  // 先把当前录入内容落草稿，即便用户选择离开也不白填。
  try { if (_activeDraftFlush) _activeDraftFlush(); } catch (_) { /* 忽略 */ }
  if ((T && T.dirty) || (S.page === 'fire' && S.editing && S.editorDirty)) {
    e.preventDefault();
    e.returnValue = '';
  }
});
// 切到后台（如直接关窗、系统睡眠）也立刻落一次草稿。
document.addEventListener('visibilitychange', () => {
  if (document.hidden && _activeDraftFlush) {
    try { _activeDraftFlush(); } catch (_) { /* 忽略 */ }
  }
});

boot().catch((e) => {
  // 启动过程中出现未处理异常时也要揭开遮罩，不能让用户卡在“正在启动”。
  hideBootMask();
  const main = $('#main');
  if (main) main.innerHTML = `<div class="alert err">启动失败：${esc(e && e.message ? e.message : e)}</div>`;
});
