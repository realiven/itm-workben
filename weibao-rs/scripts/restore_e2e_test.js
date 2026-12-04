// 备份 -> 篡改 -> 恢复 端到端验证（在临时数据目录的独立实例上跑，不碰真实数据）
// 用法：node restore_e2e_test.js http://127.0.0.1:8611
const fs = require('fs');
const BASE = process.argv[2] || 'http://127.0.0.1:8611';
let SESSION = null;
let failed = 0;
function check(name, cond, detail) {
  console.log((cond ? 'PASS ' : 'FAIL ') + name + (cond || detail === undefined ? '' : ' :: ' + JSON.stringify(detail)));
  if (!cond) failed++;
}
async function call(path, body) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (SESSION) headers['X-Session'] = SESSION;
  const r = await fetch(BASE + path, { method: body === undefined ? 'GET' : 'POST', headers, body: body === undefined ? undefined : JSON.stringify(body) });
  const text = await r.text();
  let json; try { json = JSON.parse(text); } catch { json = text; }
  return { status: r.status, json };
}
(async () => {
  // 密码可能是 admin（默认）、admin123（e2e 收尾恢复值）或 newpass123（上一轮中断残留）
  let r = null;
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    r = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (r.json && r.json.ok && r.json.data && r.json.data.token) break;
    r = null;
  }
  check('login', !!(r && r.json && r.json.ok), r);
  SESSION = r && r.json && r.json.data ? r.json.data.token : null;
  if (!SESSION) { console.log('ABORT: 无法登录'); process.exit(1); }

  const A = 'RESTORE_A_' + Date.now();
  const B = 'RESTORE_B_' + Date.now();

  // 1) 建立基线数据：A、B 两个项目 + A 的承租基础信息。
  //    先记录“当前已有项目”，后面只校验相对变化，绝不假设初始为 0 或 2。
  r = await call('/api/projects');
  const baseProjects = Array.isArray(r.json.data) ? r.json.data.slice() : [];
  await call('/api/project/create', { name: A });
  await call('/api/project/create', { name: B });
  r = await call('/api/tenant/base/save', { project: A, data: { '承租单位': ['甲', '乙'], '检查问题项': ['问题X'] } });
  check('seed tenant base', r.json.ok, r);
  r = await call('/api/projects');
  const before = JSON.parse(JSON.stringify(r.json.data || []));
  check('baseline includes A and B', before.includes(A) && before.includes(B), before);

  // 2) 备份：下载 zip
  const bk = await fetch(BASE + '/api/backup', { headers: { 'X-Session': SESSION } });
  check('backup status 200', bk.status === 200, bk.status);
  const buf = Buffer.from(await bk.arrayBuffer());
  check('backup is zip (PK)', buf[0] === 0x50 && buf[1] === 0x4b, buf.slice(0, 2));
  check('backup size > 0', buf.length > 0, buf.length);
  fs.writeFileSync('restore-test-backup.zip', buf);
  console.log('backup bytes = ' + buf.length);

  // 3) 篡改：删掉 A、B，确认它们确实消失（不假设总数为 0，可能还有别的项目）
  await call('/api/project/delete', { name: A });
  await call('/api/project/delete', { name: B });
  r = await call('/api/projects');
  const tampered = r.json.data || [];
  check('after tamper A and B gone', !tampered.includes(A) && !tampered.includes(B), tampered);

  // 4) 恢复：上传 zip
  const rs = await fetch(BASE + '/api/restore', {
    method: 'POST',
    headers: { 'Content-Type': 'application/zip', 'X-Session': SESSION },
    body: buf,
  });
  const rj = await rs.json().catch(() => ({}));
  check('restore ok', rs.status === 200 && rj.ok, rj);
  console.log('restore msg = ' + (rj.data || rj.error));

  // 5) 校验：项目回来了，且 A 的承租基础信息也回来了
  r = await call('/api/projects');
  const after = r.json.data;
  check('projects restored', after.includes(A) && after.includes(B), after);
  r = await call('/api/tenant/base?project=' + encodeURIComponent(A));
  check('tenant base restored', r.json.ok && r.json.data['承租单位'].length === 2, r.json);

  fs.unlinkSync('restore-test-backup.zip');
  console.log(failed === 0 ? '\nALL PASS' : '\n' + failed + ' FAILED');
  process.exit(failed === 0 ? 0 : 1);
})().catch(e => { console.error(e); process.exit(1); });
