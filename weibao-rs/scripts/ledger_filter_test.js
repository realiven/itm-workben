// 台账列筛选条件回归测试（WPS/Excel 式：文本比较 + 自定义两条件 与/或 + 日期比较 + 首字母）。
// 用法：node scripts/ledger_filter_test.js
const fs = require('fs');
const path = require('path');

global.window = global;
require(path.join(__dirname, '..', 'assets', 'pinyin.js'));

const appJs = fs.readFileSync(path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
const start = appJs.indexOf('function pinyinInitials');
const end = appJs.indexOf('function todayStr');
const matcher = new Function(
  appJs.slice(start, end) + '\nreturn { pinyinInitials, textSearchMatch };'
)();
global.pinyinInitials = matcher.pinyinInitials;
global.textSearchMatch = matcher.textSearchMatch;

// ledgerEmptyFilter 现是 const（= wtEmptyFilter 别名），且依赖同区的 wtEmptyFilter。
// 起点从 wtEmptyFilter 定义处取，切片才能包住它和后续几个 ledger 函数。
const fStart = appJs.indexOf('function wtEmptyFilter');
const fEnd = appJs.indexOf('function ledgerFilteredRows');
// 切片区间内夹着模块级的 `let L = null;`，会和下面注入的 L 形参重名冲突，先剔除。
const fSlice = appJs.slice(fStart, fEnd).replace(/^let L = null;\s*$/m, '');
const { ledgerEmptyFilter, ledgerMatchText, ledgerMatchCondition, ledgerFilterActive } = new Function(
  'pinyinInitials',
  'textSearchMatch',
  'L',
  fSlice +
    '\nreturn { ledgerEmptyFilter, ledgerMatchText, ledgerMatchCondition, ledgerFilterActive };'
)(matcher.pinyinInitials, matcher.textSearchMatch, { meta: {} });

let pass = 0;
let fail = 0;
function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else { fail++; console.log(`FAIL ${name} :: ${JSON.stringify(detail)}`); }
}

// 单条件
const f1 = Object.assign(ledgerEmptyFilter(), { op: 'contains', text: '电信' });
check('包含：原文命中', ledgerMatchText('中国电信', f1));
const f1b = Object.assign(ledgerEmptyFilter(), { op: 'contains', text: 'dx' });
check('包含：首字母命中', ledgerMatchText('中国电信', f1b));
const f1c = Object.assign(ledgerEmptyFilter(), { op: 'notContains', text: '电信' });
check('不包含', ledgerMatchText('移动通信', f1c) && !ledgerMatchText('中国电信', f1c));
const f1d = Object.assign(ledgerEmptyFilter(), { op: 'empty' });
check('为空', ledgerMatchText('', f1d) && !ledgerMatchText('x', f1d));
const f1e = Object.assign(ledgerEmptyFilter(), { op: 'notEmpty' });
check('不为空', ledgerMatchText('x', f1e) && !ledgerMatchText('', f1e));

// 日期比较
const dgt = Object.assign(ledgerEmptyFilter(), { op: 'gt', text: '2026-12-01' });
check('日期大于', ledgerMatchText('2026-12-04', dgt) && !ledgerMatchText('2026-11-30', dgt));
const dlte = Object.assign(ledgerEmptyFilter(), { op: 'lte', text: '2026-12-01' });
check('日期小于等于', ledgerMatchText('2026-12-01', dlte) && !ledgerMatchText('2026-12-02', dlte));

// 自定义两条件：与
const band = Object.assign(ledgerEmptyFilter(), { op: 'contains', text: '灭火器', op2: 'contains', text2: '过期', combine: 'and' });
check('自定义 与：都满足才命中', ledgerMatchText('灭火器过期', band) && !ledgerMatchText('灭火器损坏', band));
// 自定义两条件：或
const bor = Object.assign(ledgerEmptyFilter(), { op: 'contains', text: '灭火器', op2: 'contains', text2: '应急灯', combine: 'or' });
check('自定义 或：满足任一命中', ledgerMatchText('应急灯不亮', bor) && ledgerMatchText('灭火器过期', bor) && !ledgerMatchText('消火栓无水', bor));
// 第二条件为空但 op2 有值：视为不启用
check('第二条件未启用时不额外过滤', ledgerMatchText('任意', Object.assign(ledgerEmptyFilter(), { op: 'contains', text: '任', op2: 'contains', text2: '' })));

// 激活判定
check('仅填第二条件也算激活', ledgerFilterActive(Object.assign(ledgerEmptyFilter(), { op2: 'contains', text2: 'x' })));
check('全空不算激活', !ledgerFilterActive(ledgerEmptyFilter()));

console.log(`\nTOTAL PASS ${pass}  FAIL ${fail}`);
process.exit(fail ? 1 : 0);