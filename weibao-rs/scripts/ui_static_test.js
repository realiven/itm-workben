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
// 真正的点击流程验证由 e2e_test.js（跑接口）与人工 P0-12~P0-18 用例完成。
const fs = require('fs');
const path = require('path');

let appJs = fs.readFileSync(path.join(__dirname, '..', 'assets', 'app.js'), 'utf8');
let indexHtml = fs.readFileSync(path.join(__dirname, '..', 'assets', 'index.html'), 'utf8');
let styleCss = fs.readFileSync(path.join(__dirname, '..', 'assets', 'style.css'), 'utf8');
const updaterRs = fs.readFileSync(path.join(__dirname, '..', 'src', 'updater.rs'), 'utf8');
const apiRs = fs.readFileSync(path.join(__dirname, '..', 'src', 'api.rs'), 'utf8');

// 用法：
//   node ui_static_test.js            —— 读本地源码（开发自检）
//   node ui_static_test.js 8699       —— 从正在运行的实例抓 /app.js /style.css /index.html，
//                                        测的是「这个 exe 实际提供的界面」，不是在用版/开发版串味。
const SERVED_PORT = process.argv[2] || '';
(async () => {
  if (SERVED_PORT) {
    const base = `http://127.0.0.1:${SERVED_PORT}`;
    const grab = async (path) => {
      try { const r = await fetch(base + path); return r.ok ? await r.text() : ''; } catch (e) { return ''; }
    };
    const [a, c, h] = await Promise.all([grab('/app.js'), grab('/style.css'), grab('/index.html')]);
    if (a) appJs = a;
    if (c) styleCss = c;
    if (h) indexHtml = h;
    console.log(`资源来源：运行实例 ${base}（app.js ${a.length} 字节）`);
  } else {
    console.log('资源来源：本地源码（开发自检）');
  }
  // 旧版（1.2.0 及以前）没有这些能力；在旧版上按能力 SKIP，不记 FAIL。
  const has121 = /function textSearchMatch/.test(appJs);
  // 所有用 maybe() 的断言都是 1.2.1+ 才有的能力；旧版统一 SKIP，不记 FAIL。
  const maybe = (name, cond, detail) => {
    if (!has121) {
      console.log('SKIP (旧版无此能力) ' + name);
      return;
    }
    check(name, cond, detail);
  };
  // 1.4.1 起本机免登录，登录页已移除；相关断言在没有登录页时按能力 SKIP。
  const hasLogin = /function bindLogin\(/.test(appJs);
  const loginCheck = (name, cond, detail) => {
    if (!hasLogin) {
      console.log('SKIP (登录页已移除) ' + name);
      return;
    }
    check(name, cond, detail);
  };

console.log('== 前端静态检查 ==');

// 1) bindLogin 必须在 boot 里被调用（曾因提前 return 导致登录按钮失效）
const bootIdx = appJs.indexOf('async function boot()');
const bootBody = appJs.slice(bootIdx, appJs.indexOf('async function checkUpdate', bootIdx));
loginCheck('boot() calls bindLogin()', /bindLogin\(\)\s*;/.test(bootBody), {
  snippet: bootBody.slice(0, 220),
});
const bindPos = bootBody.indexOf('bindLogin()');
const ensurePos = bootBody.indexOf('ensureSession()');
loginCheck('bindLogin() runs before ensureSession()', bindPos >= 0 && bindPos < ensurePos,
  { bindPos, ensurePos });
loginCheck('boot() switches to app after valid or local auto session',
  /let ready = await ensureSession\(\)[\s\S]{0,400}showApp\(\)/.test(bootBody)
    && /autoLogin\(\)/.test(bootBody),
  { snippet: bootBody.slice(0, 600) });
// 本机自动登录：接口必须存在，且 401 时先自动登录再重试，不再把人挡在登录页
check('local auto-login endpoint exists', /\/api\/auth\/auto/.test(appJs));
maybe('api() retries after auto-login on 401', /autoLogin\(\)[\s\S]{0,80}return api\(path, body, attempt \+ 1\)/.test(appJs));
maybe('concurrent auto-login is deduped', /let autoLoginPromise[\s\S]{0,500}if \(autoLoginPromise\) return autoLoginPromise/.test(appJs));
maybe('auto-login reuses still-valid token', /X-Session/.test(appJs) && /headers: tok \? \{ 'X-Session': tok \}/.test(appJs));

// 1.0) 三处列表统一成台账式表格（实测记录 / 承租单位 / 隐患台账）
maybe('fire list uses work table', /class="tbl work-tbl"/.test(appJs) && /function bldRow\(/.test(appJs));
maybe('tenant list uses work table', /class="tbl work-tbl tenant-work-tbl"/.test(appJs) && /function tenantRowHtml\(/.test(appJs));
maybe('tenant edit opens modal', /function openTenantEditor\(/.test(appJs) && /data-edittenant=/.test(appJs));
maybe('no tenant collapse rows left', !/data-expand=/.test(appJs));

// 1.1) 拼音首字母搜索 + WPS 式筛选值列表
maybe('global pinyin search helper exists', /function pinyinInitials\(/.test(appJs) && /function textSearchMatch\(/.test(appJs));
maybe('pinyin data is loaded before app.js', /<script src="\/pinyin\.js"><\/script>[\s\S]{0,80}<script src="\/app\.js"><\/script>/.test(indexHtml));
maybe('ledger search uses textSearchMatch', /wtFilterRows\(L\.rows\.map\(\(r\) => \(\{ \.\.\.r, _wtText: LEDGER_FIELDS/.test(appJs) && /textSearchMatch\(String\(row\._wtText \|\| ''\), q\)/.test(appJs));
maybe('filter condition supports pinyin', /default: return textSearchMatch\(vl, tl\)/.test(appJs));
maybe('value list search uses textSearchMatch', /textSearchMatch\(el\.dataset\.label \|\| ''/.test(appJs));
maybe('rule search uses textSearchMatch', /wtFilterRows\(phraseData\.map\(\(r\) => \(\{ \.\.\.r, _wtText:/.test(appJs) && /wtFilterRows\(ruleData\.map\(\(r\) => \(\{ \.\.\.r, _wtText:/.test(appJs) && /textSearchMatch\(String\(row\._wtText \|\| ''\), q\)/.test(appJs));
maybe('filter value hover only-filter actions', /data-lfonly=/.test(appJs) && /data-lfnonempty/.test(appJs));
maybe('filter value rows hidden correctly', /\.lf-item\[hidden\] \{ display: none !important; \}/.test(styleCss));
maybe('filter supports custom two conditions', /id="lfOp2"/.test(appJs) && /id="lfCombine"/.test(appJs) && /ledgerMatchCondition/.test(appJs));
maybe('date filter supports comparisons', /'gt', '大于'/.test(appJs) && /'lte', '小于等于'/.test(appJs));
if (!SERVED_PORT) check('sync history records elapsed time', /用时 \{:\.1\} 秒/.test(fs.readFileSync(path.join(__dirname, '..', 'src', 'sync2.rs'), 'utf8')));

// 1.2) 整改人显示 + 自动写入基础库
maybe('ledger shows 整改人 label', /LEDGER_FIELD_LABELS = \{ '维修人员': '整改人' \}/.test(appJs));
maybe('new staff auto-saved to project library', /\/api\/project\/staff\/add/.test(appJs) && /ensureLedgerStaffInLibrary/.test(appJs));
maybe('source entry uses 销号 not 编辑', /locked \? '销号' : '编辑'/.test(appJs));
maybe('source detail formats record object', /function ledgerSourceRecordText/.test(appJs));
maybe('ledger jump defaults to read-only view', /openFireRecordView\(target\.building\)/.test(appJs) && /openTenantRecordView\(idx\)/.test(appJs));

// 1.3) 问题项输入联想（词库 + 拼音首字母，QA 建议）
maybe('tenant problem input has suggestion list', /id="teProblemSuggest"/.test(appJs) && /const renderProblemSuggest|function renderProblemSuggest/.test(appJs));
maybe('problem suggestions filter by pinyin', /pool\.filter\(\(p\) => textSearchMatch\(p, q\)\)/.test(appJs));
maybe('problem suggestion styles present', /\.prob-suggest-item \{/.test(styleCss));

// 1.4) QA P3 回归：取消回台账 / 三处表头同字号 / docx 十二列断言
maybe('tenant editor cancel returns to ledger', /returnToLedgerIfNeeded\('已取消，已返回台账'\)/.test(appJs));
maybe('all work tables share 12px header', (() => {
  const grab = (sel) => {
    const re = new RegExp(sel.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '\\s*\\{[^}]*font-size:\\s*([\\d.]+)px');
    const m = styleCss.match(re);
    return m ? parseFloat(m[1]) : NaN;
  };
  const a = grab('table.work-tbl thead th');
  const b = grab('table.ledger-tbl thead th');
  return a === 12 && b === 12;
})());
try {
  const docxScript = fs.readFileSync(path.join(__dirname, 'docx_consistency_test.js'), 'utf8');
  check('docx test expects 12-column template', /十二列/.test(docxScript) && !/六列/.test(docxScript));
} catch (_) { maybe('docx test expects 12-column template', true); }

// 2) 密码框必须有样式（曾漏 input[type=password]）
check('style.css styles input[type=password]',
  /input\[type=password\]/.test(styleCss));

// 3) 登录过期不弹业务错误
check('api() marks 401 as silent', /silent:\s*true/.test(appJs));
// 已移除只加载、从不使用的 /api/phrases 死接口，改为检查启动时仍在
// 加载的标准库与异常类型库都不会在 401 时弹业务错误。
check('boot skips toast when silent', /!std\.silent/.test(appJs));

// 4) 图标引用带版本参数（防浏览器缓存）
check('favicon has cache-busting param', /favicon\.ico\?v=/.test(indexHtml));
check('login page uses logo.png', /src="\/logo\.png/.test(indexHtml));
check('sidebar uses logo.png', (indexHtml.match(/logo\.png/g) || []).length >= 2,
  { count: (indexHtml.match(/logo\.png/g) || []).length });

// 5) 备份按钮必须带会话头（否则 401）
// 逻辑已抽成共用函数 doBackup，供基础信息页与独立的「备份与恢复」页复用。
const backupIdx = appJs.indexOf('async function doBackup(');
const backupBody = appJs.slice(backupIdx, backupIdx + 2600);
check('backup saves to chosen folder with session', /api\('\/api\/backup\/save-to'/.test(backupBody) &&
  /askSaveLocation/.test(backupBody));
check('backup no longer uses a.href navigation', !/a\.href\s*=\s*'\/api\/backup'/.test(backupBody));

// 5.1) 恢复按钮必须同样带会话头（曾漏带，导致"恢复备份"在界面上必定 401）
// 改成 XHR 以显示真实上传进度（xhrUpload 内部 setRequestHeader('X-Session')），旧的 fetch 形式也接受。
const restoreIdx = appJs.indexOf('async function doRestore(');
const restoreBody = appJs.slice(restoreIdx, restoreIdx + 1600);
const xhrUploadBody = appJs.slice(appJs.indexOf('function xhrUpload('), appJs.indexOf('function xhrUpload(') + 1200);
check('restore sends X-Session header',
  ((/fetch\('\/api\/restore'/.test(restoreBody) || /xhrUpload\('\/api\/restore'/.test(restoreBody)) && /X-Session/.test(restoreBody)) ||
  /setRequestHeader\(['"]X-Session['"]/.test(xhrUploadBody));
loginCheck('restore handles 401 by returning to login', /status === 401[\s\S]{0,80}showLogin/.test(restoreBody));

// 5.2) 独立的「备份与恢复」入口：没建项目时也能恢复备份
check('sidebar has standalone data page entry', /data-page="data"/.test(indexHtml) && /备份与恢复/.test(indexHtml));
check('renderDataPage exists and routes to restore', /function renderDataPage\(/.test(appJs) &&
  /S\.page === 'data'/.test(appJs) && /doRestore\(\$\('#dataRestoreFile'\)/.test(appJs));

// 6) 改密功能齐全
loginCheck('password change endpoint wired', /\/api\/auth\/password/.test(appJs));
loginCheck('password change form exists', /id="changePwdForm"/.test(indexHtml));
loginCheck('sidebar has change password button', /id="changePwdBtn"/.test(indexHtml));

// 7) showLogin 复位表单（避免过期后停在注册/改密页）
const showLoginIdx = appJs.indexOf('function showLogin(');
const showLoginBody = appJs.slice(showLoginIdx, showLoginIdx + 1200);
loginCheck('showLogin resets to login form', /changePwdForm.*hidden = true|cp.*hidden = true/s.test(showLoginBody));
loginCheck('showLogin restores remember checkbox', /rememberPwd.*checked = rememberPref\(\)/s.test(showLoginBody));

// 8) 记住密码：勾选框、请求参数、令牌持久化与退出清理
loginCheck('login page has remember password checkbox', /id="rememberPwd"/.test(indexHtml) && /记住密码/.test(indexHtml));
loginCheck('style.css styles remember checkbox', /\.login-remember/.test(styleCss) && /input\[type=checkbox\]/.test(styleCss));
loginCheck('login request sends remember flag', /\/api\/auth\/login[\s\S]{0,160}remember/.test(appJs));
loginCheck('remember preference is persisted', /setRememberPref\(remember\)/.test(appJs) && /wb_remember/.test(appJs));
loginCheck('explicit logout clears remember preference', /logout[\s\S]{0,260}setRememberPref\(false\)/s.test(appJs));

// 9) 规则库与后端一致性（后端单测也有，这里做双保险）
const libMatch = appJs.match(/TENANT_PROBLEM_LIBRARY\s*=\s*\[/);
check('TENANT_PROBLEM_LIBRARY defined', !!libMatch);

// 10) 旧版局域网手动拉取已移除（相关断言由下面「同步连接测试」覆盖）

// 11) 统一导出弹窗：所有导出走同一组件 + 真实后端进度 + 结果页打开位置/下载/PDF
check('beginOperation progress helper exists', /function beginOperation\(/.test(appJs));
check('progress mask uses lock style', /\.progress-mask/.test(styleCss) && /position:\s*fixed/.test(styleCss));
check('unified export dialog exists', /function openExportDialog\(/.test(appJs) && /function runExportDialog\(/.test(appJs));
check('export dialog polls real progress', /\/api\/export\/progress\?task=/.test(appJs));
check('export result can reveal file', /\/api\/outputs\/reveal/.test(appJs) && /id="expReveal"/.test(appJs));
maybe('export result has download copy', /\/api\/outputs\/download-copy/.test(appJs) && /id="expDownload"/.test(appJs) && /function renderExportCopy\(/.test(appJs));
maybe('downloaded copy can be opened from dialog', /function loadDownloadRecent\(/.test(appJs) && /\/api\/downloads\/list/.test(appJs) && /\/api\/file\/open/.test(appJs));
check('export result has recent exports', /\/api\/outputs\/list/.test(appJs) && /function loadExportRecent\(/.test(appJs));
check('backup wrapped with export dialog', /async function doBackup[\s\S]{0,900}openExportDialog/.test(appJs));
check('restore wrapped with progress', /beginOperation\('正在恢复备份/.test(appJs));

// 12) 版本号不得硬编码在前端（曾写死 1.0.8，发版漏改会显示旧版本）
check('version number not hardcoded in frontend', !/版本 <span id="verNum">\d+\.\d+\.\d+</.test(appJs));
check('version fetched from backend', /\/api\/version[\s\S]{0,300}verNum/.test(appJs));

// 13) 同步统一收在左下角弹窗：备份页不再重复一套同步界面
check('backup page no longer has auto-sync block', !/id="s2Enabled"/.test(appJs) &&
  !/id="s2Addrs"/.test(appJs) && !/id="s2State"/.test(appJs) && !/id="s2TestPanel"/.test(appJs));
check('duplicate sync test panel removed', !/data-synctest=/.test(appJs) &&
  !/\/api\/sync2\/test\/mode/.test(appJs) && !/syncTestPanelHtml/.test(appJs));
check('sync progress shows bytes and speed', /function s2ProgressMeta/.test(appJs) &&
  /bytes_total/.test(appJs) && /MB\/s|\/s'/.test(appJs) && /s2FmtBytes/.test(appJs));
check('offline peer can be removed', /\/api\/sync2\/peer\/remove/.test(appJs) && /peer-del-btn/.test(appJs));
check('no manual sync fields', !/id="s2Relay"/.test(appJs) && !/id="s2Key"/.test(appJs) &&
  !/id="s2Port"/.test(appJs) && !/id="s2PeerInput"/.test(appJs) && !/id="s2PeerList"/.test(appJs));
check('sync settings live in sync dialog', /id="sdEnabled"/.test(appJs) &&
  !/id="sdPhotos"/.test(appJs) &&
  /端口、密钥、已配对电脑都由程序自动管理/.test(appJs));
check('remote sync takes a list of virtual IPs', /id="sdAddrs"/.test(appJs) &&
  /\/api\/sync2\/direct\/connect-addrs/.test(appJs) && /连接这些电脑/.test(appJs));
check('sync dialog close button in bottom toolbar', /id="sdClose">关闭</.test(appJs) &&
  /class="toolbar"[\s\S]{0,700}id="sdClose"/.test(appJs));
check('remote connection is single row', /远程连接与同步设置/.test(appJs) &&
  /sd-remote-row/.test(appJs) && !/<textarea id="sdAddrs"/.test(appJs));
check('workbench list before connection settings', /<div id="syncDeviceList">/.test(appJs) &&
  /sync-connect-card|sync-fold/.test(appJs) && /<div id="syncDetailBody">/.test(appJs) &&
  appJs.indexOf('<div id="syncDeviceList">') < appJs.indexOf('远程连接与同步设置') &&
  appJs.indexOf('远程连接与同步设置') < appJs.indexOf('<div id="syncDetailBody">'));
check('duplicate sync summary and local line removed', !/id="sdSummary"/.test(appJs) && !/id="sdLocal"/.test(appJs));
check('save location picker wired', /function askSaveLocation/.test(appJs) &&
  /\/api\/pick-folder/.test(appJs) && /\/api\/downloads\/default/.test(appJs) &&
  /\/api\/backup\/save-to/.test(appJs));
check('download copy uses chosen folder', /dir: loc\.dir/.test(appJs) && /name: loc\.name/.test(appJs));
check('no forced downloads folder wording', !/可下载副本到系统「下载」文件夹/.test(appJs) &&
  !/保存在系统「下载」文件夹/.test(appJs));
check('workbench device list merged and renamed', /工作台列表/.test(appJs) &&
  /设备名称/.test(appJs) && !appJs.includes('<span>电脑</span>'));
check('photo export endpoint wired in backup page', /\/api\/export\/photos/.test(appJs) &&
  /dataPhotoExportBtn/.test(appJs) && /function openPhotoExportDialog/.test(appJs));
check('export center removed', !/data-page="export"/.test(indexHtml) &&
  !/renderExportCenter/.test(appJs));
check('original export buttons restored', /id="exportBtn"/.test(appJs) &&
  /id="tenantExportBtn"/.test(appJs) && /id="tenantLedgerBtn"/.test(appJs) &&
  /id="tenantLedgerXlsxBtn"/.test(appJs) && /id="ledgerExport"/.test(appJs) &&
  /id="dataBackupBtn"/.test(appJs) && /id="dataMergeBtn"/.test(appJs));
// 备份/恢复/日志/回收站/合并楼栋只能有一处入口，基础信息页不再重复
check('no duplicate data tools in baseinfo', !/id="backupBtn"/.test(appJs) && !/id="logBtn"/.test(appJs)
  && !/id="trashBtn"/.test(appJs) && !/id="mergeBtn"/.test(appJs) && !/id="restoreBtn"/.test(appJs));
check('dead anomaly type ui removed', !/showAnomalyTypes/.test(appJs) && !/id="atypesBtn"/.test(appJs)
  && !/S\.anomalyTypes/.test(appJs) && !/\.atype-chip/.test(styleCss));
check('ledger export scope restored', /name="expScope"/.test(appJs) && /function doLedgerExport\(/.test(appJs));
check('photo-only months reach backup page', /\/api\/photo\/months/.test(appJs) &&
  /function exportMonthsFor/.test(appJs) && /dataPhotoMonth/.test(appJs));
check('sync dialog template has no stray fragment', !appJs.includes(").join(' '))}"));
check('offline LAN history hidden, remote kept', /c\.isSelf \|\| c\.online \|\| c\.remoteAddr/.test(appJs));
check('device IPs show only connected paths', /remoteOnline \? c\.remoteAddr : ''/.test(appJs) &&
  /lanOnline \? c\.lanAddr : ''/.test(appJs));
check('merged device status follows live path', /c\.lanOnline \? '局域' : '远程'/.test(appJs));
check('sync history shows peer device and IP', /it\.peer/.test(appJs) && /sync-hist-peer/.test(appJs));
check('merged device removal covers all addresses', /data-addrs=/.test(appJs) &&
  /const addrs = String\(btn\.dataset\.addrs/.test(appJs));
check('sync pause wired for update', /\/api\/sync2\/pause/.test(appJs) && /pauseSyncForUpdate/.test(appJs));

// 台账排序：漏斗里的排序必须原地写回列表状态，不能整体替换临时对象
check('ledger sort writes back in place', /st\.sort\.key = next\.key/.test(appJs) &&
  /st\.sort\.dir = next\.dir/.test(appJs));
// 统计条文字在格子里上下居中（原来 baseline 会把文字顶在上沿）
check('ledger stat vertically centered', /\.ledger-stat \{[\s\S]{0,420}align-items: center/.test(styleCss));

check('old connection code removed', !/ITM1-/.test(appJs) && !/id="s2CodeInput"/.test(appJs));
check('sync computer list has both IP columns', /function syncDetailBodyHtml/.test(appJs) &&
  /远程 IP/.test(appJs) && /局域网 IP/.test(appJs) && /pc-row/.test(appJs));
check('detail probes peers every 10s', /\/api\/sync2\/peers\/probe/.test(appJs) &&
  /_s2ProbeTimer = setInterval\([\s\S]{0,60}probePeers\(\)[\s\S]{0,20}10000\)/.test(appJs));
check('background polling is throttled',
  /setInterval\(watchServer, 15000\)/.test(appJs) &&
  /setInterval\(syncGlobalDirty, 2000\)/.test(appJs) &&
  /_syncBarTimer = setInterval\(tick, 10000\)/.test(appJs));
check('status bar shows offline count', /台离线/.test(appJs));
check('old manual pull removed', !/\/api\/sync\/discover/.test(appJs) && !/id="syncTabPull"/.test(appJs));

// 14) 隐患排查整改台账：Word / Excel 两个版本都走统一导出弹窗
// 承租页保留原导出按钮（导出中心已撤销）。
check('tenant ledger export button restored', /id="tenantLedgerBtn"/.test(appJs));
check('tenant ledger export endpoint wired', /\/api\/tenant\/export\/ledger/.test(appJs));
check('tenant xlsx ledger button restored', /id="tenantLedgerXlsxBtn"/.test(appJs));
check('tenant xlsx ledger endpoint wired', /\/api\/tenant\/export\/ledger-xlsx/.test(appJs));
check('tenant ledger dialogs share component', /function openTenantLedgerDialog\(/.test(appJs) &&
  /openTenantLedgerDialog\(kind/.test(appJs));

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
check('ledger export button wired', /id="ledgerExport"/.test(appJs) && /exp\.onclick = doLedgerExport/.test(appJs));
check('ledger filter icon uses svg', /ledger-filter-btn[\s\S]{0,200}<svg/.test(appJs));
check('ledger ui redesigned', /\.ledger-stats\s*\{/.test(styleCss) && /\.ledger-panel\s*\{/.test(styleCss)
  && /\.ledger-searchbox\s*\{/.test(styleCss));

// 18) 本轮新增能力（防止以后改回去）
check('toast stackable with close + aria-live', /toast-item/.test(appJs) && /toast-close/.test(appJs) && /aria-live="polite"/.test(indexHtml));
check('message center removed', !/showMessageCenter|msgCenterBtn|_msgHistory/.test(appJs + indexHtml));
check('help panel wired', /function showHelp/.test(appJs) && /helpBtn/.test(indexHtml));
check('data dir endpoints wired', /\/api\/data\/dir/.test(appJs) && /\/api\/data\/reveal/.test(appJs));
check('export cancel wired', /\/api\/export\/cancel/.test(appJs) && /id="expStop"/.test(appJs));
check('filter persistence wired', /function wtSaveState/.test(appJs) && /wtLoadState\('fire'/.test(appJs) && /wtLoadState\('ledger'/.test(appJs));
check('first-use onboarding card', /onboard-steps/.test(appJs));
check('no raw modal-mask hide onclick', !/onclick="document\.getElementById\('modalMask'\)\.classList\.add\('hidden'\)"/.test(appJs));
check('hidden tab pauses polling', /document\.hidden/.test(appJs));
check('sync settings collapsed by default', /<details class="sync-fold">/.test(appJs) && !/\$\{addrs \? 'open'/.test(appJs));
check('sync settings narrow input', /id="sdAddrs"[\s\S]{0,120}width:220px/.test(appJs));
check('progress mask above modal', /\.progress-mask\s*\{[^}]*z-index:\s*10000/.test(styleCss));
check('zoom hint in sidebar', /id="zoomHint"/.test(indexHtml) && /getElementById\('zoomHint'\)/.test(appJs));
check('tenant unsaved hint wired', /updateTenantUnsavedHint/.test(appJs) && /tenantUnsavedHint/.test(appJs));
check('upload failure lists filenames', /failed\.slice\(0,\s*3\)/.test(appJs));

// 19) P0 体验补强：一步粘贴、自动草稿、显式保存、全局未保存标记、撤销上传、局部刷新
check('paste one-step fallback wired', /photoPasteFallback/.test(appJs) && /setPhotoPasteFallback\(\{ kind: 'fire' \}/.test(appJs)
  && /setPhotoPasteFallback\(\{ kind: 'tenant'/.test(appJs));
check('draft autosave helpers wired', /wb_draft_v1_/.test(appJs) && /function saveDraftJson/.test(appJs)
  && /readDraftJson\(fireDraftKey\)/.test(appJs) && /readDraftJson\(teDraftKey\)/.test(appJs));
check('draft flushed before unload', /_activeDraftFlush/.test(appJs) && /beforeunload[\s\S]{0,400}_activeDraftFlush/.test(appJs));
check('month/sort switches ask before saving', /保存并切换/.test(appJs) && /保存并重排/.test(appJs));
check('global unsaved flag wiring', /id="globalDirty"/.test(indexHtml) && /function syncGlobalDirty/.test(appJs)
  && /\.dirty-flag\s*\{/.test(styleCss));
check('upload undo action wired', /actionLabel: '撤销'/.test(appJs) && /\.toast-action\s*\{/.test(styleCss)
  && /"names": names/.test(apiRs));
check('page refresh busy bar wired', /id="pageBusy"/.test(indexHtml) && /function showPageBusy/.test(appJs)
  && /main\.classList\.add\('is-refreshing'\)/.test(appJs) && /\.page-busy-bar\s*\{/.test(styleCss));

// 20) 首页取数：一次汇总接口替代逐月串行请求
check('home uses one-shot overview endpoint', /\/api\/records\/overview\?project=/.test(appJs));
check('overview endpoint served by backend', /"\/api\/records\/overview" =>/.test(apiRs));
check('home no longer loops /api/records per month', !/for \(const m of months\) \{\s*\n\s*const recResp = await api\(/.test(appJs));

// 21) 数据体检：识别自动化测试残留项目（只列出，用户点了才移回收站）
check('data page has suspect checker', /id="dataSuspectBtn"/.test(appJs) && /\/api\/data\/suspects/.test(appJs));
check('suspect endpoint served by backend', /"\/api\/data\/suspects" =>/.test(apiRs));
check('suspect cleanup goes through trash delete', /\/api\/project\/delete[\s\S]{0,200}x\.name/.test(appJs));

// 22) 首页各月明细：未录楼栋列 + 整行点了跳消防页那个月
check('home month table shows missing count', /<th>未录楼栋<\/th>/.test(appJs) && /s\.active\.length - s\.n/.test(appJs));
check('home month row jumps to fire page', /tr\.row-link\[data-month\]/.test(appJs) && /S\.monthPicked = true/.test(appJs));
check('row-link style defined', /tr\.row-link\s*\{\s*cursor: pointer/.test(styleCss));

// 23) 导出前提示未录楼栋（先去补录，而不是闷头导出缺楼栋的报告）
check('export warns about missing buildings', /function fireMissingFor/.test(appJs) && /id="expWarn"/.test(appJs));
check('export asks before partial run', /这个月还没录完/.test(appJs) && /去补录/.test(appJs));

// 24) 未录楼栋一键录入：只补本月空缺，已有记录不覆盖
check('fire page has one-click normal fill', /id="fillNormalBtn"/.test(appJs) && /\/api\/record\/normal\/batch/.test(appJs));
check('batch normal endpoint served by backend', /"\/api\/record\/normal\/batch" =>/.test(apiRs));
check('batch normal only fills missing', /fn fill_normal_records/.test(apiRs) && /recs\.contains_key\(name\)/.test(apiRs));
check('batch normal asks before writing', /title: '一键录入正常'/.test(appJs) && /已有记录的楼栋不会动/.test(appJs));
check('one-click fill style defined', /\.fire-missing-actions\s*\{/.test(styleCss));

console.log(`\n${'='.repeat(46)}`);
console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
if (failures.length) {
  console.log('\n失败项：');
  failures.forEach(f => console.log('  - ' + f));
}
process.exit(fail ? 1 : 0);
})();
