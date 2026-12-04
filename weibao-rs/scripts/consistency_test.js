// 实测本次新增/修改的三块逻辑（针对开发版临时实例）：
//   1. /api/photo/clear 只清指定楼栋指定月份，且记录里的「照片」字段同步清空
//   2. /api/merge 带 months 时只合并该月，源楼栋保留，其他月份不动
//   3. 历史月份记录不随当前楼栋配置变化（基础信息删掉系统后，历史记录原样）
// 用法：node photo_clear_merge_test.js [port]
const PORT = process.argv[2] || '8598';
const BASE = `http://127.0.0.1:${PORT}`;
const PROJ = '一致性测试项目';
let pass = 0, fail = 0;
function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else { fail++; console.log(`FAIL ${name} :: ${JSON.stringify(detail).slice(0, 400)}`); }
}
let SESSION = null;
async function call(p, body) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (SESSION) headers['X-Session'] = SESSION;
  const r = await fetch(BASE + p, body === undefined
    ? { method: 'GET', headers }
    : { method: 'POST', headers, body: JSON.stringify(body) });
  const text = await r.text();
  let json; try { json = JSON.parse(text); } catch { json = text; }
  return { status: r.status, json };
}
const q = encodeURIComponent;
// 1x1 PNG（base64，有效图片字节）
const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==';

