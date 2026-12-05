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

// 7) 用户反馈：「…层」与「一楼/二楼」混写，后半句不能被错误继承成前一句的楼层
const case7 = '二层西侧南北走廊 2009室疏散指示灯具不亮、一楼东楼梯间楼层标识灯具不亮';
const out7 = splitTenantProblemInput(case7, { floor: '' });
check('楼层混写：拆成 2 条', out7.length === 2, out7);
check('前半句为 2F', out7[0] && out7[0].startsWith('2F'), out7);
check('后半句为 1F（不是被继承的 2F）', out7[1] && out7[1].startsWith('1F'), out7);

// 8) 「X楼」归一化边界：一楼/二楼/负一楼 转换正确，「X号楼」是楼栋编号不改
const out8 = splitTenantProblemInput('三楼走道应急灯不亮', { floor: '' });
check('三楼 -> 3F', out8[0] && out8[0].startsWith('3F'), out8);
const out9 = splitTenantProblemInput('负一楼库房堆放杂物', { floor: '' });
check('负一楼 -> B1', out9[0] && out9[0].startsWith('B1'), out9);
const out10 = splitTenantProblemInput('3号楼前灭火器过期', { floor: '' });
check('3号楼 不应改成 3F 号', out10[0] && out10[0].includes('3号楼') && !out10[0].includes('3F号'), out10);
const out11 = splitTenantProblemInput('两楼之间间距不足', { floor: '' });
check('两楼之间 不应改成 2F', out11[0] && out11[0].includes('两楼之间') && !out11[0].includes('2F'), out11);

// 9) 「X楼之间」里真正的楼层仍要转换，只有「两楼之间」这种数量词保留
const out12 = splitTenantProblemInput('二楼与三楼之间通道堵塞', { floor: '' });
check('二楼与三楼之间 -> 2F与3F之间', out12[0] && out12[0].includes('2F与3F之间'), out12);
const out13 = splitTenantProblemInput('三楼、四楼之间防火门缺失', { floor: '' });
check('三楼、四楼之间 -> 3F、4F之间', out13[0] && out13[0].includes('3F、4F之间'), out13);
const out14 = splitTenantProblemInput('5楼与7楼之间防火门损坏', { floor: '' });
check('5楼与7楼之间 -> 5F与7F之间', out14[0] && out14[0].includes('5F与7F之间'), out14);

console.log(`\nTOTAL PASS ${pass}  FAIL ${fail}`);
process.exit(fail ? 1 : 0);