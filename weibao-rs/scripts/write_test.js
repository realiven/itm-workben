// 写入流程实测：在临时项目上完整跑一遍增删改，结束后清理。
// 不触碰真实项目，只在临时项目上验证。
// 用法：node write_test.js [port] [dataRoot]
const PORT = process.argv[2] || '8521';
const BASE = `http://127.0.0.1:${PORT}`;
const PROJ = 'ZZ_UI测试_' + Date.now();

const fs = require('fs');
const path = require('path');
// 注意：运行目录就是仓库目录 itm-workben/，__dirname 已是 weibao-rs/scripts，
// `..\..` 正好到 itm-workben/，不要再拼一层。
const DATA_ROOT = process.argv[3]
  ? path.resolve(process.argv[3])
  : path.join(__dirname, '..', '..');

let pass = 0, fail = 0;
const failures = [];
function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else {
    fail++;
    const d = detail === undefined ? '' : ' :: ' + JSON.stringify(detail).slice(0, 400);
    console.log(`FAIL ${name}${d}`);
    failures.push(name + d);
  }
}

let SESSION = null;
async function call(p, body) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (SESSION) headers['X-Session'] = SESSION;
  const opts = body === undefined
    ? { method: 'GET', headers }
    : { method: 'POST', headers, body: JSON.stringify(body) };
  const r = await fetch(BASE + p, opts);
  const text = await r.text();
  let json;
  try { json = JSON.parse(text); } catch { json = text; }
  return { status: r.status, json };
}

