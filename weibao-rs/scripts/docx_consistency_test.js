// 汇总表一致性回归：导出两份报告，逐项对比表格结构。
//
// 用户明确要求：「同一个工作台导出的数据不能有两套模板」。
// 这个脚本把该要求变成可执行断言，以后谁改歪了会立刻失败。
//
// 定稿模板（v1.2.1）：
// - 汇总表是单层 12 列网格（嵌套表格会被 Word 判损坏）
// - 标题三栏各跨 4 列；正文「标签 2 列 + 内容 10 列」；照片行每张跨 3 列
// - 标题行三格各跨 2 列：日期 | 名称 | 结论；日期左对齐并与正文标签同起点，
//   名称/结论在各自栏内居中
// - 正文每节为「标签 1 列 + 内容 5 列」两格结构（标签与首条同排）
// - 处理情况单独一节，同为「标签 1 列 + 内容 5 列」；全表白底，仅外框 + 横向浅灰分隔线
// - ▲ 只允许出现在「全楼状态总览」的表与图例里
//
// 用法：node scripts/docx_consistency_test.js [port] [outputsDir]
// 传入 outputsDir 可用于隔离验证（例如临时数据目录），默认取运行目录 outputs/。
// 注意：运行目录就是本仓库目录 itm-workben/（源码在它的 weibao-rs/ 下），
// ROOT 已经是 `..\..`，不要再拼一层 itm-workben，否则会变成 itm-workben/itm-workben。
const path = require('path');
const fs = require('fs');
const zlib = require('zlib');

const PORT = process.argv[2] || '8530';
const BASE = `http://127.0.0.1:${PORT}`;
const PROJ = '示例项目';
const ROOT = path.join(__dirname, '..', '..');
const OUT_DIR = process.argv[3]
  ? path.resolve(process.argv[3])
  : path.join(ROOT, 'outputs');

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

// ---- 读 docx：自带 ZIP 解析，不依赖本机 Python ----
function readZipEntry(file, entryName) {
  const buf = fs.readFileSync(file);
  // 从尾部找 EOCD（End of Central Directory）
  let eocd = -1;
  for (let i = buf.length - 22; i >= 0 && i > buf.length - 22 - 65536; i--) {
    if (buf.readUInt32LE(i) === 0x06054b50) { eocd = i; break; }
  }
  if (eocd < 0) throw new Error('not a zip file: ' + file);
  const count = buf.readUInt16LE(eocd + 10);
  const cdOffset = buf.readUInt32LE(eocd + 16);
  let pos = cdOffset;
  for (let n = 0; n < count; n++) {
    if (buf.readUInt32LE(pos) !== 0x02014b50) throw new Error('bad central directory');
    const method = buf.readUInt16LE(pos + 10);
    const compSize = buf.readUInt32LE(pos + 20);
    const nameLen = buf.readUInt16LE(pos + 28);
    const extraLen = buf.readUInt16LE(pos + 30);
    const commentLen = buf.readUInt16LE(pos + 32);
    const localOffset = buf.readUInt32LE(pos + 42);
    const name = buf.toString('utf8', pos + 46, pos + 46 + nameLen);
    if (name === entryName) {
      const lNameLen = buf.readUInt16LE(localOffset + 26);
      const lExtraLen = buf.readUInt16LE(localOffset + 28);
      const dataStart = localOffset + 30 + lNameLen + lExtraLen;
      const data = buf.subarray(dataStart, dataStart + compSize);
      if (method === 0) return data.toString('utf8');
      if (method === 8) return zlib.inflateRawSync(data).toString('utf8');
      throw new Error('unsupported zip method ' + method);
    }
    pos += 46 + nameLen + extraLen + commentLen;
  }
  throw new Error('entry not found: ' + entryName);
}

// ---- OOXML 结构提取 ----
function allTables(xml) {
  return [...xml.matchAll(/<w:tbl>[\s\S]*?<\/w:tbl>/g)].map(m => m[0]);
}

