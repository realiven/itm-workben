// 全功能实测：逐项调用 API，验证真实业务数据上的每个功能
// 用法：node feature_test.js [port] [dataRoot]
// 默认数据根 = 本脚本上两级的 itm-workben/（源码就在它的 weibao-rs/ 下）。
const fs = require('fs');
const path = require('path');

const PORT = process.argv[2] || '8520';
const BASE = `http://127.0.0.1:${PORT}`;
const PROJ = '示例项目';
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
  check('projects list', r.json.ok && r.json.data.includes(PROJ), r.json);

  r = await call('/api/project?name=' + encodeURIComponent(PROJ));
  check('project detail 24 buildings', r.json.ok && r.json.data['楼栋'].length === 24, {
    ok: r.json.ok, len: r.json.data?.['楼栋']?.length,
  });

  r = await call('/api/records?project=' + encodeURIComponent(PROJ) + '&month=2026-10');
  check('records 2026-10 has 24 buildings', r.json.ok && Object.keys(r.json.data || {}).length === 24,
    { count: Object.keys(r.json.data || {}).length });

  r = await call('/api/tenant/base?project=' + encodeURIComponent(PROJ));
  check('tenant base has units', r.json.ok && r.json.data['承租单位'].length > 0,
    { count: r.json.data?.['承租单位']?.length });

  r = await call('/api/tenant/records?project=' + encodeURIComponent(PROJ) + '&month=2026-11');
  const tenants = Object.keys(r.json.data || {});
  check('tenant records 11 units', r.json.ok && tenants.length === 11, { count: tenants.length });
  const abnormal = tenants.filter(t => r.json.data[t]['状态'] === '异常');
  check('tenant records have abnormal units', abnormal.length > 0, { abnormal: abnormal.length });

  r = await call('/api/standard');
  check('standard library loads', r.json.ok && r.json.data && Object.keys(r.json.data).length > 0);

  r = await call('/api/phrases');
  check('phrases loads', r.json.ok && Array.isArray(r.json.data) && r.json.data.length > 0,
    { count: r.json.data?.length });

  // ---- 2. Word 导出 ----
  console.log('\n== 2. Word 导出 ==');
  r = await call('/api/export/word', { project: PROJ, month: '2026-10' });
  check('export inspection record', r.json.ok && r.json.data?.filename, r.json);
  const inspectDoc = r.json.data?.filename;

  r = await call('/api/tenant/export/word', { project: PROJ, month: '2026-11' });
  check('export tenant report', r.json.ok && r.json.data?.filename, r.json);
  const tenantDoc = r.json.data?.filename;

  // 导出文件真实存在且是非空 zip（docx）
  for (const [label, name] of [['inspection', inspectDoc], ['tenant', tenantDoc]]) {
    if (!name) continue;
    const p = path.join(DATA_ROOT, 'outputs', name);
    const exists = fs.existsSync(p);
    let sizeOk = false, zipOk = false;
    if (exists) {
      const st = fs.statSync(p);
      sizeOk = st.size > 10_000;
      const fd = fs.openSync(p, 'r');
      const buf = Buffer.alloc(4);
      fs.readSync(fd, buf, 0, 4, 0);
      fs.closeSync(fd);
      zipOk = buf[0] === 0x50 && buf[1] === 0x4b;  // PK
    }
    check(`${label} docx valid (zip, >10KB)`, exists && sizeOk && zipOk,
      { exists, size: exists ? fs.statSync(p).size : 0, zipOk });
  }

  // 分节导出
  r = await call('/api/export/word', { project: PROJ, month: '2026-10', sections: ['summary'] });
  check('export partial sections', r.json.ok && r.json.data?.filename, r.json);

  // ---- 3. 照片服务 ----
  console.log('\n== 3. 照片服务 ==');
  const photoDir = path.join(DATA_ROOT, 'data/photos', PROJ, '2026-10', '1#公寓');
  const files = fs.existsSync(photoDir) ? fs.readdirSync(photoDir).filter(f => /\.(jpe?g|png)$/i.test(f)) : [];
  check('source photo exists', files.length > 0, { dir: photoDir, count: files.length });
  if (files.length) {
    const photoUrl = `/photo/${encodeURIComponent(PROJ)}/2026-10/${encodeURIComponent('1#公寓')}/${encodeURIComponent(files[0])}`;
    const resp = await fetch(BASE + photoUrl);
    const buf = Buffer.from(await resp.arrayBuffer());
    check('served photo OK (JPEG magic)', resp.ok && buf[0] === 0xFF && buf[1] === 0xD8,
      { status: resp.status, bytes: buf.length, magic: buf.slice(0, 2).toString('hex') });

    const tUrl = `/thumb/${encodeURIComponent(PROJ)}/2026-10/${encodeURIComponent('1#公寓')}/${encodeURIComponent(files[0])}`;
    const tResp = await fetch(BASE + tUrl);
    const tBuf = Buffer.from(await tResp.arrayBuffer());
    check('served thumbnail OK', tResp.ok && tBuf.length > 100, { status: tResp.status, bytes: tBuf.length });
  }

  // 承租照片
  const tPhotoDir = path.join(DATA_ROOT, 'data/tenant_photos', PROJ, '2026-11', '平价超市');
  const tFiles = fs.existsSync(tPhotoDir) ? fs.readdirSync(tPhotoDir).filter(f => /\.jpe?g$/i.test(f)) : [];
  check('tenant photo exists', tFiles.length > 0, { count: tFiles.length });
  if (tFiles.length) {
    const u = `/tphoto/${encodeURIComponent(PROJ)}/2026-11/${encodeURIComponent('平价超市')}/${encodeURIComponent(tFiles[0])}`;
    const resp = await fetch(BASE + u);
    check('served tenant photo OK', resp.ok, { status: resp.status });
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
  r = await call('/api/export/word', { project: PROJ, month: '2026-10' });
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