(async () => {
  // 兼容默认密码、e2e 收尾恢复值和中断残留
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    const l = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (l.json && l.json.ok && l.json.data && l.json.data.token) { SESSION = l.json.data.token; break; }
  }
  if (!SESSION) { console.log('ABORT: login'); process.exit(1); }

  // 清理上一次残留
  await call('/api/project/delete', { name: PROJ });

  await call('/api/project/create', { name: PROJ });
  const proj = {
    项目名称: PROJ, 维保单位: '', 维保人员: '', 技术负责人: '',
    楼栋: [
      { 名称: '消防水泵房', 系统: [{ 名称: '消火栓系统' }, { 名称: '泵房排水' }] },
      { 名称: '报警阀组间', 系统: [{ 名称: '自动喷水灭火系统' }] },
    ],
  };
  await call('/api/project/save', { name: PROJ, data: proj });
  const rec = (date, sysName, abn) => ({
    日期: date, 照片: [], 处理情况: '',
    系统: [{ 名称: sysName, 状态: abn ? '部分异常' : '正常', 异常: abn || [] }],
  });
  // 10 月：水泵房有「泵房排水」系统的异常记录；11 月：水泵房 + 阀组间都有记录
  await call('/api/record/save', { project: PROJ, month: '2026-10', building: '消防水泵房', record: rec('2026-10-09', '泵房排水', [{ 描述: '集水坑有积水' }]) });
  await call('/api/record/save', { project: PROJ, month: '2026-11', building: '消防水泵房', record: rec('2026-11-09', '消火栓系统') });
  await call('/api/record/save', { project: PROJ, month: '2026-11', building: '报警阀组间', record: rec('2026-11-10', '自动喷水灭火系统') });
  // 照片：10 月水泵房 1 张；11 月水泵房 3 张；11 月阀组间 1 张
  for (let i = 0; i < 3; i++) await call('/api/photo/upload', { project: PROJ, month: '2026-11', building: '消防水泵房', files: [{ name: `p${i}.png`, data: PNG }] });
  await call('/api/photo/upload', { project: PROJ, month: '2026-11', building: '报警阀组间', files: [{ name: 'v0.png', data: PNG }] });
  await call('/api/photo/upload', { project: PROJ, month: '2026-10', building: '消防水泵房', files: [{ name: 'oct.png', data: PNG }] });

  const photos = async (m, b) => (await call(`/api/photos?project=${q(PROJ)}&month=${m}&building=${q(b)}`)).json.data;
  const records = async (m) => (await call(`/api/records?project=${q(PROJ)}&month=${m}`)).json.data;

  check('前置：11月水泵房 3 张', (await photos('2026-11', '消防水泵房')).length === 3);

  // ---------- 1. 清空照片 ----------
  const bad = await call('/api/photo/clear', { project: PROJ, month: '2026-13', building: '消防水泵房' });
  check('清空：非法月份被拒绝', bad.json.ok === false, bad.json);
  const empty = await call('/api/photo/clear', { project: PROJ, month: '2026-11', building: '' });
  check('清空：空楼栋被拒绝', empty.json.ok === false, empty.json);

  const c1 = await call('/api/photo/clear', { project: PROJ, month: '2026-11', building: '消防水泵房' });
  check('清空：返回删除 3 张', c1.json.ok && c1.json.data.deleted === 3, c1.json);
  check('清空：11月水泵房已无照片', (await photos('2026-11', '消防水泵房')).length === 0);
  check('清空：11月阀组间照片不受影响', (await photos('2026-11', '报警阀组间')).length === 1);
  check('清空：10月水泵房照片不受影响', (await photos('2026-10', '消防水泵房')).length === 1);
  const novAfterClear = await records('2026-11');
  check('清空：记录里照片字段已清空', JSON.stringify(novAfterClear['消防水泵房']['照片']) === '[]', novAfterClear['消防水泵房']['照片']);
  check('清空：记录里其他字段保留', novAfterClear['消防水泵房']['日期'] === '2026-11-09' && novAfterClear['消防水泵房']['系统'].length === 1);
  const c2 = await call('/api/photo/clear', { project: PROJ, month: '2026-11', building: '消防水泵房' });
  check('清空：重复清空返回 0 不报错', c2.json.ok && c2.json.data.deleted === 0, c2.json);

  // ---------- 2. 合并：只合并 11 月 ----------
  await call('/api/photo/upload', { project: PROJ, month: '2026-11', building: '消防水泵房', files: [{ name: 'again.png', data: PNG }] });
  const m1 = await call('/api/merge', { project: PROJ, src: '消防水泵房', dst: '报警阀组间', months: ['2026-11'] });
  check('按月合并：成功', m1.json.ok, m1.json);
  const proj1 = (await call(`/api/project?name=${q(PROJ)}`)).json.data;
  check('按月合并：源楼栋仍在配置里', proj1['楼栋'].some(b => b['名称'] === '消防水泵房'), proj1['楼栋']);
  const nov2 = await records('2026-11');
  check('按月合并：11月源楼栋记录已并入目标', !nov2['消防水泵房'] && nov2['报警阀组间']);
  check('按月合并：目标记录含两个系统', nov2['报警阀组间']['系统'].map(s => s['名称']).sort().join() === '消火栓系统,自动喷水灭火系统', nov2['报警阀组间']['系统']);
  check('按月合并：目标照片 = 原有 1 + 并入 1', (await photos('2026-11', '报警阀组间')).length === 2, await photos('2026-11', '报警阀组间'));
  const oct2 = await records('2026-10');
  check('按月合并：10月记录不动（仍在源楼栋）', oct2['消防水泵房'] && !oct2['报警阀组间'], Object.keys(oct2));
  check('按月合并：10月照片不动', (await photos('2026-10', '消防水泵房')).length === 1 && (await photos('2026-10', '报警阀组间')).length === 0);
  check('按月合并：目标楼栋配置并入了源的系统', proj1['楼栋'].find(b => b['名称'] === '报警阀组间')['系统'].some(s => s['名称'] === '消火栓系统'));

  // ---------- 3. 合并：全部月份（旧行为） ----------
  const m2 = await call('/api/merge', { project: PROJ, src: '消防水泵房', dst: '报警阀组间' });
  check('全量合并：成功', m2.json.ok, m2.json);
  const proj2 = (await call(`/api/project?name=${q(PROJ)}`)).json.data;
  check('全量合并：源楼栋已从配置删除', !proj2['楼栋'].some(b => b['名称'] === '消防水泵房'));
  const oct3 = await records('2026-10');
  check('全量合并：10月记录并入目标且带原异常', !oct3['消防水泵房'] && oct3['报警阀组间']['系统'].some(s => s['名称'] === '泵房排水' && s['异常'].length === 1), oct3['报警阀组间']);
  check('全量合并：10月照片搬到目标', (await photos('2026-10', '报警阀组间')).length === 1 && (await photos('2026-10', '消防水泵房')).length === 0);

  // ---------- 4. 历史记录不随配置变化 ----------
  // 现在基础信息里把报警阀组间的「泵房排水」「消火栓系统」都删掉（模拟用户在基础信息里精简系统）
  const proj3 = { ...proj2, 楼栋: [{ 名称: '报警阀组间', 系统: [{ 名称: '自动喷水灭火系统' }] }] };
  await call('/api/project/save', { name: PROJ, data: proj3 });
  const oct4 = await records('2026-10');
  check('历史记录：配置删系统后，10月记录里的「泵房排水」及其异常仍在',
    oct4['报警阀组间']['系统'].some(s => s['名称'] === '泵房排水' && s['异常'].length === 1), oct4['报警阀组间']['系统']);
  // 只重新保存该记录的日期（模拟用户打开编辑页只改日期再保存——前端现在只认记录里的系统）
  const r = oct4['报警阀组间'];
  await call('/api/record/save', { project: PROJ, month: '2026-10', building: '报警阀组间', record: { 日期: '2026-10-11', 照片: r['照片'], 系统: r['系统'], 处理情况: '' } });
  const oct5 = await records('2026-10');
  check('历史记录：重新保存后系统与异常完整',
    oct5['报警阀组间']['系统'].length === oct4['报警阀组间']['系统'].length
    && oct5['报警阀组间']['系统'].some(s => s['名称'] === '泵房排水' && s['异常'].length === 1)
    && oct5['报警阀组间']['日期'] === '2026-10-11', oct5['报警阀组间']);

  // ---------- 5. 导出历史月份 ----------
  const e1 = await call('/api/export/word', { project: PROJ, month: '2026-10', sections: ['summary', 'overview'] });
  check('导出10月：成功', e1.json.ok, e1.json);

  // ---------- 6. 异常类型库 ----------
  const at1 = await call('/api/anomaly-types');
  const at1sum = (sys) => (Array.isArray(at1.json.data?.[sys]) ? at1.json.data[sys].length : 0);
  check('类型库：内置库可读且按系统扁平存放', at1.json.ok && at1sum('消火栓系统') > 3 && at1sum('其他') > 0,
    { keys: Object.keys(at1.json.data || {}), 消火栓系统: at1.json.data?.['消火栓系统'] });
  const at2 = await call('/api/anomaly-types/save', { data: { 消火栓系统: ['栓口水压不足', ' 栓口水压不足 ', '', '自定义新类型'], 其他: [] } });
  check('类型库：保存时清洗（去空/去重/去空格）',
    at2.json.ok && JSON.stringify(at2.json.data['消火栓系统']) === JSON.stringify(['栓口水压不足', '自定义新类型']), at2.json.data);
  const at3 = await call('/api/anomaly-types');
  check('类型库：保存后读取一致',
    JSON.stringify(at3.json.data['消火栓系统']) === JSON.stringify(['栓口水压不足', '自定义新类型']), at3.json.data);
  const at4 = await call('/api/anomaly-types/reset', {});
  check('类型库：恢复内置库',
    at4.json.ok && Array.isArray(at4.json.data['消火栓系统']) && at4.json.data['消火栓系统'].length > 3, at4.json.data?.['消火栓系统']);

  // ---------- 7. 新格式异常条目：类型 + 补充描述，导出照常 ----------
  await call('/api/project/create', { name: PROJ });
  await call('/api/project/save', { name: PROJ, data: proj });
  const typedRec = {
    日期: '2026-11-20', 照片: [], 处理情况: '',
    系统: [{
      名称: '消火栓系统', 状态: '部分异常',
      异常: [{ 类型: '消防泵不能启动或启动异常', 描述: '手动启动无反应', 楼层: 'B1', 位置: '泵房' }],
    }],
  };
  await call('/api/record/save', { project: PROJ, month: '2026-11', building: '报警阀组间', record: typedRec });
  const recsNew = await records('2026-11');
  check('新条目：类型与补充描述完整保存', recsNew['报警阀组间']['系统'][0]['异常'][0]['类型'] === '消防泵不能启动或启动异常', recsNew['报警阀组间']);
  const e2 = await call('/api/export/word', { project: PROJ, month: '2026-11', sections: ['summary', 'overview'] });
  check('新条目：导出成功', e2.json.ok, e2.json);

  // ---------- 8. 补测日期 ----------
  const badExtra = await call('/api/record/save', { project: PROJ, month: '2026-11', building: '报警阀组间', record: { 日期: '2026-11-03', 补测日期: ['2026-13-99'], 照片: [], 系统: [{ 名称: '消火栓系统', 状态: '正常', 异常: [] }], 处理情况: '' } });
  check('补测：非法日期被拒绝', badExtra.json.ok === false, badExtra.json);
  const dupExtra = await call('/api/record/save', { project: PROJ, month: '2026-11', building: '报警阀组间', record: { 日期: '2026-11-03', 补测日期: ['2026-11-03', '2026-11-07', '2026-11-07', ''], 照片: [], 系统: [{ 名称: '消火栓系统', 状态: '正常', 异常: [] }], 处理情况: '' } });
  check('补测：保存时去重去空', dupExtra.json.ok, dupExtra.json);
  const recDup = await records('2026-11');
  check('补测：存储为主日期+1个补测', JSON.stringify(recDup['报警阀组间']['补测日期']) === JSON.stringify(['2026-11-07']), recDup['报警阀组间']['补测日期']);
  const e3 = await call('/api/export/word', { project: PROJ, month: '2026-11', sections: ['summary', 'overview'] });
  check('补测：多日期记录导出成功', e3.json.ok, e3.json);
  // 旧格式兼容：不带补测日期字段的记录照常保存导出
  const legacy = await call('/api/record/save', { project: PROJ, month: '2026-11', building: '消防水泵房', record: { 日期: '2026-11-01', 照片: [], 系统: [{ 名称: '消火栓系统', 状态: '正常', 异常: [] }], 处理情况: '' } });
  check('补测：老格式（无补测字段）保存成功', legacy.json.ok, legacy.json);
  const e4 = await call('/api/export/word', { project: PROJ, month: '2026-11', sections: ['summary', 'overview'] });
  check('补测：老格式导出成功', e4.json.ok, e4.json);

  await call('/api/project/delete', { name: PROJ });
  console.log(`\n${pass} passed, ${fail} failed`);
  process.exit(fail ? 1 : 0);
})();