function tableProps(tbl) {
  const grid = tbl.match(/<w:tblGrid>([\s\S]*?)<\/w:tblGrid>/);
  const cols = grid ? [...grid[1].matchAll(/w:w="(\d+)"/g)].map(m => Number(m[1])) : [];
  const rows = [...tbl.matchAll(/<w:tr>[\s\S]*?<\/w:tr>/g)].map(trM => {
    const tr = trM[0];
    return [...tr.matchAll(/<w:tc>[\s\S]*?<\/w:tc>/g)].map(tcM => {
      const tc = tcM[0];
      const w = tc.match(/<w:tcW w:w="(\d+)"/);
      const span = tc.match(/<w:gridSpan w:val="(\d+)"/);
      const jc = tc.match(/<w:jc w:val="(\w+)"/);
      const shd = tc.match(/<w:shd[^>]*w:fill="([0-9A-Fa-f]{6})"/);
      const text = [...tc.matchAll(/<w:t[^>]*>([^<]*)<\/w:t>/g)].map(m => m[1]).join('');
      return {
        w: w ? Number(w[1]) : null,
        span: span ? Number(span[1]) : 1,
        jc: jc ? jc[1] : null,
        fill: shd ? shd[1] : null,
        text: text.trim(),
      };
    });
  });
  return { cols, rows };
}

function isSummaryTable(cols, rows) {
  if (cols.length !== 12 || rows.length === 0) return false;
  if (new Set(cols).size !== 1) return false;
  const r0 = rows[0];
  return r0.length === 3 && r0.every(c => c.span === 4)
    && r0[0].jc === 'left' && r0[1].jc === 'center' && r0[2].jc === 'center';
}

function findSummary(xml) {
  for (const tbl of allTables(xml)) {
    const p = tableProps(tbl);
    if (isSummaryTable(p.cols, p.rows)) return p;
  }
  return null;
}

const ALLOWED = new Map([
  // 首格（日期）左对齐，后两格居中；逐格精确校验见 checkHeaderAlign。
  ['4,4,4', new Set(['left', 'center'])],
  // 卡片正文：左侧标签 2 列 + 右侧内容 10 列
  ['2,10', new Set(['left'])],
  ['12', new Set(['left'])],
  // 照片行：每张跨 3 列（最多 4 张）
  ['3,3,3,3', new Set(['left'])],
]);

function checkHeaderAlign(label, t) {
  const headers = t.rows.filter(r => r.map(c => c.span).join(',') === '4,4,4');
  const bad = headers.filter(r => r[0].jc !== 'left' || r[1].jc !== 'center' || r[2].jc !== 'center');
  check(`${label} 标题行日期左对齐/名称结论居中`, headers.length > 0 && bad.length === 0,
    { headers: headers.length, bad: bad.slice(0, 3).map(r => r.map(c => c.jc)) });
}

function checkTemplate(label, t) {
  const badPatterns = [];
  const badAlign = [];
  for (let i = 0; i < t.rows.length; i++) {
    const pat = t.rows[i].map(c => c.span).join(',');
    if (!ALLOWED.has(pat)) { badPatterns.push({ row: i + 1, pat }); continue; }
    const jcs = new Set(t.rows[i].map(c => c.jc));
    const expected = ALLOWED.get(pat);
    if (![...jcs].every(j => expected.has(j))) badAlign.push({ row: i + 1, pat, jc: [...jcs] });
  }
  const isHeader = (r) => r.map(c => c.span).join(',') === '4,4,4';
  const headerFills = [...new Set(t.rows.filter(isHeader).flat().map(c => c.fill).filter(Boolean))].sort();
  const otherFills = [...new Set(t.rows.filter(r => !isHeader(r)).flat().map(c => c.fill).filter(Boolean))].sort();
  const patterns = [...new Set(t.rows.map(r => r.map(c => c.span).join(',')))].sort();
  check(`${label} 汇总表行型合法`, badPatterns.length === 0, { patterns, badPatterns: badPatterns.slice(0, 6) });
  check(`${label} 汇总表对齐合法`, badAlign.length === 0, badAlign.slice(0, 6));
  check(`${label} 标题行填充规范`, headerFills.every(f => f === 'E8EEF6'), { headerFills });
  check(`${label} 非标题行无底纹`, otherFills.length === 0, { otherFills });
  return { patterns, fills: otherFills };
}

function checkDateFirst(label, t) {
  const headers = t.rows.filter(r => r.map(c => c.span).join(',') === '4,4,4');
  const ok = headers.length > 0 && headers.every(r =>
    /^(检查日期：|实测日期：|—)/.test(r[0].text));
  check(`${label} 日期在第一栏`, ok, { headers: headers.length, first: headers[0]?.map(c => c.text) });
  return ok;
}

