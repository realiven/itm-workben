// 拆分规则回归测试：从 assets/app.js 里抽出纯函数段，在 Node 里直接跑。
// 用法：node split_rule_test.js
const fs = require('fs');
const path = require('path');

const appJs = fs.readFileSync(path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
const start = appJs.indexOf('function cleanProblemText');
const end = appJs.indexOf('function tenantProblemPreviewHtml');
if (start < 0 || end < 0 || end <= start) {
  console.error('无法从 app.js 定位拆分函数段');
  process.exit(1);
}
// eslint-disable-next-line no-new-func
const splitTenantProblemInput = new Function(
  appJs.slice(start, end) + '\nreturn splitTenantProblemInput;'
)();

let pass = 0;
let fail = 0;
function check(name, cond, detail) {
  if (cond) {
    pass++;
    console.log(`PASS ${name}`);
  } else {
    fail++;
    console.log(`FAIL ${name} :: ${JSON.stringify(detail)}`);
  }
}

// 1) 用户反馈的原句：三个位置的灭火器，末尾共享「过期」
const case1 = '北走道消火栓内2具灭火器、北走道中间消火栓内1具灭火器、南走道中间1具灭火器过期';
const out1 = splitTenantProblemInput(case1, { floor: '' });
check('并列灭火器拆成 3 条', out1.length === 3, out1);
check('每条都带「过期」', out1.every((x) => x.includes('过期')), out1);
check('位置没有丢', out1[0].includes('北走道') && out1[1].includes('北走道中间') && out1[2].includes('南走道中间'), out1);

// 2) 共用谓语的裸名词片段：应合并成一条，而不是拆出「只有名词」的残句
const case2 = '后厨走道西头疏散指示灯具、安全出口灯具故障不点亮';
const out2 = splitTenantProblemInput(case2, { floor: '' });
check('共用谓语的并列合并为 1 条', out2.length === 1, out2);
check('合并后保留完整语义', out2[0].includes('疏散指示灯具') && out2[0].includes('故障不点亮'), out2);

// 3) 两条本来就各自完整的并列，不应被合并
const case3 = '一层西门安全出口灯具故障不点亮、东门缺少安全出口灯具';
const out3 = splitTenantProblemInput(case3, { floor: '' });
check('各自完整的并列拆成 2 条', out3.length === 2, out3);
check('第二条保留「缺少」', out3.some((x) => x.includes('缺少')), out3);

// 4) 只有谓语的残句并回上一条
const case4 = '灭火器过期已收走，未配置';
const out4 = splitTenantProblemInput(case4, { floor: '' });
check('谓语残句并回，仍是 1 条', out4.length === 1, out4);
check('保留「未配置」', out4[0].includes('未配置'), out4);

// 5) 楼层前缀继承仍然有效
const out5 = splitTenantProblemInput('1F西门安全出口灯具故障不点亮、东门缺少安全出口灯具', { floor: '' });
check('楼层继承：两条都带 1F', out5.every((x) => x.startsWith('1F')), out5);

// 6) QA-001 回归：B1 用「消防栓」（非标写法）+「破裂」也必须独立成条
const case6 = '3F 走廊灭火器压力不足、5F 安全出口指示灯不亮、B1 消防栓箱玻璃破裂';
const out6 = splitTenantProblemInput(case6, { floor: '' });
check('QA-001：3 个楼层拆成 3 条', out6.length === 3, out6);
check('QA-001：楼层分别识别为 3F/5F/B1',
  out6[0] && out6[0].startsWith('3F') && out6[1] && out6[1].startsWith('5F') && out6[2] && out6[2].startsWith('B1'), out6);
check('QA-001：B1 消火栓箱玻璃破裂保留完整', out6[2] && out6[2].includes('消防栓箱玻璃破裂'), out6);

console.log(`\nTOTAL PASS ${pass}  FAIL ${fail}`);
process.exit(fail ? 1 : 0);