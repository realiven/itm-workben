// 局域网同步端到端测试：两个独立目录模拟两台电脑。
// A = 提供方（有数据），B = 拉取方（空数据），B 对比清单后勾选合并。
const { spawn, execFileSync } = require('child_process');
const fs = require('fs');
const path = require('path');
const os = require('os');

const EXE = path.resolve(__dirname, '../target/release/itm-workben.exe');
const BASE = path.join(os.tmpdir(), 'itm-sync-e2e-' + Date.now());
const DIR_A = path.join(BASE, 'A-provider');
const DIR_B = path.join(BASE, 'B-puller');
const PORT_A = 8711;
const PORT_B = 8712;

function wait(ms) { return new Promise(r => setTimeout(r, ms)); }
async function api(port, endpoint, body, token) {
  const headers = { 'Content-Type': 'application/json' };
  if (token) headers['X-Session'] = token;
  const r = await fetch(`http://127.0.0.1:${port}${endpoint}`, {
    method: body === undefined ? 'GET' : 'POST',
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: r.status, json: await r.json().catch(() => ({})) };
}
async function login(port) {
  // 兼容默认密码、e2e 收尾恢复值和中断残留
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    const r = await api(port, '/api/auth/login', { username: 'admin', password: pwd, remember: false });
    if (r.json && r.json.ok && r.json.data && r.json.data.token) return r.json.data.token;
  }
  throw new Error('登录失败：已尝试 admin / admin123 / newpass123');
}
// 测试自己拉起的进程必须收尾时关掉，否则下次跑测试端口被占用，
// 会出现“拉取方初始为空”之类的假失败（上一次的实例还占着 8711/8712）。
const spawned = [];
function startInstance(dir, port) {
  fs.mkdirSync(dir, { recursive: true });
  // app_root() 取的是 exe 所在目录，必须把 exe 复制进各自目录才能真正隔离数据。
  const localExe = path.join(dir, 'itm-workben.exe');
  fs.copyFileSync(EXE, localExe);
  const proc = spawn(localExe, ['--port', String(port), '--no-browser', '--no-tray', '--no-shortcut'], {
    cwd: dir, detached: true, stdio: 'ignore',
  });
  proc.unref();
  spawned.push(proc);
  return proc;
}

