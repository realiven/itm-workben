/* 业务接入层：把导出/备份、批量照片上传、在线更新、缓存清理接到 TaskCenter。
   覆盖 app.js 同名全局函数（本文件在 app.js 之后同步加载，用户触发时全部走这里的新实现）。 */
(function () {
  'use strict';

  // ==================== 1. 导出 / 备份后台化 ====================
  // 注意：app.js 中 _exportDialog 是 let 声明的全局变量，在同一全局词法环境可直接读写。

  function exportBodyFor(exportKind, cfg, p) {
    const pr = p || {};
    switch (exportKind) {
      case 'fire-word':
        return { export_kind: exportKind, project: (typeof S !== 'undefined' && S.project) || '', month: pr.month || '', sections: pr.sections || null };
      case 'tenant-word':
        return { export_kind: exportKind, project: (typeof S !== 'undefined' && S.project) || '', month: pr.month || '', sort: (typeof S !== 'undefined' && S.tenantSort) || 'base' };
      case 'tenant-ledger-docx':
      case 'tenant-ledger-xlsx': {
        // 保留发起时上下文里的项目与月份（prepare 返回里或 cfg 上下文）：优先 p 中的值
        return {
          export_kind: exportKind,
          project: pr._project || (typeof T !== 'undefined' && T && T.project) || (typeof S !== 'undefined' && S.project) || '',
          month: pr._month || (pr.month || (typeof T !== 'undefined' && T && T.month) || ''),
          sort: (typeof S !== 'undefined' && S.tenantSort) || 'base',
        };
      }
      case 'photos': {
        const out = { export_kind: exportKind, project: (typeof S !== 'undefined' && S.project) || '', month: pr.month || '', kind: pr.kind || 'all', task: undefined };
        if (pr.daily_scope) out.daily_scope = pr.daily_scope;
        if (pr.date) out.date = pr.date;
        return out;
      }
      case 'videos': {
        const out = { export_kind: 'videos', project: (typeof S !== 'undefined' && S.project) || '', month: pr.month || '' };
        out.daily_scope = pr.daily_scope || 'day';
        if (pr.date) out.date = pr.date;
        return out;
      }
      case 'ledger-xlsx':
        return { export_kind: exportKind, project: (typeof S !== 'undefined' && S.project) || '', ids: Array.isArray(pr.ids) ? pr.ids : [] };
      case 'backup':
        return { export_kind: 'backup', dir: pr.dir || '', name: pr.name || '' };
      default:
        return { export_kind: exportKind };
    }
  }

  function isExportModalShowingTask() {
    const mm = document.getElementById('modalMask');
    return !!(mm && !mm.classList.contains('hidden') && document.getElementById('expBar'));
  }

  // 覆盖进度弹窗视图：允许点右上角 × 或「后台继续」随时收起，不中断后台导出。
  window.showExportProgress = function (cfg, pct, phase, details, sec) {
    showModal(`${exportHeadHtml(cfg, cfg.icon, cfg.progressTitle)}
      <div class="export-progress">
        <div class="progress-phase" id="expPhase">${esc(phase || '准备中…')}</div>
        <div class="progress-track"><i id="expBar" style="width:${pct || 1}%"></i></div>
        <div class="progress-pct" id="expPct">${pct || 1}%</div>
        <div class="progress-detail" id="expDetail">${(details || []).slice(-20).map((d) => `<div>${esc(d)}</div>`).join('')}</div>
        <div class="muted" id="expElapsed">已用时 ${sec || 0} 秒 · 可关闭此窗口去忙别的，进度不会停</div>
        <div class="toolbar" style="margin-top:10px">
          <button class="btn sm" id="expBgContinue" type="button">后台继续，去其他页面</button>
          <span class="spacer"></span>
          <button class="btn sm danger" id="expStop" type="button">停止生成</button>
        </div>
      </div>`, { progress: true, noClose: false });
    const bg = document.getElementById('expBgContinue');
    if (bg) bg.onclick = () => {
      // 收起窗口：任务在后台继续跑，左侧任务条与原位胶囊照常显示进度。
      closeModal();
      toast('已转到后台继续导出，进度看左侧底部任务条；点原页面「导出」按钮可重新打开进度', false, { duration: 4200 });
    };
    const stop = document.getElementById('expStop');
    if (stop) stop.onclick = async () => {
      if (stop.disabled) return;
      stop.disabled = true;
      stop.textContent = '正在停止…';
      if (_exportDialog) _exportDialog.stopping = true;
      const ph = document.getElementById('expPhase');
      if (ph) ph.textContent = '正在停止…';
      const taskId = _exportDialog && _exportDialog.task;
      if (!taskId) return;
      const results = await Promise.all([
        api('/api/export/cancel', { task: taskId }),
        api('/api/progress/cancel', { task: taskId }),
      ]);
      const anyOk = results.some((x) => x && x.ok);
      if (!anyOk && _exportDialog && _exportDialog.busy) {
        _exportDialog.stopping = false;
        stop.disabled = false;
        stop.textContent = '停止生成';
        if (ph) ph.textContent = '停止请求未成功，可重试';
        toast((results[0] && results[0].error) || '停止失败，请重试', true);
      }
    };
  };

  function attachExportTaskToDialog(cfg, taskId) {
    _exportDialog = { busy: true, stopping: false, task: taskId, cfg };
    showExportProgress(cfg, 1, '正在连接后台进度…', [], 0);
    window.TaskCenter.trackTask(taskId);
  }

  // 覆盖 runExportDialog：只负责发起后台任务，进度与收尾由 TaskCenter 驱动。
  window.runExportDialog = async function (cfg, prepared) {
    if (!cfg || !cfg.exportKind) {
      toast('该导出未配置后台任务类型', true);
      return false;
    }
    const overrideKind = prepared && prepared._exportKindOverride ? String(prepared._exportKindOverride) : '';
    const effectiveKind = overrideKind || cfg.exportKind;
    const body = exportBodyFor(effectiveKind, cfg, prepared);
    const r = await api('/api/tasks/export', body);
    if (!r || !r.ok || !r.data || !r.data.task) {
      // 并发兜底：若后端提示已有导出在跑，自动切去正在跑的那个任务的进度，不让用户干瞪眼。
      if (r && r.running_task) {
        toast('已有一个导出/备份正在运行，为你打开它的实时进度');
        attachExportTaskToDialog({ icon: '⏳', title: '正在进行的导出/备份', kind: 'docx' }, r.running_task);
        return true;
      }
      toast((r && r.error) || '未能发起导出', true);
      return false;
    }
    const cfgUse = overrideKind === 'videos' ? Object.assign({}, cfg, { title: '导出每日巡检视频包', icon: '🎬' }) : cfg;
    attachExportTaskToDialog(cfgUse, r.data.task);
    return true;
  };

  // 包装 openExportDialog：同类型已有任务在跑时直接打开它的进度，不重复弹选项/重复发起。
  (function wrapOpenExportDialog() {
    if (typeof openExportDialog !== 'function' || openExportDialog._tcWrapped) return;
    const origOpen = openExportDialog;
    const wrapped = function (cfg) {
      if (cfg && cfg.exportKind && window.TaskCenter) {
        const TC = window.TaskCenter;
        for (const t of TC.active.values()) {
          if (t.kind === cfg.exportKind || (t.kind === 'export' && (t.context || {}).export_kind === cfg.exportKind) || (t.kind === 'backup' && cfg.exportKind === 'backup')) {
            if (t.kind === cfg.exportKind || (t.context || {}).export_kind === cfg.exportKind) {
              attachExportTaskToDialog(cfg, t.task);
              return;
            }
          }
        }
      }
      return origOpen(cfg);
    };
    wrapped._tcWrapped = true;
    window.openExportDialog = wrapped;
  })();

  // 包装各导出/导出台账入口函数：按 exportKind 独立保存上下文（不同弹窗之间不互相覆盖月份与项目）。
  window._expCtxMap = {};
  (function wrapExportEntryContext() {
    if (typeof window.openTenantWordExport === 'function' && !window.openTenantWordExport._tcWrapped) {
      const orig = window.openTenantWordExport;
      window.openTenantWordExport = async function (project, month, months) {
        window._expCtxMap['tenant-word'] = { project, month };
        return orig(project, month, months);
      };
      window.openTenantWordExport._tcWrapped = true;
    }
    if (typeof window.openTenantLedgerDialog === 'function' && !window.openTenantLedgerDialog._tcWrapped) {
      const orig2 = window.openTenantLedgerDialog;
      window.openTenantLedgerDialog = async function (kind, project, month) {
        const ek = kind === 'xlsx' ? 'tenant-ledger-xlsx' : 'tenant-ledger-docx';
        window._expCtxMap[ek] = { project, month };
        return orig2(kind, project, month);
      };
      window.openTenantLedgerDialog._tcWrapped = true;
    }
  })();

  // 在 exportBodyFor 里补上对应类型的上下文（确保切走再切回或弹窗重开时项目与月份不串）。
  const origExportBodyFor = exportBodyFor;
  exportBodyFor = function (exportKind, cfg, p) {
    const merged = Object.assign({}, p || {});
    const ctx = (window._expCtxMap || {})[exportKind];
    if (ctx) {
      if (!merged._project) merged._project = ctx.project;
      if (exportKind === 'tenant-word') {
        if (!merged.month) merged.month = ctx.month;
      } else {
        if (!merged._month) merged._month = ctx.month;
      }
    }
    return origExportBodyFor(exportKind, cfg, merged);
  };

  // TaskCenter tick：若导出进度弹窗正开着，实时把进度刷上去。
  window.TaskCenter.onTick(function () {
    const TC = window.TaskCenter;
    if (!_exportDialog || !_exportDialog.busy || !_exportDialog.task) return;
    if (!isExportModalShowingTask()) return;
    const t = TC.active.get(_exportDialog.task);
    if (t) {
      updateExportProgress(
        typeof t.percent === 'number' ? t.percent : 1,
        _exportDialog.stopping ? '正在停止…' : (t.phase || '正在导出…'),
        Array.isArray(t.details) ? t.details : [],
        t.elapsed_secs || 0,
      );
    }
  });

  // 导出/备份/缓存清理刚跑完：弹窗开着就更新弹窗结果；关着就发轻量 toast（失败统一走右下角聚合常驻提醒）。
  window.TaskCenter.onSettled(function (t) {
    const TC = window.TaskCenter;
    const lvl = TC.levelOf(t);
    const r = t.result || {};

    if (t.kind === 'export' || t.kind === 'backup') {
      if (_exportDialog && _exportDialog.task === t.task) {
        _exportDialog.busy = false;
        _exportDialog.stopping = false;
        if (isExportModalShowingTask()) {
          const cfg = _exportDialog.cfg || { icon: '📄', title: t.label, resultTitle: '处理完成', kind: t.kind === 'backup' ? 'download' : 'docx' };
          const sec = Number(t.elapsed_secs || 1);
          if (lvl === 'ok') showExportResult(cfg, r, sec);
          else if (t.cancelled || lvl === 'cancelled') showExportCancelled(cfg, sec);
          else showExportError(cfg, t.error || '操作失败', sec);
        } else if (lvl === 'ok') {
          toast(`✓ ${t.phase || '导出完成'}${r.filename ? '（' + r.filename + '）' : ''}`, false, {
            duration: 9000,
            actionLabel: '打开位置',
            action: async () => {
              let rr = r.path ? await api('/api/file/reveal', { path: r.path }) : { ok: false };
              if (!rr || !rr.ok) rr = r.filename ? await api('/api/outputs/reveal', { file: r.filename }) : { ok: false };
              if (!rr || !rr.ok) toast('打开位置失败，请到 outputs 或备份目录查看', true);
            },
          });
        }
      }
      return;
    }

    if (t.kind === 'gc') {
      // 缓存清理完成：不锁界面，只给轻提示（失败由聚合提醒负责）。
      if (lvl === 'ok') {
        const removed = Number(r.removedFiles || 0);
        const freed = Number(r.freedBytes || 0);
        toast(removed > 0 ? `✓ 已清理 ${removed} 个未引用缓存文件，释放 ${(freed / 1048576).toFixed(1)} MB` : '没有需要清理的缓存，照片存储已经很干净', false, { duration: 5000 });
      }
      if (t.cancelled || lvl === 'cancelled') {
        // 已停止：温和提示一次
        toast('已停止照片缓存清理', false, { duration: 3600 });
        api('/api/tasks/ack', { task: t.task });
      }
    }
  });

  // 覆盖缓存清理点击（在数据页 renderDataPage 后由我们的 init 钩子重新绑定一次，见文件末尾 DOM 监听）。
  async function onCleanCacheClick(btn) {
    const TC = window.TaskCenter;
    const running = TC.isTaskActiveKind('gc');
    if (running) {
      window.openTaskDetailInCenter(running.task);
      return;
    }
    const ok = await askConfirm('将扫描现有照片索引，清理超过 24 小时未被引用的缓存字节。正常照片、台账和报告数据都不受影响。开始清理？', { title: '清理照片缓存', okText: '开始清理' });
    if (!ok) return;
    const r = await api('/api/blobs/gc', {});
    if (r && r.ok && r.data && r.data.task) {
      TC.trackTask(r.data.task);
      toast('已开始后台清理照片缓存，进度看左侧底部任务条（可随时去其他页面）', false, { duration: 4500 });
    } else {
      toast((r && r.error) || '启动清理失败', true);
    }
  }
  window._tcCleanCacheClick = onCleanCacheClick;

  // ==================== 2. 批量照片后台上传 ====================
  function uploadKindFromEndpoint(endpoint) {
    const ep = String(endpoint || '');
    if (ep.indexOf('tenant') >= 0) return 'tenant';
    if (ep.indexOf('daily') >= 0) return 'daily';
    return 'fire';
  }

  function xhrPostBinary(path, fileOrBlob, onByteProgress) {
    return new Promise((resolve) => {
      const xhr = new XMLHttpRequest();
      xhr.open('POST', path, true);
      xhr.setRequestHeader('Content-Type', 'application/octet-stream');
      try { xhr.setRequestHeader('X-Session', sessionToken()); } catch (_) {}
      xhr.timeout = 120000;
      if (xhr.upload) {
        xhr.upload.onprogress = (e) => {
          if (e.lengthComputable && typeof onByteProgress === 'function') onByteProgress(e.loaded, e.total);
        };
      }
      xhr.onload = () => {
        let j = null;
        try { j = JSON.parse(xhr.responseText || '{}'); } catch (_) {}
        if (xhr.status >= 200 && xhr.status < 300 && j) resolve(j);
        else resolve({ ok: false, error: (j && j.error) || ('上传暂存失败（HTTP ' + xhr.status + '）') });
      };
      xhr.onerror = () => resolve({ ok: false, error: '本机连接中断，暂存未完成' });
      xhr.ontimeout = () => resolve({ ok: false, error: '暂存超时（文件过大或磁盘较慢）' });
      try { xhr.send(fileOrBlob); } catch (e) { resolve({ ok: false, error: String((e && e.message) || e) }); }
    });
  }

  function emptyUploadResult(errText) {
    return {
      saved: 0, names: [], photos: [], saved_items: [], duplicates: 0, duplicate_names: [],
      failed: errText ? [String(errText)] : [], failed_items: [], remaining_pending: 0,
      cancelled: false, skippedUnsupported: 0, error: errText || undefined,
    };
  }

  // 覆盖原全屏锁的 uploadPhotosWithProgress：先暂存到本机（真实字节进度），再由后端线程逐张入库。
  // 保持原参数与返回字段契约不变，原页面 afterXxxChanged 回调在结束时照旧执行收尾/撤销。
  function isVideoUploadItem(name, mime) {
    return /\.(mp4|mov)$/i.test(String(name || '')) || /^video\/(mp4|quicktime)$/i.test(String(mime || ''));
  }

  function wrapVideoOnlyResult(vOut) {
    const a = vOut || {};
    return Object.assign(emptyUploadResult(''), a, {
      saved: 0, saved_items: [], names: [], photos: [],
      videoSaved: Number(a.saved) || 0,
      videoSavedItems: Array.isArray(a.saved_items) ? a.saved_items : [],
    });
  }

  function mergeVideoAndPhotoResults(vOut, pOut) {
    const a = vOut || {};
    const b = pOut || {};
    const failed = [].concat(a.failed || [], b.failed || []);
    const photoNames = [].concat(b.names || b.photos || []);
    return Object.assign(emptyUploadResult(''), b, {
      saved: Number(b.saved) || 0,
      saved_items: Array.isArray(b.saved_items) ? b.saved_items : [],
      names: photoNames,
      photos: photoNames,
      videoSaved: Number(a.saved) || 0,
      videoSavedItems: Array.isArray(a.saved_items) ? a.saved_items : [],
      duplicates: (Number(a.duplicates) || 0) + (Number(b.duplicates) || 0),
      failed,
      failed_count_total: failed.length,
      skippedUnsupported: (Number(a.skippedUnsupported) || 0) + (Number(b.skippedUnsupported) || 0),
      cancelled: !!(a.cancelled || b.cancelled),
    });
  }

  // 每日巡检视频分片上传：8 MB 切片流式暂存到后端磁盘，再交后台任务中心流式去重入库。
  async function runDailyVideoUploadFlow(videoFiles, project, date) {
    if (!videoFiles.length) return emptyUploadResult('');
    const out = emptyUploadResult('');
    const bres = await api('/api/daily/video/begin', {
      project,
      date,
      files: videoFiles.map((f) => ({ name: f.name || 'video.mp4', size: Number(f.size) || 0 })),
    });
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      out.failed = [(bres && bres.error) || '创建视频上传批次失败'];
      out.error = out.failed[0];
      toast(out.failed[0], true);
      return out;
    }
    const batchId = bres.data.batch_id;
    const chunkBytes = Number(bres.data.chunk_bytes) || (8 * 1024 * 1024);
    const toastKey = 'daily-video-upload-' + batchId;
    let anyTransferred = false;

    for (let i = 0; i < videoFiles.length; i++) {
      const seq = i + 1;
      const f = videoFiles[i];
      const fsize = Number(f.size) || 0;
      if (fsize <= 0) {
        out.failed.push(`${f.name}：文件为空`);
        continue;
      }
      let off = 0;
      let retriesAtOffset = 0;
      let fileOk = true;
      while (off < fsize) {
        const end = Math.min(off + chunkBytes, fsize);
        const blob = f.slice(off, end);
        const pct = Math.min(99, Math.round((off / fsize) * 100));
        toast(`正在上传视频 ${seq}/${videoFiles.length}「${f.name}」 ${pct}%（已传 ${formatVideoBytes(off)} / ${formatVideoBytes(fsize)}）`, false, { key: toastKey, duration: 60000 });
        const r = await xhrPostBinary(`/api/daily/video/chunk?batch=${encodeURIComponent(batchId)}&seq=${seq}&offset=${off}`, blob, null);
        if (r && r.ok && r.data && typeof r.data.received === 'number') {
          off = Number(r.data.received);
          retriesAtOffset = 0;
          anyTransferred = true;
          continue;
        }
        // 失败：先查后端已落盘字节数（断点恢复），偏移有推进则继续；否则同偏移最多重试 3 次
        retriesAtOffset += 1;
        if (retriesAtOffset > 3) {
          fileOk = false;
          out.failed.push(`${f.name}：${(r && r.error) || '视频分片上传中断'}（已传部分安全保存在暂存区，可重新选择续传）`);
          toast(`${f.name} 上传中断：${(r && r.error) || '连接失败'}`, true, { key: toastKey, duration: 6000 });
          break;
        }
        await new Promise((res) => setTimeout(res, 400 * retriesAtOffset));
        const st = await api('/api/daily/video/status', { batch_id: batchId });
        if (st && st.ok && st.data && Array.isArray(st.data.items)) {
          const it = st.data.items.find((x) => Number(x.seq) === seq);
          if (it && Number(it.received) >= off) { off = Number(it.received); retriesAtOffset = 0; }
        }
      }
      if (fileOk) {
        toast(`视频 ${seq}/${videoFiles.length}「${f.name}」分片已传完`, false, { key: toastKey, duration: 30000 });
      } else {
        // 当前文件分片失败后先停住后续文件，避免连锁失败；已传文件仍可调 start 入库存下
        break;
      }
    }

    toast('视频分片已传完，正在按内容去重并入库到每日巡检本页…', false, { key: toastKey, duration: 30000 });
    const sres = await api('/api/daily/video/start', { batch_id: batchId });
    if (!sres || !sres.ok || !sres.data || !sres.data.task) {
      const msg = (sres && sres.error) || '启动视频入库失败';
      out.failed = out.failed.concat([msg]);
      toast(msg, true, { key: toastKey, duration: 6000 });
      return out;
    }
    const taskId = sres.data.task;
    toast('视频已转入后台去重入库，切页不会中断，进度看左侧任务条', false, { duration: 3600 });
    const finalResult = await new Promise((resolve) => {
      const unsub = window.TaskCenter.onSettled((snap) => {
        if (snap.task !== taskId) return;
        unsub();
        resolve(snap.result || {});
      });
      window.TaskCenter.trackTask(taskId);
    });
    const merged = Object.assign(out, finalResult || {});
    if (Array.isArray(finalResult && finalResult.failed)) merged.failed = finalResult.failed;
    return merged;
  }

  async function uploadPhotosWithProgressImpl(prefix, items, endpoint, buildBody, opts) {
    const kindForSplit = uploadKindFromEndpoint(endpoint);
    if (kindForSplit === 'daily') {
      const vids = [];
      const others = [];
      for (const item of Array.from(items || [])) {
        if (!item) continue;
        const f = item.file || item;
        const nm = item.name || (f && f.name) || '';
        const mt = (f && f.type) || '';
        if (isVideoUploadItem(nm, mt)) vids.push(f);
        else others.push(item);
      }
      if (vids.length) {
        const fb = (typeof buildBody === 'function' ? buildBody({}) : {}) || {};
        const proj = fb.project || (typeof S !== 'undefined' ? S.project : '') || '';
        const dt = fb.date || (typeof D !== 'undefined' && D ? D.date : '') || '';
        const vOut = await runDailyVideoUploadFlow(vids, proj, dt);
        if (!others.length) {
          if (opts && opts.onBatchCleanup) { try { await opts.onBatchCleanup(); } catch (_) {} }
          return wrapVideoOnlyResult(vOut);
        }
        const pOut = await uploadPhotosWithProgressImpl(prefix, others, endpoint, buildBody, opts);
        return mergeVideoAndPhotoResults(vOut, pOut);
      }
    }
    const o = opts || {};
    const actionLabel = o.actionLabel || '上传';
    const TC = window.TaskCenter;
    const kind = uploadKindFromEndpoint(endpoint);

    const tasks = [];
    let skippedUnsupported = Number(o.nonImageSkip) || 0;
    for (const item of Array.from(items || [])) {
      if (!item) continue;
      const sb = item.stagedBatch || item.staged_batch;
      const si = item.stagedId || item.staged_id;
      if (sb && si) {
        tasks.push({ kind: 'staged', label: item.name || '剪贴板照片', batch: sb, id: si });
      } else if (typeof isImageFile === 'function' && isImageFile(item)) {
        tasks.push({ kind: 'file', label: item.name || 'photo.jpg', file: item.file || item });
      } else if (item.name && typeof isImageFile === 'function' && isImageFile({ name: item.name })) {
        tasks.push({ kind: 'file', label: item.name, file: item.file || item });
      } else {
        skippedUnsupported += 1;
      }
    }

    if (!tasks.length) {
      if (o.onBatchCleanup) { try { await o.onBatchCleanup(); } catch (_) {} }
      toast('没有可上传的图片文件（支持 JPG、PNG、BMP）', true);
      return Object.assign(emptyUploadResult('没有可上传的图片文件'), { skippedUnsupported });
    }

    const prepKey = 'prep-upload-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 6);
    const fixedBody = (typeof buildBody === 'function' ? buildBody({}) : {}) || {};
    const beginSpec = {
      kind,
      prefix: String(prefix || '上传照片'),
      month: fixedBody.month || '',
      date: fixedBody.date || '',
      building: fixedBody.building || '',
      tenant: fixedBody.tenant || '',
      project: fixedBody.project || (typeof S !== 'undefined' ? S.project : '') || '',
      extra_failed: Array.isArray(o.extraFailed) ? o.extraFailed : [],
      non_image_skip: skippedUnsupported,
    };
    TC.setLocalPrep(prepKey, { label: prefix, phase: '正在把照片暂存到本机…', pctText: '0%', percent: 0 });

    const bres = await api('/api/photo-batch/begin', beginSpec);
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      TC.clearLocalPrep(prepKey);
      if (o.onBatchCleanup) { try { await o.onBatchCleanup(); } catch (_) {} }
      toast((bres && bres.error) || '无法创建照片暂存批次', true);
      return emptyUploadResult((bres && bres.error) || '无法创建照片暂存批次');
    }
    const batchId = bres.data.batch_id;

    // 逐项暂存字节：期间用户点其他页面完全不锁、不中断；左侧汇总条显示准备进度。
    let stagedOk = 0;
    const prepFailed = [];
    for (let i = 0; i < tasks.length; i++) {
      const t = tasks[i];
      TC.setLocalPrep(prepKey, {
        label: prefix,
        phase: `正在暂存第 ${i + 1}/${tasks.length} 张：${t.label}`,
        pctText: `${Math.round((i / tasks.length) * 100)}%`,
        percent: Math.round((i / tasks.length) * 100),
      });
      if (t.kind === 'staged') {
        const r = await api('/api/photo-batch/add-staged', {
          batch_id: batchId, staged_batch: t.batch, staged_id: t.id, name: t.label,
        });
        if (r && r.ok) stagedOk += 1;
        else prepFailed.push(`${t.label}：${(r && r.error) || '暂存失败'}`);
      } else {
        const q = '?batch=' + encodeURIComponent(batchId) + '&name=' + encodeURIComponent(t.label || 'photo.jpg');
        const r = await xhrPostBinary('/api/photo-batch/add' + q, t.file, null);
        if (r && r.ok) stagedOk += 1;
        else prepFailed.push(`${t.label}：${(r && r.error) || '暂存失败'}`);
      }
    }

    if (o.onBatchCleanup) { try { await o.onBatchCleanup(); } catch (_) {} }
    TC.clearLocalPrep(prepKey);

    if (stagedOk === 0) {
      toast('照片未能暂存到本机，未开始上传（请检查磁盘空间）', true);
      return Object.assign(emptyUploadResult('照片未能暂存到本机'), { failed: prepFailed.length ? prepFailed : ['照片未能暂存到本机'], skippedUnsupported });
    }

    const sres = await api('/api/photo-batch/start', { batch_id: batchId });
    if (!sres || !sres.ok || !sres.data || !sres.data.task) {
      // 若因已有上传任务在跑而未启动：本批已安全暂存在磁盘上，刷新页面也不会丢，可稍后一键继续。
      TC.loadUnfinishedBatches();
      const msg = (sres && sres.error) || '未能启动照片入库任务';
      toast(`${msg}。这批 ${stagedOk} 张照片已暂存好，稍后在左侧任务条点「继续」即可接着传`, true, { sticky: true, level: 'warn', key: 'batch-held-' + batchId, actions: [{ label: '查看任务中心', primary: true, onClick: () => window.openTaskCenterModal() }] });
      return Object.assign(emptyUploadResult(msg), { remaining_pending: stagedOk, skippedUnsupported });
    }

    const taskId = sres.data.task;
    // 首次轻提示一次「已转后台」帮助用户发现左侧新位置（随后任务条与原位胶囊持续可见，不刷屏）。
    toast('照片已开始后台入库，进度看左侧底部任务条；你可以切换到其他页面继续操作', false, { duration: 4200 });

    // 等后端批次任务恰好一次收尾：合并暂存阶段失败项后 resolve 给原调用方做照片墙刷新/撤销。
    const finalResult = await new Promise((resolve) => {
      const unsub = TC.onSettled((snap) => {
        if (snap.task !== taskId) return;
        unsub();
        resolve(snap.result || {});
      });
      TC.trackTask(taskId);
    });

    const out = Object.assign(emptyUploadResult(''), finalResult);
    // 把暂存阶段失败的照片合并进失败清单展示（这些没有暂存文件，重试批次不会带上它们，需在页面重选这几张）。
    if (prepFailed.length) {
      out.failed = (Array.isArray(out.failed) ? out.failed : []).concat(prepFailed);
      out.failed_count_total = out.failed.length;
    }
    if (typeof out.skippedUnsupported !== 'number' || out.skippedUnsupported === 0) out.skippedUnsupported = skippedUnsupported;
    out.batch_id = batchId;
    if (prepFailed.length) {
      // 暂存期失败属于「重试按钮覆盖不到」的部分，用常驻提示明确告知哪几张需要重选。
      toast(`有 ${prepFailed.length} 张照片在准备阶段未写入本机（${prepFailed[0].split('：')[0]} 等），请重新选择这几张上传`, true, {
        sticky: true, level: 'warn', key: 'prep-fail-' + batchId,
        actions: [{ label: '知道了', primary: true }],
      });
    }
    return out;
  };

  // 剪贴板混合粘贴中的视频（源文件已在本地磁盘，凭后端签发的 token 流式直接入库，不拷双份暂存）。
  window.uploadDailyClipVideos = async function (videoItems, project, date) {
    const out = emptyUploadResult('');
    if (!Array.isArray(videoItems) || !videoItems.length) return out;
    const bres = await api('/api/daily/video/begin', {
      project,
      date,
      files: videoItems.map((v) => ({ name: v.name || 'video.mp4', size: Number(v.size) || 0, src_token: v.srcToken || '' })),
    });
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      out.failed = [(bres && bres.error) || '创建剪贴板视频入库批次失败'];
      out.error = out.failed[0];
      return out;
    }
    const batchId = bres.data.batch_id;
    toast(`正在识别剪贴板里的 ${videoItems.length} 个视频，按内容去重入库到每日巡检本页…`, false, { duration: 8000 });
    const sres = await api('/api/daily/video/start', { batch_id: batchId });
    if (!sres || !sres.ok || !sres.data || !sres.data.task) {
      const msg = (sres && sres.error) || '启动剪贴板视频入库失败';
      out.failed = out.failed.concat([msg]);
      toast(msg, true);
      return out;
    }
    const taskId = sres.data.task;
    const finalResult = await new Promise((resolve) => {
      const unsub = window.TaskCenter.onSettled((snap) => {
        if (snap.task !== taskId) return;
        unsub();
        resolve(snap.result || {});
      });
      window.TaskCenter.trackTask(taskId);
    });
    return Object.assign(out, finalResult || {});
  };

  window.uploadPhotosWithProgress = uploadPhotosWithProgressImpl;

  // ==================== 3. 在线更新非阻塞化（切页照跑、不锁全屏、重启保护） ====================
  let _updateBarDismissed = false;
  window._itmUpdateRestarting = false;

  function isUpdBarFlow() {
    const bar = document.getElementById('updateBar');
    return !!(bar && bar._inUpdateFlow);
  }

  function renderUpdateBar() {
    const bar = document.getElementById('updateBar');
    if (!bar) return;
    const TC = window.TaskCenter;
    const st = TC.updateStatus;
    const inRestart = !!window._itmUpdateRestarting;

    if (!st || (!st.running && !st.error && !st.ready_to_restart && !inRestart)) {
      if (bar._inUpdateFlow) {
        bar.classList.add('hidden');
        bar._inUpdateFlow = false;
        if (typeof layoutOverlays === 'function') layoutOverlays();
      }
      return;
    }

    // 用户在下载/就绪阶段点 × 收起角条：后台照跑（版本行与左侧任务条仍在实时显示），尊重收起意愿。
    if (_updateBarDismissed && !inRestart && !st.error) {
      bar.classList.add('hidden');
      bar._inUpdateFlow = true;
      if (typeof layoutOverlays === 'function') layoutOverlays();
      return;
    }

    bar._inUpdateFlow = true;
    bar.classList.remove('hidden');
    if (window._itmUpdateRestarting) {
      bar.innerHTML = `<div class="update-bar-row"><span class="update-bar-text">⏳ ${esc(st && st.phase ? st.phase : '正在重启并替换程序…')}</span><span class="spacer"></span></div>
        <div class="progress-track" style="margin-top:6px;height:5px"><i style="width:${(st && st.percent) || 98}%"></i></div>`;
    } else if (st.error) {
      bar.innerHTML = `<div class="update-bar-msg">⚠️ ${esc(st.error)}</div>
        <div class="update-bar-btns"><button class="btn sm primary" type="button" id="upRetryNow">重试更新</button><span class="spacer"></span><button class="btn sm" type="button" id="upCloseErr">知道了</button></div>`;
      const r = document.getElementById('upRetryNow');
      if (r) r.onclick = () => window.doUpdate();
      const c = document.getElementById('upCloseErr');
      if (c) c.onclick = () => {
        TC.updateStatus = Object.assign({}, st, { error: '' });
        bar.classList.add('hidden'); bar._inUpdateFlow = false;
        if (typeof layoutOverlays === 'function') layoutOverlays();
        TC.renderAll();
      };
    } else if (st.ready_to_restart) {
      const others = TC.active.size;
      bar.innerHTML = `<div class="update-bar-row"><span class="update-bar-text">✅ 新版本 v${esc(st.latest || '')} 已就绪${others ? '，等其他任务收尾后重启' : '，即将重启生效'}</span><span class="spacer"></span>
        <button class="btn sm primary" type="button" id="upGoRestart">立即重启</button><button class="toast-close" type="button" id="upHideReady" title="收起提示">×</button></div>`;
      const gr = document.getElementById('upGoRestart');
      if (gr) gr.onclick = () => window.performUpdateRestartNow(true);
      const hr = document.getElementById('upHideReady');
      if (hr) hr.onclick = () => { _updateBarDismissed = true; bar.classList.add('hidden'); if (typeof layoutOverlays === 'function') layoutOverlays(); };
    } else {
      const pct = Math.max(0, Math.min(100, Math.round(Number(st.percent) || 0)));
      bar.innerHTML = `<div class="update-bar-row">
          <span class="update-bar-text">⬇️ 正在后台更新 · ${pct}%</span><span class="spacer"></span>
          <button class="btn sm" type="button" id="upViewDetail">明细</button>
          <button class="toast-close" type="button" id="upDismiss" title="收起进度条（后台继续下载，不中断）">×</button>
        </div>
        <div class="progress-track" style="margin-top:6px;height:5px"><i style="width:${pct}%"></i></div>
        <div class="muted" style="font-size:11.5px;margin-top:4px">${esc(st.phase || '正在下载更新…')}（可正常切换页面使用）</div>`;
      const vd = document.getElementById('upViewDetail');
      if (vd) vd.onclick = () => { if (typeof window.openUpdateDetailModal === 'function') window.openUpdateDetailModal(); };
      const dis = document.getElementById('upDismiss');
      if (dis) dis.onclick = () => { _updateBarDismissed = true; bar.classList.add('hidden'); if (typeof layoutOverlays === 'function') layoutOverlays(); };
    }
    if (typeof layoutOverlays === 'function') layoutOverlays();
  }

  // 等待新版本进程起来：更新重启期间屏蔽「工作台已关闭」误报，起来后自动刷新页面。
  async function watchNewVersionUp(latest, expectedPidOld) {
    if (window._itmUpdateRestarting) return; // 防止多个流程重复进入
    window._itmUpdateRestarting = true;
    _updateBarDismissed = false;
    const TC = window.TaskCenter;
    TC.updateStatus = Object.assign({}, TC.updateStatus || {}, { running: false, phase: '正在重启并等待新版本启动…', percent: 98, error: '' });
    renderUpdateBar();
    TC.renderAll();
    const start = Date.now();
    const timer = setInterval(async () => {
      const sec = Math.round((Date.now() - start) / 1000);
      const bar = document.getElementById('updateBar');
      if (bar && !bar.classList.contains('hidden')) {
        const t = bar.querySelector('.update-bar-text');
        if (t) t.textContent = `⏳ 程序正在自动重启（已等 ${sec} 秒）…`;
      }
      if (Date.now() - start > 180000) {
        clearInterval(timer);
        window._itmUpdateRestarting = false;
        TC.updateStatus = { running: false, phase: '重启等待超时', percent: 100, error: '程序已更新但未能自动重连，请手动重新打开工作台', details: [] };
        renderUpdateBar();
        toast('更新未完成自动重连，请重新打开工作台（程序文件已替换）', true);
        return;
      }
      try {
        const vr = await fetch('/api/version', { cache: 'no-store', headers: { 'X-Session': sessionToken() } });
        if (vr.ok) {
          const vj = await vr.json();
          const now = vj && vj.data && vj.data.current;
          if (now && (!latest || now === latest)) {
            clearInterval(timer);
            try { sessionStorage.setItem('itm_just_updated', now); } catch (_) {}
            location.reload();
          }
        }
      } catch (_) { /* 旧进程退出期间连不上属正常，继续等 */ }
    }, 1500);
  }
  window.watchNewVersionUp = watchNewVersionUp;

  window.performUpdateRestartNow = async function (force) {
    const TC = window.TaskCenter;
    if (window._itmUpdateRestarting) return;
    if (!force && TC.active.size > 0) {
      // 非强制自动重启：还有其他任务在跑时继续等，不中断它们。
      TC.ensurePolling();
      return;
    }
    const latest = (TC.updateStatus && TC.updateStatus.latest) || '';
    try {
      const r = await api('/api/update/restart-now', {});
      if (r && r.ok) {
        watchNewVersionUp(latest);
      } else {
        toast((r && r.error) || '重启程序失败，请手动关闭后重新打开工作台', true);
      }
    } catch (e) {
      // 进程已开始退出导致请求中断：同样进入等待新进程逻辑。
      watchNewVersionUp(latest);
    }
  };

  // 覆盖全屏锁的 doUpdate：下载进度放到更新条原位、左侧版本号原位与任务汇总条，全程可切页操作。
  window.doUpdate = async function () {
    const TC = window.TaskCenter;
    if (TC.updateStatus && TC.updateStatus.running) {
      _updateBarDismissed = false;
      renderUpdateBar();
      toast('更新已经在后台下载中，切到其他页面也不会中断');
      return;
    }
    _updateBarDismissed = false;
    TC._autoRestartOnIdle = true;
    TC.updateStatus = { running: true, phase: '正在准备更新…', percent: 2, details: ['开始准备在线更新'], error: '' };
    renderUpdateBar();
    TC.renderAll();
    TC.ensurePolling();

    // 暂停自动同步并等当前一轮安全收尾（复用原函数，op 传 null 不弹窗）。
    try {
      if (typeof pauseSyncForUpdate === 'function') {
        TC.updateStatus.phase = '正在暂停自动同步并等当前一轮收尾…';
        TC.renderAll();
        await pauseSyncForUpdate(null);
      }
    } catch (_) {}

    TC.updateStatus.phase = '正在下载并校验新版本…';
    renderUpdateBar();
    TC.renderAll();

    let j = null;
    try {
      const r = await fetch('/api/update/apply', { method: 'POST', headers: { 'X-Session': sessionToken() } });
      j = await r.json().catch(() => null);
    } catch (e) {
      j = null;
    }

    if (j && j.ok && j.data && j.data.restarting) {
      // 后端已拉起新进程并将在 900ms 后退出旧进程：立即进入重启等待（绝不等下轮轮询，防 watchServer 误报）。
      watchNewVersionUp(j.data.latest);
      return;
    }
    if (j && j.ok && j.data && j.data.ready_to_restart) {
      // 有其他后台任务在跑：已就绪待重启，等其他任务归零由 TaskCenter 自动重启。
      toast('新版本已下载并安装好；正在等其他后台任务收尾后自动重启，不会打断它们', false, { duration: 6500 });
      TC.refreshNow();
      TC.ensurePolling();
      return;
    }
    if (j && j.ok && j.data && j.data.restarting === false && !j.data.ready_to_restart) {
      TC.updateStatus = { running: false, phase: '已是最新版本', percent: 100, error: '', details: [], latest: j.data.current || '' };
      toast('当前已是最新版本');
      setTimeout(() => TC.renderAll(), 800);
      TC.renderAll();
      return;
    }

    // 失败或取消：从后端 /api/update/status 拉真实状态（含已取消时的 error=''）并立即停表。
    try {
      const sr = await fetch('/api/update/status', { headers: { 'X-Session': sessionToken() }, cache: 'no-store' });
      const sj = await sr.json();
      if (sj && sj.data) TC.updateStatus = sj.data;
    } catch (_) {
      TC.updateStatus = { running: false, phase: '更新失败', percent: 100, error: (j && j.error) || '更新未完成，请检查网络后重试', details: [] };
    }
    TC.renderAll();
    TC.ensurePolling();
  };

  // 更新进入「已取消」时关闭更新条（TC.updateStatus.error 为空、phase 含已取消，renderUpdateBar 走 else 分支会残留条），
  // 在这里把取消态的 updateBar 一并收起。
  window.TaskCenter.onTick(function () {
    const st = window.TaskCenter.updateStatus;
    if (st && !st.running && !st.error && /已取消/.test(st.phase || '')) {
      const bar = document.getElementById('updateBar');
      if (bar && bar._inUpdateFlow) {
        bar.classList.add('hidden');
        bar._inUpdateFlow = false;
        if (typeof layoutOverlays === 'function') layoutOverlays();
      }
    }
    renderUpdateBar();
  });

  // 若页面加载/重建时后端正在下载更新或待重启：接管更新条展示。
  window.TaskCenter.onTick(function () {
    const TC = window.TaskCenter;
    if (!TC.bootstrapped) return;
    // 页面刷新后若发现正在重启状态（磁盘已替换、后端正处于 schedule_exit 瞬间）自然由 watchServer/重连接管。
  });

  // 捕获阶段拦截缓存清理按钮：接管原 beginOperation 全屏锁实现，改用后台任务中心。
  document.addEventListener('click', (e) => {
    const b = e.target && e.target.closest ? e.target.closest('#dataCacheCleanBtn') : null;
    if (!b) return;
    e.preventDefault();
    e.stopPropagation();
    if (typeof window._tcCleanCacheClick === 'function') window._tcCleanCacheClick(b);
  }, true);

  // 手动点「检查更新」时：若当前不在下载中，清掉上一次失败/已就绪的前端展示状态，让「发现新版本」提示条正常显示。
  (function wrapCheckUpdate() {
    if (typeof window.checkUpdate !== 'function' || window.checkUpdate._tcWrapped) return;
    const origCheck = window.checkUpdate;
    const wrapped = function (manual) {
      const TC = window.TaskCenter;
      if (manual && TC && (!TC.updateStatus || !TC.updateStatus.running)) {
        TC.updateStatus = null;
        const bar = document.getElementById('updateBar');
        if (bar) { bar._inUpdateFlow = false; bar.classList.add('hidden'); }
      }
      return origCheck(manual);
    };
    wrapped._tcWrapped = true;
    window.checkUpdate = wrapped;
  })();
})();
