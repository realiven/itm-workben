// 全局搜索匹配器回归测试（原文 + 拼音首字母，不区分大小写）。
// 用法：node scripts/search_match_test.js
const fs = require('fs');
const path = require('path');

global.window = global;
require(path.join(__dirname, '..', 'assets', 'pinyin.js'));

const appJs = fs.readFileSync(path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
const start = appJs.indexOf('function pinyinInitials');
const end = appJs.indexOf('function todayStr');
if (start < 0 || end < 0 || end <= start) {
  console.error('无法从 app.js 定位搜索匹配函数段');
  process.exit(1);
}
// eslint-disable-next-line no-new-func
const { pinyinInitials, textSearchMatch } = new Function(
  appJs.slice(start, end) + '\nreturn { pinyinInitials, textSearchMatch };'
)();

let pass = 0;
let fail = 0;
function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else { fail++; console.log(`FAIL ${name} :: ${JSON.stringify(detail)}`); }
}

check('电信首字母是 dx', pinyinInitials('电信') === 'dx', pinyinInitials('电信'));
check('搜 dx 命中电信', textSearchMatch('中国电信', 'dx'));
check('搜 DX 不区分大小写', textSearchMatch('中国电信', 'DX'));
check('搜 zgdx 命中中国电信', textSearchMatch('中国电信', 'zgdx'));
check('中文原文仍可搜索', textSearchMatch('中国电信', '电信'));
check('多关键词分别命中', textSearchMatch('中国电信营业厅', 'dx yyt'));
check('灭火器可用 mhq', textSearchMatch('灭火器过期', 'mhq'));
check('数字和字母保留', textSearchMatch('1#公寓', '1gy'));
check('不相关词不命中', !textSearchMatch('中国电信', 'abc'));
check('空关键词默认命中', textSearchMatch('任意内容', ''));

console.log(`\nTOTAL PASS ${pass}  FAIL ${fail}`);
process.exit(fail ? 1 : 0);