// 全功能实测：逐项调用 API，验证真实业务数据上的每个功能
// 用法：node feature_test.js [port] [dataRoot]
// 默认数据根 = 本脚本上两级的 itm-workben/（源码就在它的 weibao-rs/ 下）。
const fs = require('fs');
const path = require('path');

const PORT = process.argv[2] || '8520';
const BASE = `http://127.0.0.1:${PORT}`;
// 不再写死「示例项目」：默认挑真实数据里的第一个项目，也允许用参数指定。
// 这样在 full 快照（如「亳州学院南湖校区」）上也能跑，不再因前提不符而假失败。
let PROJ = process.argv[4] || '';
const DATA_ROOT = process.argv[3]
  ? path.resolve(process.argv[3])
  : path.join(__dirname, '..', '..');

let pass = 0, fail = 0;
const failures = [];

function check(name, cond, detail) {
  if (cond) { pass++; console.log(`PASS ${name}`); }
  else {
    fail++;
    const d = detail === undefined ? '' : ' :: ' + JSON.stringify(detail).slice(0, 300);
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
  return { status: r.status, json, raw: text };
}

(async () => {
  // ---- 登录（兼容默认密码、e2e 收尾恢复值和中断残留）----
  let loginPwd = null;
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    const r = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (r.json && r.json.ok && r.json.data && r.json.data.token) {
      SESSION = r.json.data.token;
      loginPwd = pwd;
      break;
    }
  }
  check('login', !!SESSION, { tried: 'admin / admin123 / newpass123' });
  if (!SESSION) { console.log('ABORT: 无法登录'); process.exit(1); }

  // 记住密码：后端应接受 remember 并签发可持久化的令牌。
  // 测试完立刻注销，避免在用户数据目录里留下测试令牌。
  const remembered = await call('/api/auth/login', {
    username: 'admin', password: loginPwd, remember: true,
  });
  check('login remember flag accepted',
    remembered.json.ok === true && remembered.json.data?.remember === true &&
    !!remembered.json.data?.token, remembered.json);
  if (remembered.json.data?.token) {
    await call('/api/auth/logout', { token: remembered.json.data.token });
  }

  // ---- 1. 业务数据读取 ----
  console.log('\n== 1. 业务数据读取 ==');
  let r = await call('/api/projects');
  check('projects list', r.json.ok && Array.isArray(r.json.data) && r.json.data.length > 0, r.json);
  const allProjects = (r.json.data || []);
  // 不能直接取第一个项目：真实数据里可能有空项目（刚建的、E2E 残留的）。
  // 依次找第一个「有楼栋且至少有一个月」的项目，找不到再退回第一个。
  let picked = PROJ && allProjects.includes(PROJ) ? PROJ : '';
  if (!picked) {
    for (const name of allProjects) {
      const pr = await call('/api/project?name=' + encodeURIComponent(name));
      const mo = await call('/api/months?project=' + encodeURIComponent(name));
      const bc = (pr.json.data && Array.isArray(pr.json.data['楼栋'])) ? pr.json.data['楼栋'].length : 0;
      const mc = Array.isArray(mo.json.data) ? mo.json.data.length : 0;
      if (bc > 0 && mc > 0) { picked = name; break; }
    }
  }
  if (!picked) picked = allProjects[0] || '';
  PROJ = picked;
  check('has at least one project', !!PROJ, { projects: allProjects });
  if (!PROJ) { console.log('ABORT: 没有可测项目'); process.exit(1); }
  console.log('测试项目：' + PROJ);

  r = await call('/api/project?name=' + encodeURIComponent(PROJ));
  const buildingCount = (r.json.data && Array.isArray(r.json.data['楼栋'])) ? r.json.data['楼栋'].length : 0;
  check('project detail has buildings', r.json.ok && buildingCount > 0, {
    ok: r.json.ok, len: buildingCount,
  });

  // 选「最近一个有记录」的月份：列表末尾可能只是刚打开、尚未录入的空月份。
  // 导出接口对空月份会正确拒绝（「本月还没有录入记录」），脚本不能把这种设计行为当失败。
  r = await call('/api/months?project=' + encodeURIComponent(PROJ));
  const months = (r.json.data || []);
  const recordHasData = (rec) => {
    if (!rec || typeof rec !== 'object') return false;
    return Object.entries(rec).some(([k, v]) => {
      if (k === '_photos') return Array.isArray(v) && v.length > 0;
      if (v && typeof v === 'object') return Object.keys(v).length > 0;
      return String(v == null ? '' : v).trim() !== '';
    });
  };
  let month = '';
  for (const mm of months.slice().reverse()) {
    const rr = await call('/api/records?project=' + encodeURIComponent(PROJ) + '&month=' + encodeURIComponent(mm));
    if (rr.json.ok && Object.values(rr.json.data || {}).some(recordHasData)) { month = mm; break; }
  }
  if (!month) month = months[months.length - 1] || '';
  check('project has at least one month', !!month, { months });

  r = await call('/api/records?project=' + encodeURIComponent(PROJ) + '&month=' + encodeURIComponent(month));
  check('records for latest month with data load', r.json.ok, { month, count: Object.keys(r.json.data || {}).length });

  r = await call('/api/tenant/base?project=' + encodeURIComponent(PROJ));
  check('tenant base loads', r.json.ok && Array.isArray(r.json.data['承租单位']), {
    count: (r.json.data?.['承租单位'] || []).length,
  });

  r = await call('/api/tenant/months?project=' + encodeURIComponent(PROJ));
  const tMonths = (r.json.data || []);
  const tMonth = tMonths[tMonths.length - 1] || '';
  if (tMonth) {
    r = await call('/api/tenant/records?project=' + encodeURIComponent(PROJ) + '&month=' + encodeURIComponent(tMonth));
    const tenants = Object.keys(r.json.data || {});
    check('tenant records load', r.json.ok && tenants.length >= 0, { month: tMonth, count: tenants.length });
  } else {
    console.log('SKIP tenant records：该项目还没有承租检查月份');
  }

  r = await call('/api/standard');
  check('standard library loads', r.json.ok && r.json.data && Object.keys(r.json.data).length > 0);

  r = await call('/api/phrases');
  check('phrases loads', r.json.ok && Array.isArray(r.json.data) && r.json.data.length > 0,
    { count: r.json.data?.length });

  // ---- 2. Word 导出 ----
  console.log('\n== 2. Word 导出 ==');
  r = await call('/api/export/word', { project: PROJ, month });
  check('export inspection record', r.json.ok && r.json.data?.filename, r.json);
  const inspectDoc = r.json.data?.filename;

  let tenantDoc = '';
  if (tMonth) {
    r = await call('/api/tenant/export/word', { project: PROJ, month: tMonth });
    check('export tenant report', r.json.ok && r.json.data?.filename, r.json);
    tenantDoc = r.json.data?.filename || '';
  } else {
    console.log('SKIP tenant export：该项目还没有承租检查月份');
  }

  // 导出文件真实存在且是有效 docx：
  // 不再用「>10KB」硬阈值——小项目/单月报告本来就只有 5KB 左右，会被误判。
  // 改为校验 zip 魔数 + 中央目录里确实有 word/document.xml（内容非空才是真报告）。
  for (const [label, name] of [['inspection', inspectDoc], ['tenant', tenantDoc]]) {
    if (!name) continue;
    const p = path.join(DATA_ROOT, 'outputs', name);
    const exists = fs.existsSync(p);
    let zipOk = false, bodyOk = false, size = 0;
    if (exists) {
      const buf = fs.readFileSync(p);
      size = buf.length;
      zipOk = buf.length > 4 && buf[0] === 0x50 && buf[1] === 0x4b;  // PK
      if (zipOk) {
        // 中央目录里的文件名以明文存储，直接搜即可判断 document.xml 是否存在。
        bodyOk = buf.includes(Buffer.from('word/document.xml')) && size > 1024;
      }
    }
    check(`${label} docx valid (docx has document.xml)`, exists && zipOk && bodyOk,
      { exists, size, zipOk, bodyOk });
  }

  // 分节导出
  r = await call('/api/export/word', { project: PROJ, month, sections: ['summary'] });
  check('export partial sections', r.json.ok && r.json.data?.filename, r.json);

  // ---- 3. 照片服务 ----
  console.log('\n== 3. 照片服务 ==');
  // 在真实数据里找一个确实有照片的楼栋/月，而不是写死 1#公寓 / 2026-10。
  let photoMonth = month;
  let photoBuilding = '';
  const photosRoot = path.join(DATA_ROOT, 'data/photos', PROJ);
  if (fs.existsSync(photosRoot)) {
    outer: for (const mm of months.slice().reverse()) {
      const mDir = path.join(photosRoot, mm);
      if (!fs.existsSync(mDir)) continue;
      for (const bld of fs.readdirSync(mDir)) {
        const bDir = path.join(mDir, bld);
        if (!fs.statSync(bDir).isDirectory()) continue;
        const fsx = fs.readdirSync(bDir).filter(f => /\.(jpe?g|png)$/i.test(f));
        if (fsx.length) { photoMonth = mm; photoBuilding = bld; break outer; }
      }
    }
  }
  if (!photoBuilding) photoBuilding = (r.json?.data?.['楼栋']?.[0]) || (buildingCount ? '' : '');
  const photoDir = photoBuilding ? path.join(DATA_ROOT, 'data/photos', PROJ, photoMonth, photoBuilding) : '';
  const files = photoDir && fs.existsSync(photoDir) ? fs.readdirSync(photoDir).filter(f => /\.(jpe?g|png)$/i.test(f)) : [];
  if (files.length) {
    check('source photo exists', true, { dir: photoDir, count: files.length });
    const photoUrl = `/photo/${encodeURIComponent(PROJ)}/${encodeURIComponent(photoMonth)}/${encodeURIComponent(photoBuilding)}/${encodeURIComponent(files[0])}`;
    const resp = await fetch(BASE + photoUrl);
    const buf = Buffer.from(await resp.arrayBuffer());
    check('served photo OK (JPEG magic)', resp.ok && buf[0] === 0xFF && buf[1] === 0xD8,
      { status: resp.status, bytes: buf.length, magic: buf.slice(0, 2).toString('hex') });

    const tUrl = `/thumb/${encodeURIComponent(PROJ)}/${encodeURIComponent(photoMonth)}/${encodeURIComponent(photoBuilding)}/${encodeURIComponent(files[0])}`;
    const tResp = await fetch(BASE + tUrl);
    const tBuf = Buffer.from(await tResp.arrayBuffer());
    check('served thumbnail OK', tResp.ok && tBuf.length > 100, { status: tResp.status, bytes: tBuf.length });
  } else {
    console.log('SKIP 照片服务：该项目没有可用的现场照片（非缺陷，取决于数据集）');
  }

  // ---- 4. 规则库 ----
  // 规则库有两套东西，别混：
  //   - /api/phrases          实测记录的「常用异常短语」（14 条，可编辑，存 data/）
  //   - TENANT_PROBLEM_LIBRARY 承租单位的「高频隐患短语」95 条（前端常量 + 后端副本，单测校验一致）
  // 规则库页面展示的是后者，所以这里检查前端常量条数，而不是接口返回。
  console.log('\n== 4. 规则库 ==');
  r = await call('/api/phrases');
  const phraseCount = Array.isArray(r.json.data) ? r.json.data.length : 0;
  check('inspection phrases endpoint works', r.json.ok && phraseCount > 0, { count: phraseCount });

  const appJs = fs.readFileSync(
    path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
  const libStart = appJs.indexOf('TENANT_PROBLEM_LIBRARY');
  const libEnd = appJs.indexOf('];', libStart);
  const libSeg = libStart >= 0 && libEnd > libStart ? appJs.slice(libStart, libEnd) : '';
  // 每条是 ['短语', '建议']，按行首的 [' 计数
  const libCount = (libSeg.match(/\n\s*\['/g) || []).length;
  check('tenant problem library has 95 entries', libCount === 95, { count: libCount });

  const rulesStart = appJs.indexOf('TENANT_ADVICE_RULES');
  check('tenant advice rules defined', rulesStart >= 0, { found: rulesStart >= 0 });

  // ---- 5. 备份 ----
  console.log('\n== 5. 备份与鉴权 ==');
  // 备份返回的是完整 zip 流（几百 MB），必须先验证未登录被拦住，
  // 否则一发起请求就会把整个 zip 拉进内存。
  const saved0 = SESSION;
  SESSION = null;
  const noAuthBackup = await fetch(BASE + '/api/backup');
  check('unauth backup rejected 401', noAuthBackup.status === 401,
    { status: noAuthBackup.status });
  // 未登录一定要把响应体读掉/丢弃，避免连接挂住
  await noAuthBackup.body?.cancel();
  SESSION = saved0;

  // 已登录：只读前 1MB 就断开，验证响应是 zip 且体积合理
  const authBackup = await fetch(BASE + '/api/backup', {
    headers: { 'X-Session': SESSION },
  });
  check('auth backup status 200', authBackup.status === 200, { status: authBackup.status });
  check('auth backup content-type zip',
    (authBackup.headers.get('content-type') || '').includes('zip'),
    { ct: authBackup.headers.get('content-type') });
  check('auth backup has filename',
    !!authBackup.headers.get('content-disposition'),
    { cd: authBackup.headers.get('content-disposition') });

  // 流式读前若干块就取消，避免把 300MB 全拉下来
  let headBytes = Buffer.alloc(0);
  const reader = authBackup.body.getReader();
  while (headBytes.length < 64 * 1024) {
    const { done, value } = await reader.read();
    if (done) break;
    headBytes = Buffer.concat([headBytes, Buffer.from(value)]);
  }
  await reader.cancel();
  check('backup starts with PK zip magic',
    headBytes[0] === 0x50 && headBytes[1] === 0x4b,
    { magic: headBytes.slice(0, 2).toString('hex') });

  // ---- 6. 版本 / 数据版本 ----
  console.log('\n== 6. 版本信息 ==');
  r = await call('/api/version');
  check('version has data_version', typeof r.json.data?.data_version === 'number', r.json.data);
  check('version update_configured is bool', typeof r.json.data?.update_configured === 'boolean', r.json.data);

  // ---- 7. 鉴权边界 ----
  console.log('\n== 7. 鉴权边界 ==');
  const saved = SESSION;
  SESSION = null;
  r = await call('/api/projects');
  check('unauth rejected 401', r.status === 401 && r.json.need_login === true, r);
  r = await call('/api/export/word', { project: PROJ, month });
  check('unauth export rejected', r.status === 401, r);
  SESSION = saved;

  // ---- 汇总 ----
  console.log(`\n${'='.repeat(50)}`);
  console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
  if (failures.length) {
    console.log('\n失败项：');
    failures.forEach(f => console.log('  - ' + f));
  }
  process.exit(fail ? 1 : 0);
})();