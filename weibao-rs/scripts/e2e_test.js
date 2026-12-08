// itm-workben API/E2E 回归测试（需要先启动工作台）
// 用法：node e2e_test.js http://127.0.0.1:8599
const BASE = process.argv[2] || 'http://127.0.0.1:8599';
const DATA_ROOT = process.argv[3] || require('path').resolve(__dirname, '..');
const fs = require('fs');

// 登录后拿到的会话令牌；业务接口全部要求 X-Session。
let SESSION = null;

let failed = 0;
function check(name, cond, detail) {
  if (cond) {
    console.log('PASS ' + name);
  } else {
    failed++;
    console.log('FAIL ' + name + (detail === undefined ? '' : ' :: ' + JSON.stringify(detail)));
  }
}

async function call(path, body) {
  const headers = {};
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  if (SESSION) headers['X-Session'] = SESSION;
  const opts = body === undefined
    ? { method: 'GET', headers }
    : { method: 'POST', headers, body: JSON.stringify(body) };
  const r = await fetch(BASE + path, opts);
  const text = await r.text();
  let json;
  try { json = JSON.parse(text); } catch { json = text; }
  return { status: r.status, json };
}

// 未登录访问业务接口必须被拦住，且带上 need_login 标记。
// 用真实存在的业务接口，否则 404 也会让断言"通过"，变成假通过。
async function assertAuthGuard() {
  const saved = SESSION;
  SESSION = null;
  const r = await call('/api/projects');
  SESSION = saved;
  check(
    'unauthenticated api returns 401',
    r.status === 401 && r.json && r.json.need_login === true,
    r
  );
}

// 测试账号密码可能是默认 admin、测试恢复值 admin123，或上一轮中断留下的 newpass123。
// 每次都按顺序尝试，避免测试顺序或残留状态互相影响。
const TEST_PWDS = ['admin', 'admin123', 'newpass123'];
let CURRENT_PWD = null;

async function login() {
  for (const pwd of TEST_PWDS) {
    const r = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (r.json && r.json.ok && r.json.data && r.json.data.token) {
      SESSION = r.json.data.token;
      CURRENT_PWD = pwd;
      console.log('PASS login' + (pwd === 'admin' ? '' : `（当前密码 ${pwd}）`));
      return true;
    }
  }
  console.log('FAIL login :: 已尝试 admin / admin123 / newpass123');
  failed++;
  return false;
}

const TINY_JPEG = '/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==';