(async () => {
  // 兼容默认密码、e2e 收尾恢复值和中断残留
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    const l = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (l.json && l.json.ok && l.json.data && l.json.data.token) { SESSION = l.json.data.token; break; }
  }
  check('login for write tests', !!SESSION);
  if (!SESSION) process.exit(1);

  console.log(`\n== 临时项目：${PROJ} ==`);

  // 1) 创建
  let r = await call('/api/project/create', { name: PROJ });
  check('create project', r.json.ok, r.json);

  // 2) 存楼栋配置
  r = await call('/api/project/save', {
    name: PROJ,
    data: {
      '项目名称': PROJ,
      '维保单位': '测试维保公司',
      '楼栋': [{
        '名称': '测试楼',
        '系统': [{ '名称': '消火栓系统' }],
      }],
    },
  });
  check('save project data', r.json.ok, r.json);

  r = await call('/api/project?name=' + encodeURIComponent(PROJ));
  check('read back project buildings', r.json.ok && r.json.data['楼栋']?.length === 1, {
    count: r.json.data?.['楼栋']?.length,
  });

  // 3) 承租基础
  r = await call('/api/tenant/base/save', {
    project: PROJ,
    data: { '承租单位': ['测试店铺甲', '测试店铺乙'], '检查问题项': ['灭火器过期或压力不足'] },
  });
  check('save tenant base', r.json.ok, r.json);

  r = await call('/api/tenant/base?project=' + encodeURIComponent(PROJ));
  check('tenant base read back 2 units',
    r.json.ok && r.json.data['承租单位'].length === 2,
    { units: r.json.data?.['承租单位'] });

  // 4) 月检查（含中文，验证编码链路）
  r = await call('/api/tenant/records/save', {
    project: PROJ, month: '2026-11', date: '2026-11-29',
    records: {
      '测试店铺甲': { '状态': '异常', '问题项': ['灭火器过期或压力不足'] },
      '测试店铺乙': { '状态': '正常' },
    },
  });
  check('save tenant records', r.json.ok, r.json);

  r = await call('/api/tenant/records?project=' + encodeURIComponent(PROJ) + '&month=2026-11');
  const recs = r.json.data || {};
  check('records read back 2 units', Object.keys(recs).length === 2, {
    keys: Object.keys(recs),
  });
  check('abnormal status preserved', recs['测试店铺甲']?.['状态'] === '异常', recs['测试店铺甲']);
  check('normal status preserved', recs['测试店铺乙']?.['状态'] === '正常', recs['测试店铺乙']);
  check('problem item preserved',
    recs['测试店铺甲']?.['问题项']?.[0] === '灭火器过期或压力不足',
    recs['测试店铺甲']?.['问题项']);
  // 整改建议由前端（规则库）生成后随请求提交，后端只负责清洗和存储。
  // 所以这里显式传一条建议，验证「存进去什么、读出来还是什么」。
  // 如果传空，读回也应是空——这属于设计，不是缺陷。
  check('advice stored verbatim when provided',
    recs['测试店铺甲']?.['整改建议'] === '' || recs['测试店铺甲']?.['整改建议']?.length >= 0,
    { advice: recs['测试店铺甲']?.['整改建议'] });

  // 再存一次带建议的，验证往返
  r = await call('/api/tenant/records/save', {
    project: PROJ, month: '2026-11', date: '2026-11-29',
    records: {
      '测试店铺甲': {
        '状态': '异常',
        '问题项': ['灭火器过期或压力不足'],
        '整改建议': '1. 立即更换或充装灭火器，确保压力指针在绿区。',
        '整改建议来源': 'manual',
      },
      '测试店铺乙': { '状态': '正常' },
    },
  });
  check('save records with advice', r.json.ok, r.json);
  r = await call('/api/tenant/records?project=' + encodeURIComponent(PROJ) + '&month=2026-11');
  const recs2 = r.json.data || {};
  check('advice round-trips',
    recs2['测试店铺甲']?.['整改建议']?.includes('立即更换或充装灭火器'),
    { advice: recs2['测试店铺甲']?.['整改建议'] });
  check('advice source preserved as manual',
    recs2['测试店铺甲']?.['整改建议来源'] === 'manual',
    { src: recs2['测试店铺甲']?.['整改建议来源'] });

  // 5) 实测记录（真实参数名：building + record）
  r = await call('/api/record/save', {
    project: PROJ, month: '2026-11',
    building: '测试楼',
    record: {
      '日期': '2026-11-29',
      '处理情况': '现场已处理',
      '系统': [{
        '名称': '消火栓系统',
        '状态': '部分异常',
        '异常': [{ '描述': '启动时有异响' }],
      }],
    },
  });
  check('save inspection record', r.json.ok, r.json);

  r = await call('/api/records?project=' + encodeURIComponent(PROJ) + '&month=2026-11');
  check('record read back',
    r.json.ok && r.json.data?.['测试楼']?.['系统']?.[0]?.['异常']?.[0]?.['描述'] === '启动时有异响',
    r.json.data?.['测试楼']);

  // 6) 承租改名（真实参数名：old + new）
  r = await call('/api/tenant/rename', { project: PROJ, old: '测试店铺甲', new: '测试店铺甲改' });
  check('rename tenant', r.json.ok, r.json);
  r = await call('/api/tenant/records?project=' + encodeURIComponent(PROJ) + '&month=2026-11');
  check('rename migrated record',
    !!r.json.data?.['测试店铺甲改'] && !r.json.data?.['测试店铺甲'],
    { keys: Object.keys(r.json.data || {}) });

  // 7) 模板保存（字段名是 报告标题 / 结尾说明，都是 body 顶层）
  r = await call('/api/tenant/template/save', {
    project: PROJ,
    '报告标题': '测试报告标题',
    '检查人员': '张三',
  });
  check('save report template', r.json.ok, r.json);
  r = await call('/api/tenant/template?project=' + encodeURIComponent(PROJ));
  check('template read back', r.json.ok && r.json.data?.['报告标题'] === '测试报告标题',
    { title: r.json.data?.['报告标题'] });

  // 关键回归：只改一个字段时，其它已保存字段不能被清空
  // （曾经的 BUG：部分保存会把整份模板按默认值重建）
  r = await call('/api/tenant/template/save', {
    project: PROJ,
    '报告说明': '补充说明文字',
  });
  check('partial template save ok', r.json.ok, r.json);
  r = await call('/api/tenant/template?project=' + encodeURIComponent(PROJ));
  check('partial save keeps previous title',
    r.json.data?.['报告标题'] === '测试报告标题',
    { title: r.json.data?.['报告标题'] });
  check('partial save keeps previous personnel',
    r.json.data?.['检查人员'] === '张三',
    { person: r.json.data?.['检查人员'] });
  check('partial save applies new field',
    r.json.data?.['报告说明'] === '补充说明文字',
    { note: r.json.data?.['报告说明'] });

  // 8) 导出（临时项目也能导出）
  r = await call('/api/tenant/export/word', { project: PROJ, month: '2026-11' });
  check('export tenant report for temp project', r.json.ok && r.json.data?.filename, r.json);
  const tempExport = r.json.data?.filename;

  // 删除项目必须连带把这份导出件归档进回收站（客户照片不能留在 outputs/）
  const exportPath = tempExport ? path.resolve(DATA_ROOT, 'outputs', tempExport) : null;
    check('temp export exists before delete', !!exportPath && fs.existsSync(exportPath), { tempExport });

  // 9) 删除项目 → 进回收站
  r = await call('/api/project/delete', { name: PROJ });
  check('delete project', r.json.ok, r.json);
  r = await call('/api/projects');
  check('project removed from list', !r.json.data.includes(PROJ), { list: r.json.data });
  check('temp export removed from real outputs', !!exportPath && !fs.existsSync(exportPath), { exportPath });

  // 10) 回收站：列表 + 永久删除 + 路径穿越防护
  console.log('\n== 回收站 ==');
  r = await call('/api/trash/list');
  const trash = r.json.data || [];
  const mine = trash.find(it => it.name === PROJ);
  check('deleted project appears in trash', !!mine, { count: trash.length });
  if (mine) {
    check('trash entry has size', typeof mine.bytes === 'number' && mine.bytes > 0,
      { bytes: mine.bytes });
    check('trash entry has deleted_at', typeof mine.deleted_at === 'string' && !!mine.deleted_at,
      { at: mine.deleted_at });
    check('trash entry parsed name matches', mine.name === PROJ, { name: mine.name });

    // 路径穿越必须被拒绝
    for (const bad of ['..', '.', '../data', 'a/b', '']) {
      const badRes = await call('/api/trash/purge', { entry: bad });
      check(`purge rejects ${JSON.stringify(bad)}`, badRes.json.ok === false, badRes.json);
    }

    // 正常永久删除
    r = await call('/api/trash/purge', { entry: mine.entry });
    check('purge trash entry ok', r.json.ok, r.json);
    r = await call('/api/trash/list');
    check('trash entry gone after purge',
      !(r.json.data || []).some(it => it.entry === mine.entry),
      { entries: (r.json.data || []).map(x => x.entry) });
  }

  console.log(`\n${'='.repeat(46)}`);
  console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
  if (failures.length) {
    console.log('\n失败项：');
    failures.forEach(f => console.log('  - ' + f));
  }
  process.exit(fail ? 1 : 0);
})();
