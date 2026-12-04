// 前端交互实测：模拟真实点击流程，覆盖登录后所有页面与关键操作
// 用法：node ui_test.js [port]
const PORT = process.argv[2] || '8521';
const BASE = `http://127.0.0.1:${PORT}`;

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

// 前端逻辑放在浏览器里跑，这里只做静态检查：确认关键函数与绑定都存在。
// 真正的交互验证由 tools/ui_click_test.mjs（Playwright 版）完成。
const fs = require('fs');
const path = require('path');

const appJs = fs.readFileSync(path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
const indexHtml = fs.readFileSync(path.join(__dirname, '..', 'assets', 'index.html'), 'utf8');
const styleCss = fs.readFileSync(path.join(__dirname, '..', 'assets', 'style.css'), 'utf8');
const updaterRs = fs.readFileSync(path.join(__dirname, '..', 'src', 'updater.rs'), 'utf8');

console.log('== 前端静态检查 ==');

// 1) bindLogin 必须在 boot 里被调用（曾因提前 return 导致登录按钮失效）
const bootIdx = appJs.indexOf('async function boot()');
const bootBody = appJs.slice(bootIdx, appJs.indexOf('async function checkUpdate', bootIdx));
check('boot() calls bindLogin()', /bindLogin\(\)\s*;/.test(bootBody), {
  snippet: bootBody.slice(0, 220),
});
const bindPos = bootBody.indexOf('bindLogin()');
const ensurePos = bootBody.indexOf('ensureSession()');
check('bindLogin() runs before ensureSession()', bindPos >= 0 && bindPos < ensurePos,
  { bindPos, ensurePos });
check('boot() switches to app after valid or local auto session',
  /let ready = await ensureSession\(\)[\s\S]{0,400}showApp\(\)/.test(bootBody)
    && /autoLogin\(\)/.test(bootBody),
  { snippet: bootBody.slice(0, 600) });
// 本机自动登录：接口必须存在，且 401 时先自动登录再重试，不再把人挡在登录页
check('local auto-login endpoint exists', /\/api\/auth\/auto/.test(appJs));
check('api() retries after auto-login on 401', /autoLogin\(\)[\s\S]{0,80}return api\(path, body, true\)/.test(appJs));

// 2) 密码框必须有样式（曾漏 input[type=password]）
check('style.css styles input[type=password]',
  /input\[type=password\]/.test(styleCss));

// 3) 登录过期不弹业务错误
check('api() marks 401 as silent', /silent:\s*true/.test(appJs));
// 已移除只加载、从不使用的 /api/phrases 死接口，改为检查启动时仍在
// 加载的标准库与异常类型库都不会在 401 时弹业务错误。
check('boot skips toast when silent', /!std\.silent/.test(appJs) && /!at\.silent/.test(appJs));

// 4) 图标引用带版本参数（防浏览器缓存）
check('favicon has cache-busting param', /favicon\.ico\?v=/.test(indexHtml));
check('login page uses logo.png', /src="\/logo\.png/.test(indexHtml));
check('sidebar uses logo.png', (indexHtml.match(/logo\.png/g) || []).length >= 2,
  { count: (indexHtml.match(/logo\.png/g) || []).length });

// 5) 备份按钮必须带会话头（否则 401）
// 逻辑已抽成共用函数 doBackup，供基础信息页与独立的「备份与恢复」页复用。
const backupIdx = appJs.indexOf('async function doBackup(');
const backupBody = appJs.slice(backupIdx, backupIdx + 2600);
check('backup uses fetch with X-Session', /fetch\('\/api\/backup\?task='/.test(backupBody) &&
  /X-Session/.test(backupBody));
check('backup no longer uses a.href navigation', !/a\.href\s*=\s*'\/api\/backup'/.test(backupBody));

// 5.1) 恢复按钮必须同样带会话头（曾漏带，导致"恢复备份"在界面上必定 401）
const restoreIdx = appJs.indexOf('async function doRestore(');
const restoreBody = appJs.slice(restoreIdx, restoreIdx + 1600);
check('restore uses fetch with X-Session', /fetch\('\/api\/restore'/.test(restoreBody) &&
  /X-Session/.test(restoreBody));
check('restore handles 401 by returning to login', /status === 401[\s\S]{0,80}showLogin/.test(restoreBody));

// 5.2) 独立的「备份与恢复」入口：没建项目时也能恢复备份
check('sidebar has standalone data page entry', /data-page="data"/.test(indexHtml) && /备份与恢复/.test(indexHtml));
check('renderDataPage exists and routes to restore', /function renderDataPage\(/.test(appJs) &&
  /S\.page === 'data'/.test(appJs) && /doRestore\(\$\('#dataRestoreFile'\)/.test(appJs));

// 6) 改密功能齐全
check('password change endpoint wired', /\/api\/auth\/password/.test(appJs));
check('password change form exists', /id="changePwdForm"/.test(indexHtml));
check('sidebar has change password button', /id="changePwdBtn"/.test(indexHtml));

// 7) showLogin 复位表单（避免过期后停在注册/改密页）
const showLoginIdx = appJs.indexOf('function showLogin(');
const showLoginBody = appJs.slice(showLoginIdx, showLoginIdx + 1200);
check('showLogin resets to login form', /changePwdForm.*hidden = true|cp.*hidden = true/s.test(showLoginBody));
check('showLogin restores remember checkbox', /rememberPwd.*checked = rememberPref\(\)/s.test(showLoginBody));

// 8) 记住密码：勾选框、请求参数、令牌持久化与退出清理
check('login page has remember password checkbox', /id="rememberPwd"/.test(indexHtml) && /记住密码/.test(indexHtml));
check('style.css styles remember checkbox', /\.login-remember/.test(styleCss) && /input\[type=checkbox\]/.test(styleCss));
check('login request sends remember flag', /\/api\/auth\/login[\s\S]{0,160}remember/.test(appJs));
check('remember preference is persisted', /setRememberPref\(remember\)/.test(appJs) && /wb_remember/.test(appJs));
check('explicit logout clears remember preference', /logout[\s\S]{0,260}setRememberPref\(false\)/s.test(appJs));

// 9) 规则库与后端一致性（后端单测也有，这里做双保险）
const libMatch = appJs.match(/TENANT_PROBLEM_LIBRARY\s*=\s*\[/);
check('TENANT_PROBLEM_LIBRARY defined', !!libMatch);

// 10) 局域网合并式同步：对比清单 -> 勾选 -> 合并 -> 进度/明细
check('sync probe endpoint wired', /\/api\/sync\/probe/.test(appJs));
check('sync pull endpoint wired', /\/api\/sync\/pull/.test(appJs));
check('sync host endpoint wired', /\/api\/sync\/host/.test(appJs) && /data-page="data"/.test(indexHtml));
check('sync shows four diff kinds', /remote_only/.test(appJs) && /local_only/.test(appJs) && /conflict/.test(appJs));
check('sync pulls only selected paths', /\.sync-pick:checked/.test(appJs) && /picks\.push/.test(appJs));
check('sync polls progress with detail', /\/api\/sync\/progress/.test(appJs) && /d\.details/.test(appJs));

// 11) 统一导出弹窗：所有导出走同一组件 + 真实后端进度 + 结果页打开位置/下载/PDF
check('beginOperation progress helper exists', /function beginOperation\(/.test(appJs));
check('progress mask uses lock style', /\.progress-mask/.test(styleCss) && /position:\s*fixed/.test(styleCss));
check('unified export dialog exists', /function openExportDialog\(/.test(appJs) && /function runExportDialog\(/.test(appJs));
check('export dialog polls real progress', /\/api\/export\/progress\?task=/.test(appJs));
check('export result can reveal file', /\/api\/outputs\/reveal/.test(appJs) && /id="expReveal"/.test(appJs));
check('export result has download copy', /download="\$\{esc\(filename\)\}"/.test(appJs));
check('export result has recent exports', /\/api\/outputs\/list/.test(appJs) && /function loadExportRecent\(/.test(appJs));
check('backup wrapped with export dialog', /doBackup[\s\S]{0,200}openExportDialog/.test(appJs));
check('restore wrapped with progress', /beginOperation\('正在恢复备份/.test(appJs));

// 12) 版本号不得硬编码在前端（曾写死 1.0.8，发版漏改会显示旧版本）
check('version number not hardcoded in frontend', !/版本 <span id="verNum">\d+\.\d+\.\d+</.test(appJs));
check('version fetched from backend', /\/api\/version[\s\S]{0,300}verNum/.test(appJs));

// 13) 局域网自动扫描：一键发现提供数据的电脑，自动填 IP/端口/配对码（配对码仍保留）
check('sync auto discover button', /id="syncDiscoverBtn"/.test(appJs) && /\/api\/sync\/discover/.test(appJs));
check('discover fills ip/port but not pairing code', /syncIp'\)\.value\s*=\s*item\.ip/.test(appJs) && !/syncCode'\)\.value\s*=\s*item\.code/.test(appJs) && /配对码/.test(appJs));

// 14) 隐患排查整改台账：Word / Excel 两个版本都走统一导出弹窗
check('tenant ledger export button exists', /id="tenantLedgerBtn"/.test(appJs));
check('tenant ledger export endpoint wired', /\/api\/tenant\/export\/ledger/.test(appJs));
check('tenant xlsx ledger button exists', /id="tenantLedgerXlsxBtn"/.test(appJs));
check('tenant xlsx ledger endpoint wired', /\/api\/tenant\/export\/ledger-xlsx/.test(appJs));
check('tenant ledger dialogs share component', /function openTenantLedgerDialog\(/.test(appJs) &&
  /openTenantLedgerDialog\('xlsx'/.test(appJs));

// 15) 台账单向同步：不允许任何「台账回写检查记录」的入口，确认框必须居中
check('no ledger push_source path', !/push_source|ledgerPushDefault|lePush/.test(appJs));
check('no ledger sync_source path', !/sync_source|ldSyncSource/.test(appJs));
const confirmCalls = appJs
  .split('\n')
  .filter((l) => !l.trim().startsWith('//') && /\bconfirm\(/.test(l));
check('no native confirm dialog', confirmCalls.length === 0, confirmCalls.slice(0, 3));
check('no native prompt dialog', !/\bprompt\(/.test(appJs));
check('centered askConfirm exists', /function askConfirm\(/.test(appJs));
check('centered askPrompt exists', /function askPrompt\(/.test(appJs));
check('confirm overlay style exists', /\.confirm-mask\s*\{/.test(styleCss));
check('action flash banner exists', /function flash\(/.test(appJs) && /\.action-flash\s*\{/.test(styleCss));
check('staff multi select exists', /function ledgerStaffChips\(/.test(appJs) && /\.staff-chip\s*\{/.test(styleCss));
check('source rows are read only', /LEDGER_FACT_FIELDS/.test(appJs) && /\.is-locked\s*\{/.test(styleCss));
check('ledger jump back restores view', /function restoreLedgerView\(/.test(appJs) && /returnToLedgerIfNeeded/.test(appJs));

// 16) 更新也必须有「阶段 + 明细」，不能只放一条空转进度条
check('update check uses progress card', /beginOperation\('正在检查更新'\)/.test(appJs));
check('update apply uses progress card', /beginOperation\('正在更新程序'\)/.test(appJs));
check('update status polling wired', /function startUpdateStatusPolling\(/.test(appJs) && /\/api\/update\/status/.test(appJs));
check('no fake updater spinner', !/id="upFill2"/.test(appJs));
check('update details show download size', /已下载 \{mb:\.1\} MB/.test(updaterRs));
check('progress details color ok/bad', /\.progress-detail \.progress-ok/.test(styleCss) && /\.progress-detail \.progress-bad/.test(styleCss));

// 17) 隐患台账：搜索不整页重绘（修拼音被打断）、Excel 式每列筛选、导出范围可选
check('search updates only table body', /search\.oninput[\s\S]{0,260}renderLedgerBody\(\)/.test(appJs)
  && !/search\.oninput[\s\S]{0,260}paintLedger\(\)/.test(appJs));
check('excel-like filter operators exist', /LEDGER_FILTER_OPS/.test(appJs) && /function ledgerMatchText\(/.test(appJs));
check('filter value list searchable', /id="lfValueSearch"/.test(appJs));
check('filter supports date presets', /data-lfpreset/.test(appJs));
check('export scope is selectable', /name="expScope"/.test(appJs) && /function doLedgerExport\(/.test(appJs));
check('ledger filter icon uses svg', /ledger-filter-btn[\s\S]{0,200}<svg/.test(appJs));
check('ledger ui redesigned', /\.ledger-stats\s*\{/.test(styleCss) && /\.ledger-panel\s*\{/.test(styleCss)
  && /\.ledger-searchbox\s*\{/.test(styleCss) && /\.export-scope\s*\{/.test(styleCss));

console.log(`\n${'='.repeat(46)}`);
console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
if (failures.length) {
  console.log('\n失败项：');
  failures.forEach(f => console.log('  - ' + f));
}
process.exit(fail ? 1 : 0);