(async () => {
  const stamp = Date.now();
  const proj = 'E2E_' + stamp;
  const other = 'E2E_OTHER_' + stamp;

  await assertAuthGuard();
  if (!(await login())) {
    console.log('ABORT: 登录失败，后续业务接口无法验证');
    process.exit(1);
  }

  let r = await call('/api/version');
  const ver = r.json.data || {};
  // 脚本里有些断言只适用于 1.2.1+（复用令牌、整改人入库等）。
  // 在旧版（如 in-use 1.2.0）上跑时按能力跳过，不能记成产品 FAIL。
  const vp = String(ver.current || '0').split('.').map((x) => parseInt(x, 10) || 0);
  const is121 = vp[0] > 1 || (vp[0] === 1 && (vp[1] > 2 || (vp[1] === 2 && vp[2] >= 1)));
  check('version exposes current', !!ver.current, ver);
  check(
    'version exposes data_version',
    typeof ver.data_version === 'number' && ver.data_version === ver.data_version_supported,
    ver
  );
  check(
    'version exposes update_configured flag',
    typeof ver.update_configured === 'boolean',
    ver
  );

  r = await call('/api/project/create', { name: proj });
  check('create project', r.json.ok, r);
  await call('/api/project/create', { name: other });

  if (!is121) {
    console.log(`SKIP 1.2.1-only assertions（当前版本 ${ver.current}）`);
  } else {
    // 自动登录带旧令牌时应复用，不再每次轮换（会话过期旧弹窗恢复的前提）。
    r = await call('/api/auth/auto', {});
    check('auto login reuses current valid token', r.json.ok && r.json.data.token === SESSION, r);

    // 台账新增整改人：只追加到项目人员库，且重复添加不会出现两条。
    r = await call('/api/project/staff/add', { project: proj, name: '整改人甲' });
    check('staff added to project library', r.json.ok && r.json.data.includes('整改人甲'), r);
    r = await call('/api/project/staff/add', { project: proj, name: '整改人甲' });
    check('staff add is deduped', r.json.ok && r.json.data.filter((x) => x === '整改人甲').length === 1, r);
    r = await call('/api/project?name=' + encodeURIComponent(proj));
    check('staff persisted in project', r.json.ok && (r.json.data['人员库'] || []).includes('整改人甲'), r);
  }

  r = await call('/api/tenant/base/save', {
    project: proj,
    data: { '承租单位': ['E2E甲', 'E2E乙'], '检查问题项': ['问题A', '问题B'] },
  });
  check('tenant base save', r.json.ok && r.json.data['承租单位'].length === 2, r);

  r = await call('/api/tenant/base/save', {
    project: proj,
    data: { '承租单位': ['A/B', 'A:B'], '检查问题项': [] },
  });
  check('sanitized name collision rejected', r.json.ok === false, r);

  r = await call('/api/tenant/library');
  const origLib = r.json.data;
  check('tenant library read', r.json.ok && Array.isArray(origLib) && origLib.length > 0, r);
  const customLib = origLib.concat([['E2E临时短语', 'E2E临时建议：立即整改。']]);
  r = await call('/api/tenant/library/save', { rules: customLib });
  check('tenant library save', r.json.ok && r.json.data.length === origLib.length + 1, r);
  r = await call('/api/tenant/library/save', { rules: [] });
  check('empty library rejected', r.json.ok === false, r);
  r = await call('/api/tenant/library/save', { rules: origLib });
  check('tenant library restore', r.json.ok && r.json.data.length === origLib.length, r);

  r = await call('/api/tenant/records/save', {
    project: proj, month: '2026-11', date: '2026-11-31',
    records: { 'E2E甲': { '状态': '异常', '问题项': ['问题A'] } },
  });
  check('invalid calendar date rejected', r.json.ok === false, r);

  r = await call('/api/tenant/records/save', {
    project: proj, month: '2026-11', date: '2026-11-05',
    records: {
      'E2E甲': { '日期': '', '状态': '未检查' },
      'E2E乙': { '日期': '2026-11-06', '状态': '异常', '问题项': ['问题A', '问题A', '问题B'], '整改建议': '建议更换灭火器并复查。' },
    },
  });
  check('tenant records save', r.json.ok, r);

  r = await call('/api/tenant/records?project=' + encodeURIComponent(proj) + '&month=2026-11');
  const recs = r.json.data || {};
  check('unchecked status kept', recs['E2E甲'].状态 === '未检查' && recs['E2E甲'].日期 === '', recs['E2E甲']);
  check('problems deduped', recs['E2E乙'].问题项.length === 2, recs['E2E乙']);
  check('rectification advice saved', recs['E2E乙'].整改建议 === '建议更换灭火器并复查。', recs['E2E乙']);

  r = await call('/api/tenant/photo/upload', {
    project: proj, month: '2026-11', tenant: 'E2E乙',
    files: [{ name: 'e2e.jpg', data: TINY_JPEG }],
  });
  check('tenant photo upload', r.json.ok && r.json.data.saved === 1, r);

  r = await call('/api/tenant/photo/upload', {
    project: proj, month: '2026-11', tenant: 'E2E乙',
    files: [{ name: 'bad.jpg', data: Buffer.from('not an image').toString('base64') }],
  });
  check('corrupt image rejected', r.json.ok && r.json.data.saved === 0 && r.json.data.failed.length === 1, r);

  r = await call('/api/tenant/records/save', {
    project: proj, month: '2026-11', date: '2026-11-05',
    records: { 'E2E甲': { '日期': '2026-11-07', '状态': '正常', '问题项': [], '整改建议': '' } },
  });
  check('normal record save', r.json.ok && r.json.data.records['E2E甲'].状态 === '正常', r);

  r = await call('/api/tenant/photo/upload', {
    project: proj, month: '2026-11', tenant: 'E2E甲',
    files: [{ name: 'normal.jpg', data: TINY_JPEG }],
  });
  check('normal tenant photo upload', r.json.ok && r.json.data.saved === 1, r);

  r = await call('/api/tenant/records?project=' + encodeURIComponent(proj) + '&month=2026-11');
  check('normal photo kept', (r.json.data['E2E甲']._photos || []).length === 1, r.json.data['E2E甲']);

  r = await call('/api/tenant/rename', { project: proj, old: 'E2E乙', new: 'E2E乙新' });
  check('tenant rename', r.json.ok && r.json.data === 'E2E乙新', r);
  r = await call('/api/tenant/records?project=' + encodeURIComponent(proj) + '&month=2026-11');
  check('tenant rename migrated record', !!r.json.data['E2E乙新'] && !r.json.data['E2E乙'], r);

  r = await call('/api/tenant/template/save', {
    project: proj,
    '报告标题': 'E2E报告',
    '检查单位': '测试单位',
    '检查人员': '测试人',
    '报告说明': '第一段\n第二段',
    '默认整改建议': '请按报告要求限期整改并复查。',
    '结尾说明': '结尾一\n结尾二',
    '附现场照片': true,
  });
  check('project template save', r.json.ok, r);
  r = await call('/api/tenant/template?project=' + encodeURIComponent(other));
  check('template is per project', r.json.data['报告标题'] !== 'E2E报告', r);

  r = await call('/api/tenant/template/save', {
    project: proj, '报告标题': '标题\u0001测试', '报告说明': '说明\u0001文字',
    '检查单位': '', '检查人员': '', '结尾说明': '', '附现场照片': true,
  });
  check('template control chars cleaned', r.json.ok && !/\u0001/.test(JSON.stringify(r.json.data)), r);

  r = await call('/api/tenant/export/word', { project: proj, month: '2026-11' });
  check('tenant export', r.json.ok && r.json.data.filename, r);
  if (r.json.ok) {
    fs.writeFileSync('e2e-report.txt', r.json.data.filename);
    const buf = fs.readFileSync(DATA_ROOT + '/outputs/' + r.json.data.filename);
    check('exported docx is zip', buf[0] === 0x50 && buf[1] === 0x4b, buf.slice(0, 4));
  }

  // 备份含全部客户数据，必须登录才能下载。
  // E2E 目录是隔离的临时数据，体积很小，可以直接整包读。
  const noAuth = await fetch(BASE + '/api/backup');
  check('backup requires login', noAuth.status === 401, noAuth.status);
  await noAuth.body?.cancel();

  const br = await fetch(BASE + '/api/backup', { headers: { 'X-Session': SESSION } });
  const buf = Buffer.from(await br.arrayBuffer());
  check('backup zip', br.status === 200 && buf[0] === 0x50 && buf[1] === 0x4b, br.status);

  r = await call('/api/project/delete', { name: other });
  check('project delete moves to trash', r.json.ok && /回收站/.test(r.json.data), r);
  await call('/api/project/create', { name: other });
  r = await call('/api/tenant/base?project=' + encodeURIComponent(other));
  check('recreated project is clean', r.json.ok && r.json.data['承租单位'].length === 0, r);

  // ---- 改密码（必须放在最后：改完当前会话会失效）----
  // 上一轮若在改密中途中断，密码可能停在 newpass123；先回到稳定的测试密码，
  // 否则「新旧密码相同」会让后面的断言失真。
  let origPwd = CURRENT_PWD;
  if (origPwd === 'newpass123') {
    await call('/api/auth/password', { old: 'newpass123', new: 'admin123' });
    const relog = await call('/api/auth/login', { username: 'admin', password: 'admin123' });
    SESSION = relog.json && relog.json.data ? relog.json.data.token : SESSION;
    origPwd = 'admin123';
  }
  const origToken = SESSION;
  r = await call('/api/auth/password', { old: 'wrong-old', new: 'newpass123' });
  check('wrong old password rejected', r.json.ok === false, r);

  r = await call('/api/auth/password', { old: origPwd, new: '123' });
  check('short new password rejected', r.json.ok === false, r);

  r = await call('/api/auth/password', { old: origPwd, new: 'newpass123' });
  check('change password ok', r.json.ok === true, r);

  // 改密后旧令牌必须立即失效
  SESSION = origToken;
  r = await call('/api/project/list');
  check('old session invalidated after password change', r.status === 401, r);

  // 新密码可登录，旧密码不能
  SESSION = null;
  r = await call('/api/auth/login', { username: 'admin', password: origPwd });
  check('old password no longer works', r.json.ok === false, r);
  r = await call('/api/auth/login', { username: 'admin', password: 'newpass123' });
  check('new password works', r.json.ok === true && !!r.json.data.token, r);
  SESSION = r.json && r.json.data ? r.json.data.token : null;

  // 收尾：统一恢复到 6 位测试密码 admin123，后续脚本会自动兼容。
  // 默认密码 admin 只有 5 位，改密接口要求至少 6 位，无法改回。
  r = await call('/api/auth/password', { old: 'newpass123', new: 'admin123' });
  check('password restored to test default admin123', r.json.ok === true, r);

  console.log('\nTOTAL FAIL ' + failed);
  process.exit(failed ? 1 : 0);
})();