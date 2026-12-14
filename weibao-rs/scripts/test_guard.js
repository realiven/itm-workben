'use strict';
// 所有会写数据的测试脚本，启动前必须先调用这里。
// 只有 /api/version 返回 isolated=true（exe 名含 -dev/-test）的实例才允许测试，
// 防止测试脚本误连正式实例，把 E2E_/RESTORE_/测试项目 写进真实数据。
module.exports = async function ensureIsolated(base) {
  const url = String(base || '').replace(/\/+$/, '');
  let data = null;
  try {
    const r = await fetch(url + '/api/version');
    const j = await r.json();
    data = j && j.data;
  } catch (e) {
    console.error('ABORT: 无法连接目标实例 ' + url + '：' + e.message);
    process.exit(2);
  }
  if (!data || data.isolated !== true) {
    console.error('ABORT: 目标实例不是隔离测试实例（/api/version isolated != true）。');
    console.error('拒绝在正式数据上运行测试；正式实例只允许真实业务操作。');
    console.error('请用 .runtime/cache/itm-workben-test.exe --no-sync --port 8699 启动测试实例。');
    process.exit(2);
  }
  console.log('PASS target is isolated test instance (' + url + ')');
};
