// 台账单向同步端到端测试：跑真实 HTTP 接口 + 真实数据文件。
// 用法：node ledger_sync_e2e_test.js [port] [dataRoot]
// 默认数据根 = ../app/data（开发版）。
const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const PORT = process.argv[2] || '8611';
const BASE = `http://127.0.0.1:${PORT}`;
const DATA_ROOT = process.argv[3]
  ? path.resolve(process.argv[3])
  : path.join(__dirname, '..', '..', 'app', 'data');
const PROJ = '台账单向测试';

let SESSION = null;
let pass = 0;
let fail = 0;
const failures = [];
function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else {
    fail++;
    const d = detail === undefined ? '' : ' :: ' + JSON.stringify(detail).slice(0, 500);
    console.log(`FAIL ${name}${d}`);
    failures.push(name + d);
  }
}

async function call(p, body) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (SESSION) headers['X-Session'] = SESSION;
  const r = await fetch(BASE + p, body === undefined
    ? { method: 'GET', headers }
    : { method: 'POST', headers, body: JSON.stringify(body) });
  const text = await r.text();
  let json;
  try { json = JSON.parse(text); } catch { json = text; }
  return { status: r.status, json, raw: text };
}

function sha(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

function safe(name) {
  return String(name).replace(/[\\/:*?"<>|\u0000-\u001f]/g, '_').replace(/[. ]+$/, '') || '未命名';
}

const projectFile = path.join(DATA_ROOT, 'projects', `${safe(PROJ)}.json`);
const recordFile = path.join(DATA_ROOT, 'records', safe(PROJ), '2026-12.json');
const tenantFile = path.join(DATA_ROOT, 'tenant_records', safe(PROJ), '2026-12.json');

async function ledger() {
  const r = await call(`/api/ledger?project=${encodeURIComponent(PROJ)}`);
  if (!r.json.ok) throw new Error(`读取台账失败：${r.json.error}`);
  return r.json.data;
}

const ensureIsolated = require('./test_guard');
(async () => {
  await ensureIsolated(BASE);
  const a = await call('/api/auth/auto', {});
  SESSION = a.json && a.json.data && a.json.data.token;
  if (!SESSION) { console.log('ABORT: 无法自动登录'); process.exit(1); }

  await call('/api/project/delete', { name: PROJ });
  await call('/api/project/create', { name: PROJ });
  await call('/api/project/save', {
    name: PROJ,
    data: {
      项目名称: PROJ,
      维保单位: '',
      维保人员: '',
      技术负责人: '',
      人员库: ['谢赛赛', '刘通'],
      楼栋: [{ 名称: '1#楼', 系统: [{ 名称: '消火栓系统' }] }],
    },
  });
  await call('/api/tenant/base/save', {
    project: PROJ,
    data: { 承租单位: ['老食堂'], 检查问题项: [] },
  });

  // 1) 保存楼栋实测 → 台账自动出现，来源ID 与派生楼层正确
  const saveRec = await call('/api/record/save', {
    project: PROJ,
    month: '2026-12',
    building: '1#楼',
    record: {
      日期: '2026-12-01',
      照片: [],
      系统: [{ 名称: '消火栓系统', 状态: '部分异常', 异常: [{ 描述: '2F灭火器过期' }] }],
    },
  });
  check('保存实测记录成功', saveRec.json.ok, saveRec.json);

  let data = await ledger();
  let row = (data['记录'] || []).find((e) => e['问题描述'] === '2F灭火器过期');
  check('实测记录同步出台账行', !!row, data['记录']);
  check('来源标记正确', row && row['来源'] === '楼栋实测', row);
  check('楼层信息保留在描述开头', row && String(row['问题描述']).startsWith('2F'), row);
  const sourceId = row && row['来源ID'];
  check('带稳定来源ID', !!sourceId, row);
  const rowId = row && row.id;

  const recBefore = sha(recordFile);
  // 2) 台账里尝试篡改问题事实，只能改销号三字段
  const saved = await call('/api/ledger/save', {
    project: PROJ,
    record: {
      ...row,
      发现日期: '2020-01-01',
      楼宇名称: '被篡改的楼',
      问题描述: '被篡改的问题',
      销号日期: '2026-12-02',
      维修人员: '谢赛赛、刘通',
      备注: '已更换',
    },
  });
  check('台账保存成功', saved.json.ok, saved.json);
  const got = saved.json.data || {};
  check('事实字段被锁：描述未变', got['问题描述'] === '2F灭火器过期', got);
  check('事实字段被锁：楼宇未变', got['楼宇名称'] === '1#楼', got);
  check('销号字段已保存', got['销号日期'] === '2026-12-02' && got['维修人员'] === '谢赛赛、刘通', got);

  check('台账编辑后实测记录文件字节不变', sha(recordFile) === recBefore);

  // 3) 源里改描述（同一条异常 id）→ 台账同一行原地更新，销号信息保留
  const recs = JSON.parse(fs.readFileSync(recordFile, 'utf8'));
  const abn = recs['1#楼']['系统'][0]['异常'][0];
  abn['描述'] = '2F灭火器过期已收走';
  const writeRec = await call('/api/record/save', {
    project: PROJ,
    month: '2026-12',
    building: '1#楼',
    record: recs['1#楼'],
  });
  check('回写实测记录成功', writeRec.json.ok, writeRec.json);
  data = await ledger();
  const rows = (data['记录'] || []).filter((e) => e['来源'] === '楼栋实测');
  check('改描述后仍是同一行，不复制', rows.length === 1, rows);
  check('描述跟随源更新', rows[0] && rows[0]['问题描述'] === '2F灭火器过期已收走', rows[0]);
  check('销号日期保留', rows[0] && rows[0]['销号日期'] === '2026-12-02', rows[0]);
  check('销号人员保留', rows[0] && rows[0]['维修人员'] === '谢赛赛、刘通', rows[0]);

  // 4) 删除台账条目 → 实测记录不动
  const recBeforeDel = sha(recordFile);
  const del = await call('/api/ledger/delete', { project: PROJ, ids: [rowId] });
  check('删除台账成功', del.json.ok && del.json.data['删除'] === 1, del.json);
  check('删除台账后实测记录文件不变', sha(recordFile) === recBeforeDel);

  // 5) 承租单位：异常保存 → 台账；改成正常 → 台账标源已删除
  const tSave = await call('/api/tenant/records/save', {
    project: PROJ,
    month: '2026-12',
    date: '2026-12-02',
    records: {
      老食堂: { 日期: '2026-12-02', 状态: '异常', 问题项: ['1F灭火器过期'], 整改建议: '', 整改建议来源: 'auto' },
    },
  });
  check('承租单位保存成功', tSave.json.ok, tSave.json);
  data = await ledger();
  let trow = (data['记录'] || []).find((e) => e['来源'] === '承租单位');
  check('承租问题同步到台账', !!trow, data['记录']);
  check('承租楼层信息保留在描述开头', trow && String(trow['问题描述']).startsWith('1F'), trow);

  const tNorm = await call('/api/tenant/records/save', {
    project: PROJ,
    month: '2026-12',
    date: '2026-12-02',
    records: { 老食堂: { 日期: '2026-12-02', 状态: '正常', 问题项: [], 整改建议: '', 整改建议来源: 'auto' } },
  });
  check('承租改正常保存成功', tNorm.json.ok, tNorm.json);
  data = await ledger();
  trow = (data['记录'] || []).find((e) => e['来源'] === '承租单位');
  check('改正常后台账行标源已删除', trow && trow['源已删除'] === true, trow);
  const tenantDisk = JSON.parse(fs.readFileSync(tenantFile, 'utf8'));
  check('承租源记录本身按正常状态保存', tenantDisk['老食堂']['状态'] === '正常', tenantDisk);

  // 6) 手工条目：楼层信息只保留在描述里（台账已无独立楼层字段）
  const manual = await call('/api/ledger/save', {
    project: PROJ,
    record: {
      发现日期: '2026-12-03', 楼宇名称: '1#楼',
      问题描述: '3F 走廊应急灯不亮', 销号日期: '', 维修人员: '', 备注: '',
    },
  });
  check('手工条目保存成功', manual.json.ok, manual.json);
  check('手工条目描述保留楼层前缀', String(manual.json.data['问题描述']).startsWith('3F'), manual.json.data);

  // 7) 项目人员库元数据
  data = await ledger();
  const staff = (data['元数据'] || {})['人员库'] || [];
  check('元数据返回人员库', staff.includes('谢赛赛') && staff.includes('刘通'), staff);

  // 8) 两个楼栋共用同一个旧版来源ID：台账必须各有一行，备注不串。
  await call('/api/project/save', {
    name: PROJ,
    data: {
      项目名称: PROJ, 维保单位: '', 维保人员: '', 技术负责人: '',
      人员库: ['谢赛赛', '刘通'],
      楼栋: [
        { 名称: '1#楼', 系统: [{ 名称: '消火栓系统' }] },
        { 名称: '2#楼', 系统: [{ 名称: '消火栓系统' }] },
      ],
    },
  });
  // 第 4 步把台账行删了，先重新保存 1#楼记录，让台账重新生成一行。
  const recNow = JSON.parse(fs.readFileSync(recordFile, 'utf8'))['1#楼'];
  await call('/api/record/save', { project: PROJ, month: '2026-12', building: '1#楼', record: recNow });
  const sourceRow = (await ledger())['记录'].find(
    (e) => e['来源'] === '楼栋实测' && e['楼宇名称'] === '1#楼' && !e['源已删除'],
  );
  check('找到 1#楼来源行用于撞车测试', !!sourceRow, sourceRow);
  const sharedId = sourceRow['来源ID'];
  const sameRecord = {
    日期: '2026-12-01', 照片: [],
    系统: [{ 名称: '消火栓系统', 状态: '部分异常', 异常: [{ id: sharedId, 描述: sourceRow['问题描述'] }] }],
  };
  await call('/api/record/save', { project: PROJ, month: '2026-12', building: '1#楼', record: sameRecord });
  await call('/api/record/save', { project: PROJ, month: '2026-12', building: '2#楼', record: sameRecord });
  data = await ledger();
  const dupRows = (data['记录'] || []).filter((e) => e['来源'] === '楼栋实测' && !e['源已删除']);
  check('不同楼栋共用旧ID也各有一行', dupRows.length === 2, dupRows);
  const row1 = dupRows.find((e) => e['楼宇名称'] === '1#楼');
  const row2 = dupRows.find((e) => e['楼宇名称'] === '2#楼');
  check('1#、2#楼都有台账行', !!row1 && !!row2, dupRows);

  const noteSave = await call('/api/ledger/save', {
    project: PROJ,
    record: { ...row1, 备注: '1#楼已处理' },
  });
  check('1#楼备注保存成功', noteSave.json.ok, noteSave.json);
  await call('/api/record/save', { project: PROJ, month: '2026-12', building: '2#楼', record: sameRecord });
  data = await ledger();
  const after1 = (data['记录'] || []).find((e) => e['id'] === row1.id);
  const after2 = (data['记录'] || []).find((e) => e['id'] === row2.id);
  check('1#楼备注保留', after1 && after1['备注'] === '1#楼已处理', after1);
  check('2#楼备注未被带过去', after2 && after2['备注'] === '', after2);

  console.log(`\nTOTAL PASS ${pass}  FAIL ${fail}`);
  if (failures.length) {
    console.log('失败项：');
    failures.forEach((f) => console.log('  - ' + f));
  }
  process.exit(fail ? 1 : 0);
})().catch((e) => {
  console.error('测试异常：', e);
  process.exit(1);
});