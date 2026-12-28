/* 全局后台任务中心：统一接管导出/备份/批量上传/更新/缓存清理的进度、结果与失败处理。
   设计铁律：
   - 侧边栏只占「一行汇总条」（平时隐藏），绝不往右侧正文伸一像素；
   - 无活跃任务时零轮询（只在有任务运行时 400ms 拉一次 /api/tasks/active）；
   - 刷新页面、关窗后从托盘重新打开（WebView 重建）都会自动接管正在跑的任务与未处理的失败结果；
   - 独立 #taskDetailMask 弹窗绝不碰 #modalBox，用户在编辑弹窗里写到一半的草稿一个字不丢。 */
(function () {
  'use strict';

  const TC = {
    active: new Map(),          // id -> 运行中任务快照
    unacked: new Map(),         // id -> 已结束但用户尚未确认知晓的任务快照
    localPrep: new Map(),       // key -> 前端准备阶段占位（如照片暂存上传字节阶段）
    recentDone: new Map(),      // id -> 最近完成（含刚 ack）的任务摘要，供「最近完成」快捷打开文件
    unfinishedBatches: [],      // 上次会话/刷新前留下未传完的批次（启动扫一次）
    updateStatus: null,         // 后端 /api/update/status 快照
    bootstrapped: false,
    _polling: false,
    _pollTimer: null,
    _bootstrapping: false,
    _settledHandlers: new Set(), // fn(snap) 注册：某任务从本轮 Running 变为结束时回调
    _tickListeners: new Set(),   // fn() 注册：每次进度状态刷新后回调（弹窗/原位锚点/导出进度卡联动）
    _noticeDismissedSig: '',     // 用户手动收起当前聚合提醒的签名（出现新失败才重新弹）
    _autoRestartOnIdle: true,    // 更新包就绪后若因其他任务暂缓，默认等其他任务跑完自动重启
    _settledIds: new Set(),      // 已触发过收尾通知的任务 id（保证恰好一次，处理瞬间完成竞态）
  };

  window.TaskCenter = TC;

  async function tcApi(path, body) {
    try {
      if (body !== undefined) return await api(path, body);
      return await api(path);
    } catch (e) {
      return { ok: false, error: String((e && e.message) || e || '网络异常') };
    }
  }
  TC.api = tcApi;

  // 视频任务识别：兼容新契约 kind === 'video_upload'，以及旧快照 context.media/kind 标识。
  function isVideoTask(t) {
    return !!(t && (t.kind === 'video_upload' || (t.context && (t.context.media === 'video' || t.context.kind === 'daily_video'))));
  }
  TC.isVideoTask = isVideoTask;

  // 「重试失败」只算真正进入本批运行失败的数量：优先 run_failed，回退 failed_items / failed，
  // 避免把 extra_failed 里预检就跳过、从未进批次的文件也算进重试数。
  function runFailCount(r) {
    const o = r || {};
    if (Array.isArray(o.run_failed)) return o.run_failed.length;
    if (typeof o.run_failed === 'number' && isFinite(o.run_failed)) return o.run_failed;
    if (Array.isArray(o.failed_items)) return o.failed_items.length;
    return Array.isArray(o.failed) ? o.failed.length : 0;
  }

  function failLineText(x) {
    if (x && typeof x === 'object') {
      const nm = String(x.name || '文件');
      const rs = String(x.reason || x.error || '未成功');
      return rs.indexOf(nm) === 0 ? rs : `${nm}：${rs}`;
    }
    return String(x == null ? '' : x);
  }

  function safeFallbackResult(taskId, cancelled) {
    return {
      task: taskId, saved: 0, names: [], photos: [], saved_items: [],
      duplicates: 0, duplicate_names: [], failed: [], run_failed: [], failed_count_total: 0,
      remaining_pending: 0, videoSaved: 0, videoSavedItems: [], cancelled: !!cancelled,
    };
  }

  // ---- 任务结果级别：running / cancelled / error / warn / ok ----
  TC.levelOf = function (t) {
    if (!t) return 'ok';
    if (t.id === '__update__') {
      const st = TC.updateStatus || t;
      if (st.running) return 'running';
      if (st.error) return 'error';
      if (st.ready_to_restart) return 'ok';
      return 'ok';
    }
    if (t.state === 'running' || t.running === true) return 'running';
    if (t.cancelled === true || t.phase === '已停止') return 'cancelled';
    if (t.state === 'failed') return 'error';
    const r = t.result || {};
    if (t.kind === 'upload' || isVideoTask(t)) {
      const f = Array.isArray(r.failed) ? r.failed.length : 0;
      const rem = Number(r.remaining_pending || 0);
      if (f > 0 || rem > 0) return 'warn';
    }
    if (t.kind === 'photo_link') {
      const f = Array.isArray(r.failed) ? r.failed.length : 0;
      if (f > 0) return 'warn';
    }
    return 'ok';
  };

  TC.isTaskActiveKind = function (kind, extraMatch) {
    for (const t of TC.active.values()) {
      if (t.kind === kind && (!extraMatch || extraMatch(t))) return t;
    }
    return null;
  };

  TC.getUpdateView = function () {
    const st = TC.updateStatus;
    if (!st) return null;
    if (!st.running && !st.ready_to_restart && !st.error) return null;
    return {
      id: '__update__',
      kind: 'update',
      label: st.ready_to_restart ? '程序更新（待重启）' : '程序在线更新',
      running: !!st.running,
      state: st.error ? 'failed' : (st.running ? 'running' : 'done'),
      phase: st.phase || (st.running ? '正在更新…' : '更新完成'),
      percent: typeof st.percent === 'number' ? st.percent : 0,
      details: Array.isArray(st.details) ? st.details : [],
      error: st.error || null,
      cancelled: !st.running && !st.error && /已取消/.test(st.phase || ''),
      ready_to_restart: !!st.ready_to_restart,
      latest: st.latest || '',
      context: { label: '程序在线更新' },
    };
  };

  TC.onSettled = function (fn) { TC._settledHandlers.add(fn); return () => TC._settledHandlers.delete(fn); };
  TC.onTick = function (fn) { TC._tickListeners.add(fn); return () => TC._tickListeners.delete(fn); };

  function notifyTick() {
    for (const fn of Array.from(TC._tickListeners)) {
      try { fn(); } catch (_) {}
    }
  }
  function notifySettled(snap) {
    if (!snap || !snap.task || TC._settledIds.has(snap.task)) return;
    TC._settledIds.add(snap.task);
    if (TC._settledIds.size > 160) {
      const drop = Array.from(TC._settledIds).slice(0, 60);
      drop.forEach((k) => TC._settledIds.delete(k));
    }
    for (const fn of Array.from(TC._settledHandlers)) {
      try { fn(snap); } catch (_) {}
    }
  }

  // ---- 按需轮询：有活跃任务才轮询，归零立刻停表（空闲零轮询红线） ----
  function shouldPoll() {
    if (TC.active.size > 0 || TC.localPrep.size > 0) return true;
    if (TC.updateStatus && TC.updateStatus.running) return true;
    if (TC.updateStatus && TC.updateStatus.ready_to_restart && TC._autoRestartOnIdle) return true;
    return false;
  }

  function toTaskMap(input) {
    if (input instanceof Map) return input;
    const m = new Map();
    if (!input) return m;
    if (typeof input.forEach === 'function' && typeof input.get === 'function') {
      input.forEach((v, k) => m.set(k, v));
      return m;
    }
    try {
      for (const item of input) {
        if (!item) continue;
        if (Array.isArray(item)) m.set(item[0], item[1]);
        else if (item.task) m.set(item.task, item);
      }
    } catch (_) {}
    return m;
  }

  function trimRecentDone() {
    while (TC.recentDone.size > 12) {
      TC.recentDone.delete(TC.recentDone.keys().next().value);
    }
  }

  // 统一对账「上一轮在 active、这一轮已不在 active」的任务：
  // 优先取 nextUnacked 快照通知；被 30 条未确认上限挤掉时异步查 /api/progress 兜底，绝不漏发结束通知。
  function reconcileSettled(prevActiveMap, nextActiveMap, nextUnackedMap) {
    const prevMap = toTaskMap(prevActiveMap);
    const nextMap = toTaskMap(nextActiveMap);
    const unackedMap = toTaskMap(nextUnackedMap);
    for (const [id, prevSnap] of prevMap) {
      if (!id || nextMap.has(id)) continue;
      const snap = unackedMap.get(id);
      if (snap) {
        TC.recentDone.set(id, snap);
        notifySettled(snap);
        continue;
      }
      // 不在未确认列表：单独查一次 /api/progress（返回顶层快照 { task, running, state, result, ... }）。
      tcApi('/api/progress?task=' + encodeURIComponent(id)).then((r) => {
        const s = (r && (r.state || typeof r.running === 'boolean') && r.task) ? r
          : ((r && r.data && (r.data.state || typeof r.data.running === 'boolean')) ? r.data : null);
        if (!s || !s.task) return; // 网络抖动等未拿到快照：不贸然通知结束，交由等待方自愈轮询处理
        if (s.running === true || s.state === 'running') {
          // 实际仍在运行（延迟/竞态）：重新放回活跃表并确保轮询继续。
          TC.active.set(s.task, s);
          renderAll();
          TC.ensurePolling();
          return;
        }
        const finalSnap = Object.assign({}, s);
        if (!finalSnap.result || typeof finalSnap.result !== 'object') {
          finalSnap.result = safeFallbackResult(id, !!finalSnap.cancelled);
        }
        TC.active.delete(id);
        TC.recentDone.set(id, finalSnap);
        if (!finalSnap.acknowledged) TC.unacked.set(id, finalSnap);
        trimRecentDone();
        renderAll();
        notifySettled(finalSnap);
      }).catch(() => { /* 兜底查询失败不抛出，由 onSettled 等待方的自愈定时器继续 */ });
    }
    trimRecentDone();
  }
  TC.reconcileSettled = reconcileSettled;

  TC.ensurePolling = function () {
    if (TC._polling || !shouldPoll()) return;
    TC._polling = true;
    TC._pollTimer = setTimeout(pollTick, 120);
  };

  async function pollTick() {
    if (!shouldPoll() && TC.updateStatus && !TC.updateStatus.running) {
      // 无任务且无需等待更新状态变化：直接停表。
    }
    const prevActive = new Map(TC.active);
    const prevActiveIds = new Set(prevActive.keys());
    const reqs = [tcApi('/api/tasks/active')];
    if (TC.updateStatus && (TC.updateStatus.running || TC.updateStatus.ready_to_restart)) {
      reqs.push(tcApi('/api/update/status'));
    } else {
      reqs.push(Promise.resolve(null));
    }
    const [r, ur] = await Promise.all(reqs);

    if (r && r.ok && r.data) {
      const nextActive = new Map();
      (Array.isArray(r.data.active) ? r.data.active : []).forEach((t) => {
        if (t && t.task) nextActive.set(t.task, t);
      });
      const nextUnacked = new Map();
      (Array.isArray(r.data.unacked) ? r.data.unacked : []).forEach((t) => {
        if (t && t.task) nextUnacked.set(t.task, t);
      });
      TC.active = nextActive;
      // 合并未读：保留本地刚记录但还没重新拉到的项（后端为准）。
      TC.unacked = nextUnacked;
      // 找出「上一轮在跑、这一轮不在 active」的任务：刚刚结束，触发结果回调（含被挤出 unacked 的兜底）。
      reconcileSettled(prevActive, nextActive, nextUnacked);
      // 已完成已确认的也放进 recentDone 供「最近完成」查文件位置（最多保留 12 条）。
      for (const t of nextUnacked.values()) TC.recentDone.set(t.task, t);
      trimRecentDone();
      // 上传类任务跑完后，立即同步一次「遗留未传批次」列表（有 failed/pending 的批次若还在磁盘上可继续操作）。
      const hadUpload = Array.from(prevActiveIds).some((id) => {
        // 从 recentDone 或新快照判断太绕，简单：若刚有任务结束就重查一次未完成批次（仅在任务结束时触发一次，非周期扫描）。
        return TC.recentDone.has(id);
      });
      if (hadUpload) loadUnfinishedBatches();
    }

    if (ur && ur.ok && ur.data) {
      TC.updateStatus = ur.data;
      if (ur.data.ready_to_restart && TC._autoRestartOnIdle && TC.active.size === 0 && TC.localPrep.size === 0) {
        TC._autoRestartOnIdle = false; // 防重复触发
        if (typeof window.performUpdateRestartNow === 'function') {
          setTimeout(() => window.performUpdateRestartNow(false), 600);
        }
      }
    }

    renderAll();
    if (shouldPoll()) {
      TC._pollTimer = setTimeout(pollTick, 400);
    } else {
      TC._polling = false;
      TC._pollTimer = null;
    }
  }

  // 立即拉一次任务状态（新任务启动后、ack 后调用，非周期）。
  TC.refreshNow = async function () {
    const prevActive = new Map(TC.active);
    const r = await tcApi('/api/tasks/active');
    if (r && r.ok && r.data) {
      const nextActive = new Map((r.data.active || []).filter((t) => t && t.task).map((t) => [t.task, t]));
      const nextUnacked = new Map((r.data.unacked || []).filter((t) => t && t.task).map((t) => [t.task, t]));
      TC.active = nextActive;
      TC.unacked = nextUnacked;
      for (const t of nextUnacked.values()) TC.recentDone.set(t.task, t);
      reconcileSettled(prevActive, nextActive, nextUnacked);
    }
    renderAll();
    TC.ensurePolling();
  };

  TC.trackTask = function (taskId) {
    if (!taskId) return;
    TC.localPrep.delete('task:' + taskId);
    TC.refreshNow().then(async () => {
      TC.ensurePolling();
      // 竞态兜底：若任务极短，第一次刷新时它已不在 active 中，则单独查一次它的最终快照并恰好通知一次收尾。
      if (!TC.active.has(taskId)) {
        const r = await tcApi('/api/progress?task=' + encodeURIComponent(taskId));
        const snap = (r && r.state) ? r : ((r && r.data && r.data.state) ? r.data : null);
        if (snap && snap.task) {
          if (snap.state === 'running') {
            TC.active.set(snap.task, snap);
            renderAll();
            TC.ensurePolling();
          } else {
            TC.unacked.set(snap.task, snap);
            TC.recentDone.set(snap.task, snap);
            renderAll();
            notifySettled(snap);
          }
        }
      }
    });
  };

  TC.setLocalPrep = function (key, info) {
    if (!info) TC.localPrep.delete(key);
    else {
      const prev = TC.localPrep.get(key);
      const merged = Object.assign({ key }, info);
      // 防重复点与取消按钮状态不随节流进度刷新丢失
      if (prev) {
        if (prev.cancelling && info.cancelling === undefined) merged.cancelling = true;
        if (merged.cancellable === undefined) merged.cancellable = prev.cancellable;
        if (merged.onCancel === undefined) merged.onCancel = prev.onCancel;
        if (merged.cancelLabel === undefined) merged.cancelLabel = prev.cancelLabel;
      }
      TC.localPrep.set(key, merged);
    }
    renderAll();
    TC.ensurePolling();
  };

  TC.clearLocalPrep = function (key) {
    TC.localPrep.delete(key);
    renderAll();
  };

  async function loadUnfinishedBatches() {
    const r = await tcApi('/api/photo-batches/pending');
    if (r && r.ok && Array.isArray(r.data)) {
      // 已经在 TC.active 里跑的批次不重复列为「上次未传完」
      const activeBatches = new Set(Array.from(TC.active.values()).map((t) => t.context && t.context.batch_id).filter(Boolean));
      TC.unfinishedBatches = r.data.filter((b) => b && b.batch_id && !activeBatches.has(b.batch_id));
      renderAll();
    }
  }

  TC.loadUnfinishedBatches = loadUnfinishedBatches;

  // ---- 启动接管：WebView 创建后首屏就绪时执行一次（关窗再从托盘打开、F5 刷新都走这里） ----
  TC.bootstrap = async function () {
    if (TC.bootstrapped || TC._bootstrapping) return;
    TC._bootstrapping = true;
    try {
      const [r, ur, br] = await Promise.all([
        tcApi('/api/tasks/active'),
        tcApi('/api/update/status'),
        tcApi('/api/photo-batches/pending'),
      ]);
      if (r && r.ok && r.data) {
        TC.active = new Map((r.data.active || []).filter((t) => t && t.task).map((t) => [t.task, t]));
        TC.unacked = new Map((r.data.unacked || []).filter((t) => t && t.task).map((t) => [t.task, t]));
        for (const t of TC.unacked.values()) TC.recentDone.set(t.task, t);
      }
      if (ur && ur.ok && ur.data) TC.updateStatus = ur.data;
      if (br && br.ok && Array.isArray(br.data)) {
        const activeBatches = new Set(Array.from(TC.active.values()).map((t) => t.context && t.context.batch_id).filter(Boolean));
        TC.unfinishedBatches = br.data.filter((b) => b && b.batch_id && !activeBatches.has(b.batch_id));
      }
      TC.bootstrapped = true;
      renderAll();
      TC.ensurePolling();
    } finally {
      TC._bootstrapping = false;
    }
  };

  // 纯事件驱动启动：监听 #appRoot 揭开（hidden 移除）即触发一次 bootstrap，零启动轮询。
  (function watchAppReady() {
    const app = document.getElementById('appRoot');
    if (app && !app.hidden) {
      setTimeout(() => TC.bootstrap(), 30);
      return;
    }
    if (app && typeof MutationObserver !== 'undefined') {
      const obs = new MutationObserver(() => {
        if (!app.hidden) { obs.disconnect(); setTimeout(() => TC.bootstrap(), 30); }
      });
      obs.observe(app, { attributes: true, attributeFilter: ['hidden'] });
    } else {
      document.addEventListener('DOMContentLoaded', () => TC.bootstrap(), { once: true });
    }
  })();

  function renderAll() {
    try { renderSummaryBar(); } catch (_) {}
    try { renderVersionAnchor(); } catch (_) {}
    try { syncInlineAnchors(); } catch (_) {}
    try { renderAggregateNotice(); } catch (_) {}
    try { renderTaskCenterModal(); } catch (_) {}
    notifyTick();
  }
  TC.renderAll = renderAll;

  // ---- 侧边栏「最多一行」任务汇总条 ----
  function renderSummaryBar() {
    const bar = document.getElementById('taskSummaryBar');
    const txt = document.getElementById('taskSummaryText');
    const pctEl = document.getElementById('taskSummaryPct');
    if (!bar || !txt || !pctEl) return;

    const unackedList = Array.from(TC.unacked.values());
    const errs = unackedList.filter((t) => TC.levelOf(t) === 'error');
    const warns = unackedList.filter((t) => TC.levelOf(t) === 'warn');
    const stoppedRem = unackedList.filter((t) => TC.levelOf(t) === 'cancelled' && Number((t.result || {}).remaining_pending || 0) > 0);
    const upd = TC.getUpdateView();
    const runningList = Array.from(TC.active.values());
    const runningCount = runningList.length + (upd && upd.running ? 1 : 0) + TC.localPrep.size;

    bar.classList.remove('is-error', 'is-warn', 'is-running');
    if (errs.length > 0) {
      bar.classList.remove('hidden');
      bar.classList.add('is-error');
      txt.textContent = errs.length === 1 ? `${errs[0].label}失败 · 点击处理` : `${errs.length} 个任务失败 · 点击处理`;
      pctEl.textContent = '';
      bar.title = '有后台任务失败，点击查看原因、重试或去处理';
      return;
    }
    if (warns.length > 0 || stoppedRem.length > 0) {
      bar.classList.remove('hidden');
      bar.classList.add('is-warn');
      if (warns.length === 0 && stoppedRem.length > 0) {
        const remSum = stoppedRem.reduce((s, t) => s + (Number((t.result || {}).remaining_pending) || 0), 0);
        txt.textContent = `有已停止任务，剩余 ${remSum} 项可继续 · 点击处理`;
      } else {
        const wn = warns.length + stoppedRem.length;
        txt.textContent = wn === 1 ? '部分项目未传成功 · 点击处理' : `${wn} 项结果需要处理 · 点击处理`;
      }
      pctEl.textContent = '';
      bar.title = '有部分失败、已停止待继续或未完成的项目，点击查看与重试';
      return;
    }
    if (TC.unfinishedBatches.length > 0 && runningCount === 0) {
      bar.classList.remove('hidden');
      bar.classList.add('is-warn');
      const n = TC.unfinishedBatches.reduce((s, b) => s + (Number(b.pending) || 0), 0);
      txt.textContent = `上次还有 ${n} 张照片没传完 · 继续`;
      pctEl.textContent = '';
      bar.title = '上次上传被中断或取消，照片已暂存，点击可一键继续（已传好的不会重传）';
      return;
    }
    if (upd && upd.running) {
      bar.classList.remove('hidden');
      bar.classList.add('is-running');
      const extra = runningCount > 1 ? `（共 ${runningCount} 项）` : '';
      txt.textContent = `正在更新程序${extra}`;
      pctEl.textContent = `${Math.round(Number(upd.percent) || 0)}%`;
      bar.title = '更新正在后台进行，切页面不中断；点击查看阶段与明细';
      return;
    }
    if (runningCount > 0) {
      bar.classList.remove('hidden');
      bar.classList.add('is-running');
      const first = runningList[0] || null;
      const p = first && typeof first.percent === 'number' ? Math.round(first.percent) : null;
      txt.textContent = runningCount > 1 ? `${runningCount} 个后台任务进行中` : (first ? first.label : '正在准备照片…');
      pctEl.textContent = p !== null ? `${p}%` : '';
      bar.title = '后台任务正在运行，切页面不中断；点击查看进度明细、重试或取消';
      return;
    }
    // 已就绪待重启（但用户暂停了自动重启）也提示一行入口
    if (upd && upd.ready_to_restart) {
      bar.classList.remove('hidden');
      bar.classList.add('is-warn');
      txt.textContent = `新版本 v${upd.latest || ''} 已就绪 · 重启生效`;
      pctEl.textContent = '重启';
      return;
    }
    bar.classList.add('hidden');
  }

  function renderVersionAnchor() {
    const box = document.getElementById('versionText');
    if (!box) return;
    const st = TC.updateStatus;
    if (st && st.running) {
      if (typeof window.renderVersionBoxUpdating === 'function') window.renderVersionBoxUpdating(st);
    } else if (box.classList.contains('is-updating')) {
      if (typeof window.renderVersionBoxBase === 'function') window.renderVersionBoxBase();
    }
  }

  // ---- 原位轻量进度胶囊：放在原按钮后面（正常文档流），重绘页面后自动挂回 ----
  const ANCHOR_SPECS = [
    { key: 'exp-fire-word', sel: '#exportBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'fire-word' },
    { key: 'exp-tenant-word', sel: '#tenantExportBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'tenant-word' },
    { key: 'exp-tenant-ld', sel: '#tenantLedgerBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'tenant-ledger-docx' },
    { key: 'exp-tenant-lx', sel: '#tenantLedgerXlsxBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'tenant-ledger-xlsx' },
    { key: 'exp-ledger-x', sel: '#ledgerExport', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'ledger-xlsx' },
    { key: 'exp-daily-p', sel: '#dhExportBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'photos' },
    { key: 'exp-photo-p', sel: '#dataPhotoExportBtn', match: (t) => t.kind === 'export' && (t.context || {}).export_kind === 'photos' },
    { key: 'exp-backup', sel: '#dataBackupBtn', match: (t) => t.kind === 'backup' },
    { key: 'gc-clean', sel: '#dataCacheCleanBtn', match: (t) => t.kind === 'gc' },
    { key: 'up-daily', sel: '#dhPickBtn', match: (t) => isVideoTask(t) || (t.kind === 'upload' && (t.context || {}).upload_kind === 'daily') },
    { key: 'up-fire', sel: '#firePhotoDrop', match: (t) => t.kind === 'upload' && !isVideoTask(t) && (t.context || {}).upload_kind === 'fire' },
    { key: 'plk-fire', sel: '#linkDailyFirePhotos', match: (t) => t.kind === 'photo_link' && (t.context || {}).target_kind === 'fire' },
    { key: 'plk-tenant', sel: '#teLinkDaily', match: (t) => t.kind === 'photo_link' && (t.context || {}).target_kind === 'tenant' },
  ];

  function syncInlineAnchors() {
    // 1) 清理已不匹配运行任务的旧胶囊
    document.querySelectorAll('.inline-task-chip[data-anchor-key]').forEach((chip) => {
      const k = chip.getAttribute('data-anchor-key');
      const spec = ANCHOR_SPECS.find((s) => s.key === k);
      const prepChip = chip.getAttribute('data-prep-key');
      let still = false;
      if (prepChip && TC.localPrep.has(prepChip)) still = true;
      if (!still && spec) {
        for (const t of TC.active.values()) {
          if (spec.match(t)) { still = true; break; }
        }
      }
      if (!still) chip.remove();
    });

    // 2) 给当前 DOM 里存在的锚点挂载/刷新胶囊
    for (const spec of ANCHOR_SPECS) {
      const btn = document.querySelector(spec.sel);
      if (!btn || !btn.isConnected) continue;
      let task = null;
      for (const t of TC.active.values()) {
        if (spec.match(t)) { task = t; break; }
      }
      if (!task) continue;
      let chip = btn.parentElement ? btn.parentElement.querySelector(`.inline-task-chip[data-anchor-key="${spec.key}"]`) : null;
      // 若按钮重绘导致 chip 被清除，插到按钮后面；若按钮是 dropzone（块级），插到按钮内部末尾更美观
      if (!chip) {
        chip = document.createElement('span');
        chip.className = 'inline-task-chip';
        chip.setAttribute('data-anchor-key', spec.key);
        chip.onclick = (ev) => {
          ev.preventDefault();
          ev.stopPropagation();
          const tid = chip.getAttribute('data-task-id');
          if (tid && typeof window.openTaskDetailInCenter === 'function') window.openTaskDetailInCenter(tid);
        };
        btn.insertAdjacentElement('afterend', chip);
      }
      chip.setAttribute('data-task-id', task.task || '');
      const pct = typeof task.percent === 'number' ? Math.round(task.percent) : null;
      const isUp = task.kind === 'upload' || isVideoTask(task);
      const ratio = isUp && task.phase ? (String(task.phase).match(/\d+\/\d+/) || [''])[0] : '';
      const shortLabel = isUp
        ? `上传中${ratio ? ' ' + ratio : (pct !== null ? ' ' + pct + '%' : '')} · 查看`
        : `${String(task.label || '任务').slice(0, 10)} ${pct !== null ? pct + '%' : '…'}`;
      const html = `<span class="itc-bar"><i style="width:${pct !== null ? pct : 30}%"></i></span><span>${esc(shortLabel)}</span>`;
      if (chip._lastHtml !== html) {
        chip.innerHTML = html;
        chip._lastHtml = html;
      }
      chip.title = `${task.label || '任务'}（后台运行中，切页不中断；点击查看详情）`;
    }
  }
  window.onViewRendered = function () { try { syncInlineAnchors(); } catch (_) {} };

  // ---- 聚合未处理常驻提醒：失败/部分失败在右下角只合并成一张卡，绝不刷屏 ----
  function findAttentionToastEl() {
    const t = document.getElementById('toast');
    if (!t) return null;
    for (const item of Array.from(t.children)) {
      if (item._toastKey === 'tc-attention') return item;
    }
    return null;
  }

  function currentAttentionSig(errs, warns) {
    return errs.map((t) => t.task).sort().join(',') + '|' + warns.map((t) => t.task).sort().join(',');
  }

  function renderAggregateNotice() {
    const unackedList = Array.from(TC.unacked.values());
    const errs = unackedList.filter((t) => TC.levelOf(t) === 'error');
    const warns = unackedList.filter((t) => TC.levelOf(t) === 'warn');
    const el = findAttentionToastEl();
    if (!errs.length && !warns.length) {
      if (el) {
        el.remove();
        const t = document.getElementById('toast');
        if (t && !t.querySelector('.toast-item')) t.classList.add('hidden');
      }
      TC._noticeDismissedSig = '';
      return;
    }
    const sig = currentAttentionSig(errs, warns);
    if (!el && sig && sig === TC._noticeDismissedSig) {
      return; // 用户手动收起过这一批提醒：不反复糊脸，侧边栏红字/红点继续常驻提醒
    }
    const parts = [];
    if (errs.length) {
      const why = String(errs[0].error || errs[0].phase || '').slice(0, 36);
      parts.push(errs.length === 1 ? `1 个后台任务失败（${why}）` : `${errs.length} 个后台任务失败`);
    }
    if (warns.length) {
      parts.push(warns.length === 1 ? String(warns[0].phase || '部分项目未成功') : `${warns.length} 项上传部分失败`);
    }
    const idsSnapshot = errs.concat(warns).map((t) => t.task);
    const ret = toast(parts.join('；') + '。可查看原因、重试或去处理', errs.length > 0, {
      sticky: true,
      level: errs.length > 0 ? undefined : 'warn',
      key: 'tc-attention',
      actions: [
        { label: '去处理', primary: true, onClick: () => { TC._noticeDismissedSig = ''; openTaskCenterModal(); } },
        { label: '知道了', onClick: () => ackTasks(idsSnapshot) },
      ],
    });
    if (ret) {
      const closeBtn = ret.querySelector('.toast-close');
      if (closeBtn && !closeBtn._tcWrapped) {
        closeBtn._tcWrapped = true;
        const origClick = closeBtn.onclick;
        closeBtn.onclick = (ev) => {
          TC._noticeDismissedSig = currentAttentionSig(
            Array.from(TC.unacked.values()).filter((t) => TC.levelOf(t) === 'error'),
            Array.from(TC.unacked.values()).filter((t) => TC.levelOf(t) === 'warn'),
          );
          if (origClick) origClick(ev);
        };
      }
    }
  }

  async function ackTasks(ids) {
    const list = Array.isArray(ids) ? ids.filter(Boolean) : [];
    if (!list.length) return;
    await Promise.all(list.map((id) => tcApi('/api/tasks/ack', { task: id })));
    list.forEach((id) => {
      const t = TC.unacked.get(id);
      if (t) { TC.recentDone.set(id, t); TC.unacked.delete(id); }
    });
    TC._noticeDismissedSig = '';
    renderAll();
  }
  TC.ackTasks = ackTasks;

  // ==================== 独立任务中心弹窗（#taskDetailMask，绝不碰 #modalBox） ====================
  let _tcModalMode = 'list';   // 'list' | 'detail'
  let _tcDetailId = '';
  let _tcModalHtmlCache = '';
  let _tcMouseDown = false;

  window.openTaskCenterModal = function () {
    _tcModalMode = 'list';
    _tcModalHtmlCache = '';
    const m = document.getElementById('taskDetailMask');
    if (m) m.classList.remove('hidden');
    renderTaskCenterModal();
  };
  window.closeTaskCenterModal = function () {
    const m = document.getElementById('taskDetailMask');
    if (m) m.classList.add('hidden');
    _tcModalHtmlCache = '';
  };
  window.openTaskDetailInCenter = function (taskId) {
    if (!taskId) { window.openTaskCenterModal(); return; }
    _tcModalMode = 'detail';
    _tcDetailId = String(taskId);
    _tcModalHtmlCache = '';
    const m = document.getElementById('taskDetailMask');
    if (m) m.classList.remove('hidden');
    renderTaskCenterModal();
  };
  window.openUpdateDetailModal = function () { window.openTaskDetailInCenter('__update__'); };

  function isTcModalOpen() {
    const m = document.getElementById('taskDetailMask');
    return !!(m && !m.classList.contains('hidden'));
  }

  function findSnapById(id) {
    if (id === '__update__') return TC.getUpdateView();
    return TC.active.get(id) || TC.unacked.get(id) || TC.recentDone.get(id) || null;
  }

  function detailLinesHtml(list, limit) {
    const arr = (Array.isArray(list) ? list : []).map((x) => String(x));
    const tail = limit ? arr.slice(-limit) : arr.slice(-200);
    if (!tail.length) return '';
    return tail.map((d) => {
      const cls = d.startsWith('✓') ? 'progress-ok' : (d.startsWith('✗') ? 'progress-bad' : (d.startsWith('↷') ? 'progress-skip' : ''));
      return `<div class="${cls}">${esc(d)}</div>`;
    }).join('');
  }

  function fmtElapsed(sec) {
    const s = Math.max(0, Number(sec) || 0);
    if (s < 60) return s + ' 秒';
    return Math.floor(s / 60) + ' 分 ' + (s % 60) + ' 秒';
  }

  // 视频任务详情：直接展示任务快照里的统计与文件名，绝不请求 /api/photo-batch/detail（视频批次不在照片暂存目录）。
  function videoSnapshotDetailHtml(t) {
    const r = (t && t.result) || {};
    const run = t && (t.running === true || t.state === 'running');
    const lines = [];
    if (run) {
      lines.push(String(t.phase || '正在后台处理视频…'));
      if (Array.isArray(t.details) && t.details.length) lines.push(...t.details.slice(-12).map((x) => String(x)));
    } else {
      const vSaved = Number(r.videoSaved != null ? r.videoSaved : r.saved) || 0;
      const dup = Number(r.duplicates) || 0;
      const rf = Array.isArray(r.failed) ? r.failed : [];
      const rem = Number(r.remaining_pending) || 0;
      lines.push(`视频本批汇总：新增 ${vSaved} 个 · 重复跳过 ${dup} 个 · 未成功 ${runFailCount(r) || rf.length} 个${rem ? ` · 剩余待继续 ${rem} 个` : ''}`);
      const vItems = Array.isArray(r.videoSavedItems) ? r.videoSavedItems : (r.videoSaved != null ? [] : (Array.isArray(r.saved_items) ? r.saved_items : []));
      if (vItems.length) {
        lines.push('已加入视频：' + vItems.map((it) => String((it && it.name) || it || '')).filter(Boolean).slice(0, 40).join('、'));
      }
      rf.slice(0, 40).forEach((f) => lines.push('✗ ' + failLineText(f)));
      if (Array.isArray(t.details) && t.details.length) lines.push(...t.details.slice(-15).map((x) => String(x)));
    }
    return lines.map((s) => `<div class="${s.startsWith('✗') ? 'progress-bad' : (s.startsWith('✓') ? 'progress-ok' : '')}">${esc(s)}</div>`).join('');
  }

  function snapCardHtml(t, mode, isHistory) {
    const id = t.task || t.id || '';
    const lvl = TC.levelOf(t);
    const stCls = lvl === 'running' ? 'st-run' : (lvl === 'error' ? 'st-err' : (lvl === 'warn' ? 'st-warn' : (lvl === 'ok' ? 'st-ok' : (lvl === 'cancelled' ? 'st-cancel' : ''))));
    const pct = typeof t.percent === 'number' ? Math.max(0, Math.min(100, Math.round(t.percent))) : null;
    const badge = lvl === 'running' ? (pct !== null ? pct + '%' : '进行中')
      : lvl === 'error' ? '失败' : lvl === 'warn' ? '需处理' : lvl === 'cancelled' ? '已停止' : '已完成';
    const barCls = (t.kind !== 'update' && pct === null && lvl === 'running') ? 'tc-track is-indet' : 'tc-track';
    const barW = pct !== null ? pct : 35;
    const phaseTxt = t.error ? `${t.phase || '失败'}：${t.error}` : (t.phase || '');
    const elapsed = lvl === 'running' && t.elapsed_secs !== undefined ? ` · 已用时 ${fmtElapsed(t.elapsed_secs)}` : '';
    let details = (mode === 'detail' || lvl === 'running') ? detailLinesHtml(t.details, mode === 'detail' ? 200 : 4) : '';
    // 失败 / 部分失败卡片：在列表里直接列出失败文件与原因（最多 6 条，更多给「详情」看全部），不让用户多找一层。
    let failBlock = '';
    if (lvl === 'error' || lvl === 'warn' || lvl === 'cancelled') {
      const rf = (t.result && Array.isArray(t.result.failed)) ? t.result.failed : [];
      const failLines = rf.length ? rf.map((x) => '✗ ' + failLineText(x)) : (lvl !== 'cancelled' && Array.isArray(t.details) ? t.details.filter((d) => String(d).startsWith('✗')) : []);
      if (failLines.length) {
        const cap = mode === 'detail' ? 100 : 6;
        const shown = failLines.slice(0, cap).map((d) => `<div class="progress-bad">${esc(String(d))}</div>`).join('');
        const more = failLines.length > cap ? `<div class="muted">… 共 ${failLines.length} 条失败明细，点下方「详情」查看全部</div>` : '';
        failBlock = `<div class="tc-details">${shown}${more}</div>`;
        details = ''; // 失败块已展示，下面不再重复刷一屏普通明细
      }
    }

    const actions = [];
    if (isHistory) {
      // 历史完成区只做展示与查看结果，不再显示重试/取消/继续等处理按钮，避免已确认的旧任务被误点。
    } else if (lvl === 'running') {
      if (id !== '__update__') actions.push(`<button type="button" class="btn sm danger" data-tc-act="cancel" data-id="${esc(id)}">取消任务</button>`);
      else actions.push(`<button type="button" class="btn sm danger" data-tc-act="cancel" data-id="__update__">取消下载</button>`);
      actions.push(`<button type="button" class="btn sm primary" data-tc-act="close">收起，后台继续</button>`);
    } else {
      if (lvl === 'error' || lvl === 'warn' || lvl === 'cancelled') {
        // 重试类按钮按类型细分
        if (t.kind === 'upload' || isVideoTask(t)) {
          const r = t.result || {};
          const fcount = runFailCount(r);
          const rem = Number(r.remaining_pending || 0);
          const bctx = t.context || {};
          const bid = r.batch_id || bctx.batch_id || '';
          const unit = isVideoTask(t) ? '个' : '张';
          if (bid && fcount > 0) actions.push(`<button type="button" class="btn sm primary" data-tc-act="upload-retry-failed" data-batch="${esc(bid)}" data-id="${esc(id)}">重试失败 ${fcount} ${unit}</button>`);
          if (bid && rem > 0) actions.push(`<button type="button" class="btn sm ${fcount > 0 ? '' : 'primary'}" data-tc-act="upload-resume" data-batch="${esc(bid)}" data-id="${esc(id)}">继续剩余 ${rem} ${unit}</button>`);
          if (bid) actions.push(`<button type="button" class="btn sm" data-tc-act="batch-discard" data-batch="${esc(bid)}" data-id="${esc(id)}">丢弃未传</button>`);
          if (!bid && !isVideoTask(t) && (fcount > 0 || rem > 0)) actions.push(`<button type="button" class="btn sm primary" data-tc-act="retry" data-id="${esc(id)}">重试</button>`);
        } else if (t.kind !== 'update') {
          actions.push(`<button type="button" class="btn sm primary" data-tc-act="retry" data-id="${esc(id)}">重试</button>`);
        }
        actions.push(`<button type="button" class="btn sm" data-tc-act="goto" data-id="${esc(id)}">去对应页面</button>`);
        actions.push(`<button type="button" class="btn sm" data-tc-act="ack" data-id="${esc(id)}">知道了</button>`);
      }
      // 完成后的快捷动作
      const r = t.result || {};
      if (r && (r.path || r.filename) && (t.kind === 'export' || t.kind === 'backup')) {
        actions.push(`<button type="button" class="btn sm ${lvl === 'ok' ? 'primary' : ''}" data-tc-act="open-path" data-path="${esc(r.path || '')}" data-file="${esc(r.filename || '')}">打开文件位置</button>`);
      }
      if (t.kind === 'gc' && t.state === 'done') {
        const freed = Number(r.freedBytes || 0);
        const cnt = Number(r.removedFiles || 0);
        if (!details) actions.push(`<span class="muted" style="font-size:12px;margin-right:auto">已清理 ${cnt} 个缓存文件${freed ? '，释放 ' + (freed / 1048576).toFixed(1) + ' MB' : ''}</span>`);
      }
    }

    const showDetailBtn = mode !== 'detail' && id && (lvl === 'running' || lvl === 'error' || lvl === 'warn' || lvl === 'cancelled' || t.kind === 'upload' || isVideoTask(t));
    const isVid = isVideoTask(t);
    let batchBlock = '';
    if (mode === 'detail' && id) {
      if (t.kind === 'upload' && !isVid) {
        batchBlock = `<div class="tc-batch-live" data-batch-live="${esc((t.context || {}).batch_id || (t.result || {}).batch_id || '')}" style="margin-top:6px;font-size:12px;color:var(--muted)"></div>`;
      } else if (isVid) {
        batchBlock = `<div class="tc-details">${videoSnapshotDetailHtml(t)}</div>`;
      }
    }
    return `<div class="tc-item ${stCls}">
      <div class="tc-item-top">
        <span class="tc-item-title">${esc(t.label || '后台任务')}</span>
        <span class="tc-item-pct">${esc(badge)}</span>
      </div>
      ${phaseTxt ? `<div class="tc-phase">${esc(phaseTxt)}${elapsed}</div>` : (elapsed ? `<div class="tc-phase">${esc(elapsed.slice(3))}</div>` : '')}
      ${lvl === 'running' ? `<div class="${barCls}"><i style="width:${barW}%"></i></div>` : ''}
      ${failBlock ? failBlock : (details ? `<div class="tc-details">${details}</div>` : '')}
      ${batchBlock}
      <div class="tc-actions">
        ${showDetailBtn ? `<button type="button" class="btn sm" data-tc-act="open-detail" data-id="${esc(id)}">详情</button>` : ''}
        ${actions.join('')}
      </div>
    </div>`;
  }

  function buildListHtml() {
    const parts = [];
    const unackedList = Array.from(TC.unacked.values());
    const need = unackedList.filter((t) => TC.levelOf(t) === 'error' || TC.levelOf(t) === 'warn');
    const cancelledUnacked = unackedList.filter((t) => TC.levelOf(t) === 'cancelled');
    const runningList = Array.from(TC.active.values());
    const upd = TC.getUpdateView();
    const updRunning = upd && upd.running ? [upd] : [];
    const prepList = Array.from(TC.localPrep.values());
    const activeBatchIds = new Set(runningList.map((t) => (t.context || {}).batch_id).filter(Boolean));
    const unfinished = TC.unfinishedBatches.filter((b) => b && !activeBatchIds.has(b.batch_id));

    if (need.length) {
      parts.push(`<div class="tc-sec-title">需要你处理（${need.length}）</div>` + need.map((t) => snapCardHtml(t, 'list')).join(''));
    }
    if (cancelledUnacked.length) {
      parts.push(`<div class="tc-sec-title">已停止（${cancelledUnacked.length}）</div>` + cancelledUnacked.map((t) => snapCardHtml(t, 'list')).join(''));
    }
    if (runningList.length || updRunning.length || prepList.length) {
      parts.push(`<div class="tc-sec-title">正在进行（${runningList.length + updRunning.length + prepList.length}）</div>`);
      parts.push(updRunning.map((t) => snapCardHtml(t, 'list')).join(''));
      parts.push(runningList.map((t) => snapCardHtml(t, 'list')).join(''));
      prepList.forEach((p) => {
        const canCancel = p.cancellable === true && typeof p.onCancel === 'function';
        const prepPhase = p.cancelling ? (p.cancelPhase || '正在停止暂存剩余文件，已传完整部分继续处理…') : (p.phase || '正在把照片写入本机暂存区…');
        const cancelBtn = canCancel
          ? `<div class="tc-actions"><button type="button" class="btn sm danger" data-prep-cancel="${esc(p.key)}"${p.cancelling ? ' disabled' : ''}>${p.cancelling ? '正在取消…' : esc(p.cancelLabel || '取消剩余（已传部分保留）')}</button></div>`
          : '';
        parts.push(`<div class="tc-item st-run"><div class="tc-item-top"><span class="tc-item-title">${esc(p.label || '准备上传照片')}</span><span class="tc-item-pct">${esc(p.cancelling ? '停止中' : (p.pctText || '准备中'))}</span></div><div class="tc-phase">${esc(prepPhase)}</div><div class="tc-track ${p.percent ? '' : 'is-indet'}"><i style="width:${p.percent || 35}%"></i></div>${cancelBtn}</div>`);
      });
    }
    if (unfinished.length) {
      parts.push(`<div class="tc-sec-title">上次未传完的照片（可一键继续，已传好的不重复）</div>`);
      unfinished.forEach((b) => {
        parts.push(`<div class="tc-item st-warn">
          <div class="tc-item-top"><span class="tc-item-title">${esc(b.label || '上传照片')}（上次剩余 ${Number(b.pending) || 0} 张未传）</span><span class="tc-item-pct">待继续</span></div>
          <div class="tc-phase">已安全暂存在本机，继续上传即可接着传；已经入库的照片不会受影响。</div>
          <div class="tc-actions">
            <button type="button" class="btn sm primary" data-tc-act="batch-resume-raw" data-batch="${esc(b.batch_id)}">继续剩余 ${Number(b.pending) || 0} 张</button>
            <button type="button" class="btn sm" data-tc-act="batch-discard" data-batch="${esc(b.batch_id)}">丢弃未传</button>
          </div>
        </div>`);
      });
    }
    if (upd && upd.ready_to_restart) {
      parts.push(`<div class="tc-item st-warn">
        <div class="tc-item-top"><span class="tc-item-title">新版本 v${esc(upd.latest || '')} 已下载安装好</span><span class="tc-item-pct">待重启</span></div>
        <div class="tc-phase">${TC.active.size ? '正在等当前其他任务跑完再自动重启（不会打断它们）。' : '重启后新版本生效。'}</div>
        <div class="tc-actions">
          <button type="button" class="btn sm primary" data-tc-act="restart-now">立即重启生效</button>
          ${TC.active.size ? `<button type="button" class="btn sm" data-tc-act="postpone-restart">暂不自动重启</button>` : ''}
        </div>
      </div>`);
    }
    const doneList = Array.from(TC.recentDone.values()).filter((t) => !TC.unacked.has(t.task) && !TC.active.has(t.task) && t.state !== 'running');
    if (doneList.length) {
      const tail = doneList.slice(-6).reverse();
      parts.push(`<div class="tc-sec-title">最近完成</div>` + tail.map((t) => snapCardHtml(t, 'list', true)).join(''));
    }
    if (!parts.length) {
      parts.push('<div class="tc-empty">✓ 当前没有正在运行的后台任务<br><br><span style="font-size:12px">以后导出报告、批量上传照片、下载更新都可以在后台运行，你可以随便切换到其他页面继续工作。</span></div>');
    }
    return parts.join('');
  }

  function buildDetailHtml() {
    const t = findSnapById(_tcDetailId);
    if (!t) {
      return `<div class="tc-empty">该任务记录已结束清理或不存在。<br><br><button type="button" class="btn" data-tc-act="back-list">返回任务列表</button></div>`;
    }
    return `<div style="margin-bottom:8px"><button type="button" class="btn sm" data-tc-act="back-list">‹ 返回任务中心</button></div>` + snapCardHtml(t, 'detail');
  }

  function renderTaskCenterModal() {
    if (!isTcModalOpen() || _tcMouseDown) return;
    const box = document.getElementById('taskDetailBox');
    if (!box) return;
    const isDetail = _tcModalMode === 'detail' && !!_tcDetailId;
    const title = isDetail ? '任务详情' : '后台任务中心';
    const headExtra = !isDetail ? `<button type="button" class="btn sm" data-tc-act="ack-all" title="把当前所有完成/失败提醒标记为已知晓">全部知道了</button>` : '';
    const html = `<div class="tc-head">
        <h3>${esc(title)}</h3>
        ${headExtra}
        <button type="button" class="modal-x" data-tc-act="close" title="关闭（后台任务继续运行）" aria-label="关闭" style="position:static">×</button>
      </div>
      <div class="tc-body">${isDetail ? buildDetailHtml() : buildListHtml()}</div>
      <div class="tc-foot"><span class="muted" style="font-size:12px;margin-right:auto">收起窗口不会中断后台任务；进度随时看左侧任务条。</span><button type="button" class="btn primary" data-tc-act="close">收起窗口</button></div>`;
    if (html === _tcModalHtmlCache) return;
    const bodyEl = box.querySelector('.tc-body');
    const st = bodyEl ? bodyEl.scrollTop : 0;
    box.innerHTML = html;
    const newBody = box.querySelector('.tc-body');
    if (newBody) newBody.scrollTop = st;
    _tcModalHtmlCache = html;
    // 上传详情里补充逐张状态汇总（异步查一次批次详情即可，不阻塞主渲染）
    if (isDetail) {
      const live = box.querySelector('[data-batch-live]');
      const detailTask = findSnapById(_tcDetailId);
      if (live && live.getAttribute('data-batch-live') && !isVideoTask(detailTask)) {
        const bid = live.getAttribute('data-batch-live');
        tcApi('/api/photo-batch/detail?batch=' + encodeURIComponent(bid)).then((r) => {
          if (!r || !r.ok || !live.isConnected || isVideoTask(findSnapById(_tcDetailId))) return;
          const s = (r.data && r.data.summary) || {};
          live.textContent = `批次累计：共 ${s.total || 0} 张 · 已入库 ${s.saved || 0} · 重复跳过 ${s.duplicate || 0} · 待传 ${s.pending || 0} · 未成功 ${s.failed || 0}`;
        });
      }
    }
  }

  // ---- 鼠标按下期间不重绘弹窗 DOM，防止按钮在 click 触发前被替换而吞掉点击 ----
  (function bindTcBoxEvents() {
    const box = document.getElementById('taskDetailBox');
    if (!box || box._tcBound) return;
    box._tcBound = true;
    box.addEventListener('mousedown', () => { _tcMouseDown = true; });
    document.addEventListener('mouseup', () => {
      if (_tcMouseDown) { _tcMouseDown = false; renderTaskCenterModal(); }
    });
    box.addEventListener('click', (e) => {
      const prepBtn = e.target && e.target.closest ? e.target.closest('[data-prep-cancel]') : null;
      if (prepBtn && box.contains(prepBtn)) {
        e.preventDefault();
        e.stopPropagation();
        const key = prepBtn.getAttribute('data-prep-cancel');
        const entry = TC.localPrep.get(key);
        if (entry && !entry.cancelling && typeof entry.onCancel === 'function') {
          entry.cancelling = true;
          prepBtn.disabled = true;
          prepBtn.textContent = '正在取消…';
          try { entry.onCancel(); } catch (_) {}
          renderTaskCenterModal();
        }
        return;
      }
      const btn = e.target && e.target.closest ? e.target.closest('[data-tc-act]') : null;
      if (!btn || !box.contains(btn)) return;
      e.preventDefault();
      e.stopPropagation();
      handleTcAction(btn.getAttribute('data-tc-act'), btn);
    });
  })();

  async function tcConfirm(msg, opts) {
    const pr = askConfirm(msg, opts);
    // askConfirm 同步插入 .confirm-mask（默认 z-index 10001），提到任务中心浮层（10050）之上确保可见可点。
    document.querySelectorAll('.confirm-mask').forEach((m) => { m.style.zIndex = '10060'; });
    return pr;
  }

  async function retryBatchTask(act, btn, id, bid, modeOverride) {
    const mode = modeOverride || (act === 'upload-retry-failed' ? 'failed' : 'pending');
    btn.disabled = true;
    const snap = findSnapById(id);
    const isVid = isVideoTask(snap);
    const url = isVid ? '/api/video-batch/retry' : '/api/photo-batch/retry';
    // 视频批次可能同时留有上次未传完的半片：带 allow_partial 让已传完整的待重试项先入库，未完整项继续留 pending 不卡住整批。
    const body = isVid ? { batch_id: bid, mode, allow_partial: true } : { batch_id: bid, mode };
    const r = await tcApi(url, body);
    if (r && r.ok && r.data && r.data.task) {
      if (id) await TC.ackTasks([id]);
      TC.loadUnfinishedBatches();
      if (_tcModalMode === 'detail' && _tcDetailId !== r.data.task) _tcDetailId = r.data.task;
      TC.trackTask(r.data.task);
      if (isVid) toast(mode === 'failed' ? '已开始重试未成功的视频（已入库的不会重复）' : '已继续上传剩余视频');
      else toast(mode === 'failed' ? '已开始重试未成功的照片（自动去重，已入库的不会重复）' : '已继续上传剩余照片');
      window.openTaskDetailInCenter(r.data.task);
    } else {
      btn.disabled = false;
      toast((r && r.error) || '无法启动上传，请稍后再试', true);
    }
  }

  // 任务上下文里的项目与当前项目不一致时：在列表内可安全切换；不在列表内只提示不乱改项目。
  function switchTaskProjectIfNeeded(ctxProject) {
    if (!ctxProject || typeof S === 'undefined' || S.project === ctxProject) return true;
    const list = Array.isArray(S.projects) ? S.projects : [];
    if (!list.includes(ctxProject)) {
      toast(`该任务属于项目「${ctxProject}」，当前项目列表中未找到，已仅跳转到对应页面（请核对左上角项目）`, true, { duration: 6000 });
      return false;
    }
    try {
      S.project = ctxProject;
      S.editing = null;
      S.records = {};
      S.tenantMonth = '';
      S.tenantDate = '';
      try { if (typeof T !== 'undefined') T = null; } catch (_) {}
      try { if (typeof L !== 'undefined') L = null; } catch (_) {}
      if (typeof saveState === 'function') saveState();
      if (typeof updateSidebarQr === 'function') updateSidebarQr();
      const sel = document.getElementById('projectSelect');
      if (sel) sel.value = ctxProject;
      return true;
    } catch (_) { return false; }
  }

  function anyModalVisible() {
    if (typeof document === 'undefined' || !document.getElementById) return false;
    const mm = document.getElementById('modalMask');
    return !!(mm && !mm.classList.contains('hidden'));
  }

  async function handleGotoTask(id) {
    const snap = findSnapById(id);
    if (!snap) return;
    const ctx = snap.context || {};
    const kind = snap.kind || '';
    // 统一离开保护：必须在改 S、render、openTenantEditor 或 closeModal 之前；即使已在目标页也执行。
    const leaveFn = (typeof window !== 'undefined' && typeof window.prepareRouteLeave === 'function')
      ? window.prepareRouteLeave
      : (typeof prepareRouteLeave === 'function' ? prepareRouteLeave : null);
    if (leaveFn && !(await leaveFn())) return;
    window.closeTaskCenterModal();

    const projOk = switchTaskProjectIfNeeded(ctx.project);
    const projMismatch = !projOk && ctx && ctx.project && typeof S !== 'undefined' && S.project !== ctx.project;

    try {
      if (kind === 'photo_link') {
        const failedItems = (snap.result && Array.isArray(snap.result.failed_items)) ? snap.result.failed_items : [];
        const wantPage = ctx.target_kind === 'tenant' ? 'tenant' : 'fire';
        if (typeof S === 'undefined') return;
        if (!projMismatch) {
          if (S.page !== wantPage) {
            if (anyModalVisible() && typeof closeModal === 'function') closeModal();
            if (typeof go === 'function') await go(wantPage, { skipLeaveCheck: true });
          }
          if (S.page !== wantPage) return;
          if (wantPage === 'tenant') {
            if (ctx.month && S.tenantMonth !== ctx.month) {
              S.tenantMonth = ctx.month;
              if (typeof saveState === 'function') saveState();
              if (typeof render === 'function') await render();
            }
            const idx = (typeof T !== 'undefined' && T && Array.isArray(T.rows)) ? T.rows.findIndex((r) => r.name === ctx.tenant) : -1;
            if (idx >= 0 && typeof openTenantEditor === 'function') {
              // 旧承租弹窗先同步替换（同一次同步执行内完成 close + open，不会闪屏，草稿已在离开保护里落盘）。
              if (anyModalVisible() && typeof closeModal === 'function') closeModal();
              openTenantEditor(idx);
            } else {
              toast('名册中暂未找到该承租单位，已回到承租月检页', true);
              return;
            }
          } else {
            if (ctx.month && (S.month !== ctx.month || !S.monthPicked)) {
              S.month = ctx.month;
              S.monthPicked = true;
              S.editing = null;
              if (typeof saveState === 'function') saveState();
              if (typeof render === 'function') await render();
            }
            if (ctx.building && S.page === 'fire') {
              if (anyModalVisible() && typeof closeModal === 'function') closeModal();
              S.editing = { building: ctx.building, draft: (S.records || {})[ctx.building] || null, isNew: !((S.records || {})[ctx.building]) };
              if (typeof render === 'function') await render();
            }
            if (!(S.editing && S.editing.building === ctx.building)) return;
          }
          if (typeof window._openDailyLinkAfterGoto === 'function') {
            window._openDailyLinkAfterGoto(ctx, failedItems);
          }
        } else {
          if (S.page !== wantPage && typeof go === 'function') await go(wantPage, { skipLeaveCheck: true });
        }
        return;
      }

      let page = 'fire';
      if (kind === 'upload' || kind === 'video_upload' || isVideoTask(snap)) {
        // 视频或每日来源照片统一回每日巡检页；旧视频快照缺 upload_kind 时由 isVideoTask 识别，不再误跳实测页。
        if (isVideoTask(snap) || ctx.upload_kind === 'daily') page = 'daily';
        else if (ctx.upload_kind === 'tenant') page = 'tenant';
        else page = 'fire';
      } else if (kind === 'backup' || kind === 'gc' || ctx.export_kind === 'backup') {
        page = 'data';
      } else {
        const ek = ctx.export_kind || '';
        if (ek.indexOf('tenant') === 0) page = 'tenant';
        else if (ek === 'ledger-xlsx') page = 'ledger';
      }
      if (typeof S === 'undefined') return;
      if (anyModalVisible() && typeof closeModal === 'function') closeModal();

      const dtOk = page === 'daily' && typeof ctx.date === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(ctx.date);
      if (!projMismatch) {
        if (page === 'daily' && dtOk && typeof setDailyDate === 'function') {
          setDailyDate(ctx.date);
        } else if (page === 'fire' && ctx.month) {
          S.month = ctx.month;
          S.monthPicked = true;
        } else if (page === 'tenant' && ctx.month) {
          S.tenantMonth = ctx.month;
        }
      }
      if (S.page !== page && typeof go === 'function') {
        await go(page, { skipLeaveCheck: true });
      } else if (S.page === page && page !== 'daily' && typeof render === 'function') {
        await render();
      }
      // 已在每日页时 go 会重建 D（用 S.dailyDate）；若 D 仍是旧日期则显式切日期刷新。
      if (page === 'daily' && !projMismatch && dtOk && S.page === 'daily'
          && typeof D !== 'undefined' && D && D.date !== ctx.date && typeof setDailyDateAndReload === 'function') {
        await setDailyDateAndReload(ctx.date);
      }
    } catch (_) {}
  }

  async function handleTcAction(act, btn) {
    const id = btn.getAttribute('data-id') || '';
    const bid = btn.getAttribute('data-batch') || '';
    if (act === 'close') { window.closeTaskCenterModal(); return; }
    if (act === 'back-list') { _tcModalMode = 'list'; _tcModalHtmlCache = ''; renderTaskCenterModal(); return; }
    if (act === 'open-detail') { window.openTaskDetailInCenter(id); return; }
    if (act === 'ack') {
      if (id === '__update__') {
        // 更新的错误提示：点「知道了」后清掉前端展示（后端 status.error 保留，但不再算未读）。
        if (TC.updateStatus) { TC.updateStatus.error = ''; if (/失败/.test(TC.updateStatus.phase || '')) TC.updateStatus.phase = '上次更新未完成（已知晓）'; }
        _tcModalMode = 'list'; renderAll(); return;
      }
      if (_tcDetailId === id) _tcModalMode = 'list';
      await TC.ackTasks([id]);
      return;
    }
    if (act === 'ack-all') {
      const ids = Array.from(TC.unacked.keys());
      await TC.ackTasks(ids);
      toast('已清除全部待处理提醒');
      return;
    }
    if (act === 'cancel') {
      btn.disabled = true;
      if (id === '__update__') {
        await tcApi('/api/update/cancel', {});
        toast('正在取消更新下载，已下载部分会保留…');
        return;
      }
      const r = await tcApi('/api/progress/cancel', { task: id });
      if (r && r.ok) toast('已发送停止请求，正在安全完成当前步骤后停下…');
      else toast((r && r.error) || '停止请求未送达，请再点一次', true);
      setTimeout(() => TC.refreshNow(), 250);
      return;
    }
    if (act === 'retry') {
      const snapForRetry = findSnapById(id);
      if (isVideoTask(snapForRetry)) {
        // 视频任务绝不走 /api/tasks/retry（后端那里按 photo-batch 处理）：改走视频批次接口。
        const vr = snapForRetry.result || {};
        const vbid = vr.batch_id || (snapForRetry.context || {}).batch_id || bid;
        if (vbid) {
          const vmode = (Number(vr.remaining_pending || 0) > 0 || vr.cancelled || snapForRetry.cancelled) ? 'pending' : 'failed';
          await retryBatchTask('upload-resume', btn, id, vbid, vmode);
          return;
        }
      }
      btn.disabled = true;
      btn.textContent = '正在重试…';
      const r = await tcApi('/api/tasks/retry', { task: id });
      if (r && r.ok && r.data && r.data.task) {
        await TC.ackTasks([id]); // 重试已接管，清掉旧失败红点；新任务若再失败会产生新提醒
        const newId = r.data.task;
        if (_tcModalMode === 'detail') _tcDetailId = newId;
        TC.trackTask(newId);
        toast('已重新发起，正在后台运行');
      } else if (r && r.running_task) {
        toast(r.error || '已有同类任务正在运行', true);
        window.openTaskDetailInCenter(r.running_task);
      } else {
        btn.disabled = false;
        btn.textContent = '重试';
        toast((r && r.error) || '重试未成功，请稍后再试', true);
      }
      return;
    }
    if (act === 'upload-retry-failed' || act === 'upload-resume' || act === 'batch-resume-raw') {
      await retryBatchTask(act, btn, id, bid);
      return;
    }
    if (act === 'batch-discard') {
      const dSnap = findSnapById(id);
      const isVid = isVideoTask(dSnap);
      const ok = await tcConfirm(
        isVid ? '确定丢弃这批还没传完的视频暂存吗？\n\n只会清理本机暂存区里未入库的视频临时分片，已经入库的视频和照片都不会受影响。' : '确定丢弃这批还没传的照片吗？\n\n只会清理本机暂存区里未传成功的临时副本，已经上传入库的照片和任何正式数据都不会受影响。',
        { title: isVid ? '丢弃未传视频' : '丢弃未传照片', okText: '丢弃未传部分', danger: true });
      if (!ok) return;
      const r = await tcApi(isVid ? '/api/video-batch/discard' : '/api/photo-batch/discard', { batch_id: bid });
      if (r && r.ok) {
        toast(isVid ? '已清理未传完的视频暂存，已入库的视频不受影响' : '已清理未传的暂存照片，已入库的照片不受影响');
        TC.loadUnfinishedBatches();
        TC.refreshNow();
      } else {
        toast((r && r.error) || '清理失败', true);
      }
      return;
    }
    if (act === 'open-path') {
      const p = btn.getAttribute('data-path') || '';
      const file = btn.getAttribute('data-file') || '';
      let r = p ? await tcApi('/api/file/reveal', { path: p }) : { ok: false };
      if (!r || !r.ok) {
        if (file) r = await tcApi('/api/outputs/reveal', { file });
      }
      if (!r || !r.ok) toast('打开文件夹失败：' + ((r && r.error) || '文件可能已被移动') + (p ? '\n路径：' + p : ''), true);
      return;
    }
    if (act === 'goto') {
      await handleGotoTask(id);
      return;
    }
    if (act === 'restart-now') {
      if (TC.active.size > 0) {
        const names = Array.from(TC.active.values()).slice(0, 5).map((t) => '· ' + t.label).join('\n');
        const ok = await tcConfirm(`现在重启会中断以下正在运行的后台任务：\n${names}\n\n建议等它们完成或先取消。确定仍要立即重启吗？`, { title: '立即重启程序', okText: '仍要立即重启', danger: true });
        if (!ok) return;
      }
      TC._autoRestartOnIdle = false;
      if (typeof window.performUpdateRestartNow === 'function') await window.performUpdateRestartNow(true);
      return;
    }
    if (act === 'postpone-restart') {
      TC._autoRestartOnIdle = false;
      await tcApi('/api/update/postpone-restart', {});
      toast('已暂停自动重启；新版本已就绪，你随时可以在这里点「立即重启生效」');
      renderTaskCenterModal();
      return;
    }
  }

  // 内部入口挂载到 TC：便于诊断与自动化测试直接驱动渲染与动作分支。
  TC.handleTcAction = handleTcAction;
  TC.buildListHtml = buildListHtml;
  TC.snapCardHtml = snapCardHtml;
  TC.ANCHOR_SPECS = ANCHOR_SPECS;
})();