function triangleAudit(label, xml, tables) {
  let overviewIdx = -1;
  for (let i = 0; i < tables.length; i++) {
    const { rows } = tableProps(tables[i]);
    if (rows[0]?.some(c => c.text === '楼栋')) { overviewIdx = i; break; }
  }
  const count = s => (s.match(/\u25b2/g) || []).length;
  const inOverview = overviewIdx >= 0 ? count(tables[overviewIdx]) : 0;
  const other = tables.reduce((n, tbl, i) => n + (i === overviewIdx ? 0 : count(tbl)), 0);
  const stripped = tables.reduce((s, tbl) => s.split(tbl).join(''), xml);
  let bodyInline = 0;
  for (const m of stripped.matchAll(/<w:t[^>]*>([^<]*)<\/w:t>/g)) {
    const t = m[1];
    // 图例段落允许 ▲（“图例：✓ 正常 ▲ 部分异常 — 未检测”）
    if (t.includes('\u25b2') && !t.includes('例') && !t.includes('未检测')) bodyInline++;
  }
  check(`${label} ▲ 仅限总览`, other === 0 && bodyInline === 0,
    { overview: inOverview, otherTables: other, bodyInline });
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
  return { status: r.status, json };
}

(async () => {
  // 兼容默认密码、e2e 收尾恢复值和中断残留
  for (const pwd of ['admin', 'admin123', 'newpass123']) {
    const l = await call('/api/auth/login', { username: 'admin', password: pwd });
    if (l.json && l.json.ok && l.json.data && l.json.data.token) { SESSION = l.json.data.token; break; }
  }
  check('login', !!SESSION);
  if (!SESSION) process.exit(1);

  console.log('\n== 导出两份报告 ==');
  // 显式要完整章节：避免把汇总/明细章节导出件误当成完整报告来比对
  let r = await call('/api/export/word', {
    project: PROJ, month: '2026-10',
    sections: ['summary', 'overview', 'detail', 'photos'],
  });
  check('export inspection report', r.json.ok && r.json.data?.filename, r.json);
  const inspectFile = r.json.data?.filename;

  r = await call('/api/tenant/export/word', { project: PROJ, month: '2026-11' });
  check('export tenant report', r.json.ok && r.json.data?.filename, r.json);
  const tenantFile = r.json.data?.filename;

  if (!inspectFile || !tenantFile) {
    console.log('\n导出失败，无法继续对比');
    process.exit(1);
  }

  console.log('\n== 表格结构对比 ==');
  const inspectPath = path.join(OUT_DIR, inspectFile);
  const tenantPath = path.join(OUT_DIR, tenantFile);
  const xmlA = readZipEntry(inspectPath, 'word/document.xml');
  const xmlB = readZipEntry(tenantPath, 'word/document.xml');
  const tablesA = allTables(xmlA);
  const tablesB = allTables(xmlB);

  const a = findSummary(xmlA);
  const b = findSummary(xmlB);
  check('实测记录有十二列汇总表', !!a, a?.cols);
  check('承租报告有十二列汇总表', !!b, b?.cols);
  if (!a || !b) {
    console.log(`\n${'='.repeat(50)}`);
    console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
    process.exit(1);
  }

  check('汇总表列宽一致', JSON.stringify(a.cols) === JSON.stringify(b.cols), { a: a.cols, b: b.cols });
  const ta = checkTemplate('实测记录', a);
  checkHeaderAlign('实测记录', a);
  const tb = checkTemplate('承租报告', b);
  checkHeaderAlign('承租报告', b);
  check('两份报告行型集合一致', JSON.stringify(ta.patterns) === JSON.stringify(tb.patterns), { a: ta.patterns, b: tb.patterns });
  check('两份报告均无单元格底纹', ta.fills.length === 0 && tb.fills.length === 0, { a: ta.fills, b: tb.fills });
  checkDateFirst('实测记录', a);
  checkDateFirst('承租报告', b);

  const tenantTbl = allTables(xmlB).find(tbl => { const p = tableProps(tbl); return isSummaryTable(p.cols, p.rows); });
  const hasNumbering = !!(tenantTbl && [...tenantTbl.matchAll(/<w:t[^>]*>(0[1-9])<\/w:t>/g)].length);
  check('承租报告已去掉 01/02/03 序号', !hasNumbering);

  triangleAudit('实测记录', xmlA, tablesA);
  triangleAudit('承租报告', xmlB, tablesB);

  console.log(`\n${'='.repeat(50)}`);
  console.log(`TOTAL PASS ${pass}  FAIL ${fail}`);
  if (failures.length) {
    console.log('\n失败项：');
    failures.forEach(f => console.log('  - ' + f));
  }
  process.exit(fail ? 1 : 0);
})();