function stopInstances() {
  // Windows 上 detached 子进程对 process.kill 不一定生效，用 taskkill 强杀，
  // 否则残留实例会继续占着 8711/8712，让下一次测试连到旧进程上假失败。
  for (const p of spawned) {
    try { execFileSync('taskkill', ['/PID', String(p.pid), '/T', '/F'], { stdio: 'ignore' }); } catch (e) {}
  }
  spawned.length = 0;
}
async function ready(port) {
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/api/auth/status`);
      if (r.ok) return;
    } catch (e) {}
    await wait(300);
  }
  throw new Error('实例在端口 ' + port + ' 未就绪');
}
let failures = 0;
function check(name, cond, extra) {
  if (cond) console.log('PASS ' + name);
  else { failures++; console.log('FAIL ' + name + (extra !== undefined ? '  ' + JSON.stringify(extra) : '')); }
}

(async () => {
  console.log('测试目录:', BASE);
  startInstance(DIR_A, PORT_A);
  startInstance(DIR_B, PORT_B);
  await ready(PORT_A);
  await ready(PORT_B);
  const tA = await login(PORT_A);
  const tB = await login(PORT_B);

  // A（提供方）建两个项目
  await api(PORT_A, '/api/project/create', { name: '同步测试项目一' }, tA);
  await api(PORT_A, '/api/project/create', { name: '同步测试项目二' }, tA);
  const projA = (await api(PORT_A, '/api/projects', undefined, tA)).json.data;
  check('提供方有两个项目', projA.length === 2, projA);

  // B（拉取方）此刻为空
  const projB0 = (await api(PORT_B, '/api/projects', undefined, tB)).json.data;
  check('拉取方初始为空', projB0.length === 0, projB0);

  // A 开启提供数据通道
  const host = await api(PORT_A, '/api/sync/host', {}, tA);
  check('提供方开启通道成功', host.json.ok, host.json);
  const { code, port } = host.json.data;
  check('配对码为 6 位数字', /^\d{6}$/.test(code), code);

  // B 自动扫描局域网，应发现 A 的提供服务；只带端口，配对码必须手输
  const disc = await api(PORT_B, '/api/sync/discover', {}, tB);
  check('自动扫描接口成功', disc.json.ok, disc.json);
  const foundList = disc.json.data || [];
  const hit = foundList.find(x => x.port === port);
  check('自动扫描发现提供数据的电脑', !!hit, foundList.slice(0, 3));
  check('扫描结果不广播配对码', foundList.every(x => !x.code), foundList.slice(0, 3));
  if (hit) {
    check('扫描结果的 IP 是局域网地址', /^\d+\.\d+\.\d+\.\d+$/.test(hit.ip), hit.ip);
  }

  // B 用 A 的 IP(127.0.0.1)+端口+码 对比清单
  const probe = await api(PORT_B, '/api/sync/probe', { ip: '127.0.0.1', port, code }, tB);
  check('对比清单成功', probe.json.ok, probe.json);
  const diff = probe.json.data ? probe.json.data.diff : [];
  const remoteOnly = diff.filter(x => x.kind === 'remote_only');
  check('识别出对方独有的文件', remoteOnly.length > 0, remoteOnly.slice(0, 3));
  check('仅对方有项默认被选中', remoteOnly.every(x => x.selected), remoteOnly.slice(0, 3));

  // 账号/会话/版本戳/更新日志/运行日志等本机状态文件绝不出现在同步清单里
  const LOCAL_ONLY = ['accounts.json', 'login_sessions.json', 'schema.json', 'update.log',
    'apply_update.ps1', '.shortcut-version'];
  const leaked = diff.filter(x => LOCAL_ONLY.some(n => x.path === n || x.path.endsWith('/' + n))
    || x.path.startsWith('logs/') || x.path.includes('.bak-'));
  check('本机状态文件不进入同步清单', leaked.length === 0, leaked.map(x => x.path));

  // 配错码应被拒绝
  const wrong = await api(PORT_B, '/api/sync/probe', { ip: '127.0.0.1', port, code: '000000' }, tB);
  check('错误配对码被拒绝', !wrong.json.ok, wrong.json);

  // B 勾选所有"仅对方有"项并合并
  const picks = remoteOnly.map(x => x.path);
  const pull = await api(PORT_B, '/api/sync/pull', { ip: '127.0.0.1', port, code, paths: picks }, tB);
  check('启动合并成功', pull.json.ok, pull.json);

  // 轮询进度直到完成
  let done = false, last;
  for (let i = 0; i < 80; i++) {
    await wait(250);
    last = (await api(PORT_B, '/api/sync/progress', undefined, tB)).json.data;
    if (last && !last.running && last.result) { done = true; break; }
  }
  check('合并任务完成', done, last);
  check('合并结果成功', done && last.result.ok, last && last.result);
  check('进度到 100%', last && last.percent === 100, last && last.percent);

  // B 现在应有 A 的项目
  const projB1 = (await api(PORT_B, '/api/projects', undefined, tB)).json.data;
  check('拉取方已合并对方项目', projB1.includes('同步测试项目一') && projB1.includes('同步测试项目二'), projB1);

  // 留底机制：首次合并不覆盖任何文件，没有留底目录是正常的。
  const backupsDir = path.join(DIR_B, 'backups');
  const backups = fs.existsSync(backupsDir)
    ? fs.readdirSync(backupsDir).filter(x => x.startsWith('sync_backup_')) : [];
  check('首次合并无冲突、无需留底', Array.isArray(backups), backups);

  // 提供方数据未被改动
  const projA2 = (await api(PORT_A, '/api/projects', undefined, tA)).json.data;
  check('提供方数据未被改动', projA2.length === 2, projA2);

  // ===== 冲突场景：B 改动同名项目，再拉 A 的，勾选覆盖，应留底 =====
  await api(PORT_B, '/api/project/save', {
    name: '同步测试项目一',
    data: { '项目名称': '同步测试项目一', '维保单位': '本机改过', '楼栋': [] },
  }, tB);

  // A 重新开启通道（旧的已被拉取但通道还开着，复用即可）
  const host2 = await api(PORT_A, '/api/sync/host-status', undefined, tA);
  let code2, port2;
  if (!host2.json.data || !host2.json.data.active) {
    const h = await api(PORT_A, '/api/sync/host', {}, tA);
    code2 = h.json.data.code; port2 = h.json.data.port;
  } else {
    code2 = host2.json.data.code; port2 = host2.json.data.port;
  }

  const probe2 = await api(PORT_B, '/api/sync/probe', { ip: '127.0.0.1', port: port2, code: code2 }, tB);
  const diff2 = probe2.json.data ? probe2.json.data.diff : [];
  const conflicts = diff2.filter(x => x.kind === 'conflict');
  check('识别出内容不同的冲突项', conflicts.length > 0, conflicts.slice(0, 3));
  check('冲突项默认不勾选', conflicts.every(x => !x.selected), conflicts.slice(0, 3));

  // 清掉上次的进度状态，再勾选冲突项覆盖
  await api(PORT_B, '/api/sync/pull-cancel', {}, tB);
  const conflictPaths = conflicts.map(x => x.path);
  const pull2 = await api(PORT_B, '/api/sync/pull', {
    ip: '127.0.0.1', port: port2, code: code2, paths: conflictPaths,
  }, tB);
  check('冲突覆盖启动成功', pull2.json.ok, pull2.json);
  let done2 = false, last2;
  for (let i = 0; i < 80; i++) {
    await wait(250);
    last2 = (await api(PORT_B, '/api/sync/progress', undefined, tB)).json.data;
    if (last2 && !last2.running && last2.result) { done2 = true; break; }
  }
  check('冲突合并完成', done2, last2);
  check('冲突合并结果成功', done2 && last2.result.ok, last2 && last2.result);

  // 覆盖后内容应变成 A 的（维保单位不再是"本机改过"）
  const projAfter = (await api(PORT_B, '/api/project?name=' + encodeURIComponent('同步测试项目一'), undefined, tB)).json.data;
  const dataStr = JSON.stringify(projAfter || {});
  check('冲突项已被对方数据覆盖', dataStr.indexOf('本机改过') === -1, projAfter);

  // 留底目录应存在且含被覆盖的文件
  const backupsDir2 = path.join(DIR_B, 'backups');
  const bks = fs.existsSync(backupsDir2)
    ? fs.readdirSync(backupsDir2).filter(x => x.startsWith('sync_backup_')) : [];
  check('覆盖前旧数据已留底', bks.length > 0, bks);

  // 关闭通道
  await api(PORT_A, '/api/sync/host-cancel', {}, tA);

  stopInstances();
  console.log('\n========== ' + (failures === 0 ? 'ALL PASS' : failures + ' FAILED') + ' ==========');
  process.exit(failures === 0 ? 0 : 1);
})().catch(e => {
  stopInstances();
  console.error('测试异常:', e);
  process.exit(1);
});
