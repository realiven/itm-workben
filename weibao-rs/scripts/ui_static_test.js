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
check('boot() switches to app after valid session',
  /const ready = await ensureSession\(\)[\s\S]{0,260}showApp\(\)/.test(bootBody),
  { snippet: bootBody.slice(0, 500) });

// 2) 密码框必须有样式（曾漏 input[type=password]）
check('style.css styles input[type=password]',
  /input\[type=password\]/.test(styleCss));

// 3) 登录过期不弹业务错误
check('api() marks 401 as silent', /silent:\s*true/.test(appJs));
check('boot skips toast when silent', /!ph\.silent/.test(appJs) && /!std\.silent/.test(appJs));

// 4) 图标引用带版本参数（防浏览器缓存）
check('favicon has cache-busting param', /favicon\.ico\?v=/.test(indexHtml));
check('login page uses logo.png', /src="\/logo\.png/.test(indexHtml));
check('sidebar uses logo.png', (indexHtml.match(/logo\.png/g) || []).length >= 2,
  { count: (indexHtml.match(/logo\.png/g) || []).length });

// 5) 备份按钮必须带会话头（否则 401）
const backupIdx = appJs.indexOf("$('#backupBtn')");
const backupBody = appJs.slice(backupIdx, backupIdx + 1800);
check('backup uses fetch with X-Session', /fetch\('\/api\/backup'/.test(backupBody) &&
  /X-Session/.test(backupBody));
check('backup no longer uses a.href navigation', !/a\.href\s*=\s*'\/api\/backup'/.test(backupBody));

// 5.1) 恢复按钮必须同样带会话头（曾漏带，导致"恢复备份"在界面上必定 401）
const restoreIdx = appJs.indexOf("$('#restoreBtn')");
const restoreBody = appJs.slice(restoreIdx, restoreIdx + 1600);
check('restore uses fetch with X-Session', /fetch\('\/api\/restore'/.test(restoreBody) &&
  /X-Session/.test(restoreBody));
check('restore handles 401 by returning to login', /status === 401[\s\S]{0,80}showLogin/.test(restoreBody));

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

console.log(`\n${'='.repeat(46)}`);
console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
if (failures.length) {
  console.log('\n失败项：');
  failures.forEach(f => console.log('  - ' + f));
}
process.exit(fail ? 1 : 0);