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

  function makeAbortError(msg) {
    const err = new Error(msg || '已取消上传暂存');
    err.name = 'AbortError';
    err.cancelled = true;
    return err;
  }
  function isAbortLike(errOrRes) {
    return !!(errOrRes && (errOrRes.cancelled === true || errOrRes.name === 'AbortError' || errOrRes.aborted === true));
  }

  // WebView2 + wry 自定义协议下，直接 xhr.send(磁盘 File) 实测会把请求体发成 0 字节（内存 new File 不复现），
  // 后端收到空字节后按 JSON 表单解析，误报「缺少批次号或照片文件名」。
  // File 一律转成 slice 生成的纯 Blob 视图发送（Chromium 零拷贝切片视图，不整读进内存），与视频分片走同一可靠管道。
  function normalizeBinaryBody(fileOrBlob, contentType) {
    if (typeof File !== 'undefined' && fileOrBlob instanceof File && typeof fileOrBlob.slice === 'function') {
      return fileOrBlob.slice(0, fileOrBlob.size, contentType || 'application/octet-stream');
    }
    return fileOrBlob;
  }
  window.normalizeBinaryBody = normalizeBinaryBody;

  // 向后兼容签名 (path, blob, onByteProgress?, signal?)：老调用方只传 2~3 参完全不受影响。
  // 非中止类失败保持原返回结构 resolve({ ok:false, error:'清晰原因' })；signal 中止 reject AbortError。
  function xhrPostBinary(path, fileOrBlob, onByteProgress, signal) {
    if (onByteProgress && typeof onByteProgress === 'object' && typeof onByteProgress.addEventListener === 'function' && signal === undefined) {
      signal = onByteProgress;
      onByteProgress = null;
    }
    const bodyToSend = normalizeBinaryBody(fileOrBlob, 'application/octet-stream');
    return new Promise((resolve, reject) => {
      if (signal && signal.aborted) { reject(makeAbortError('已取消上传')); return; }
      const xhr = new XMLHttpRequest();
      let settled = false;
      let lastNotifyAt = 0;
      let lastLoaded = 0;
      let lastTotal = 0;
      const onSignalAbort = () => {
        try { xhr.abort(); } catch (_) {}
        finishReject(makeAbortError('已取消上传'));
      };
      const cleanup = () => {
        if (signal && typeof signal.removeEventListener === 'function') {
          signal.removeEventListener('abort', onSignalAbort);
        }
      };
      const finishResolve = (val) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve(val);
      };
      const finishReject = (err) => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(err);
      };
      xhr.open('POST', path, true);
      xhr.setRequestHeader('Content-Type', 'application/octet-stream');
      try { xhr.setRequestHeader('X-Session', sessionToken()); } catch (_) {}
      xhr.timeout = 120000;
      if (xhr.upload) {
        xhr.upload.onprogress = (e) => {
          if (!e || !e.lengthComputable) return;
          lastLoaded = e.loaded;
          lastTotal = e.total || 0;
          if (typeof onByteProgress === 'function') {
            const now = Date.now();
            if (now - lastNotifyAt >= 150) {
              lastNotifyAt = now;
              try { onByteProgress(lastLoaded, lastTotal); } catch (_) {}
            }
          }
        };
      }
      xhr.onload = () => {
        if (typeof onByteProgress === 'function' && lastTotal > 0) {
          try { onByteProgress(lastTotal, lastTotal); } catch (_) {}
        }
        let j = null;
        try { j = JSON.parse(xhr.responseText || '{}'); } catch (_) {}
        if (xhr.status >= 200 && xhr.status < 300 && j && typeof j === 'object') {
          if (j.ok === false && !j.error) j.error = '上传暂存失败';
          finishResolve(j);
        } else {
          const msg = (j && j.error) ? String(j.error) : ('上传暂存失败（HTTP ' + xhr.status + '）');
          finishResolve({ ok: false, error: msg });
        }
      };
      xhr.onerror = () => finishResolve({ ok: false, error: '本机连接中断，暂存未完成' });
      xhr.ontimeout = () => finishResolve({ ok: false, error: '暂存超时（文件过大或磁盘较慢）' });
      xhr.onabort = () => {
        if (signal && signal.aborted) finishReject(makeAbortError('已取消上传'));
        else finishResolve({ ok: false, error: '暂存已中止' });
      };
      if (signal && typeof signal.addEventListener === 'function') {
        signal.addEventListener('abort', onSignalAbort, { once: true });
        if (signal.aborted) { onSignalAbort(); return; }
      }
      try { xhr.send(bodyToSend); } catch (e) { finishResolve({ ok: false, error: String((e && e.message) || e) }); }
    });
  }
  window.xhrPostBinary = xhrPostBinary;

  // 内部统一走 postBinary：优先读 window.xhrPostBinary，方便测试替身拦截所有分片/照片字节请求。
  function postBinary(path, blob, onProgress, signal) {
    const fn = (typeof window !== 'undefined' && typeof window.xhrPostBinary === 'function') ? window.xhrPostBinary : xhrPostBinary;
    return fn(path, blob, onProgress, signal);
  }

  function fmtBytesSafe(n) {
    if (typeof formatVideoBytes === 'function') return formatVideoBytes(n);
    const v = Number(n) || 0;
    if (v >= 1024 * 1024) return (v / 1048576).toFixed(1) + ' MB';
    return Math.max(1, Math.round(v / 1024)) + ' KB';
  }

  function emptyUploadResult(errText) {
    return {
      saved: 0, names: [], photos: [], saved_items: [], duplicates: 0, duplicate_names: [],
      failed: errText ? [String(errText)] : [], failed_items: [], run_failed: [], remaining_pending: 0,
      videoSaved: 0, videoSavedItems: [],
      cancelled: false, skippedUnsupported: 0, error: errText || undefined,
    };
  }

  // 后端 failed 元素为「name：原因」字符串；把预检 { name, reason } 或对象统一转成同形字符串。
  function failToText(x, fallbackName) {
    if (x && typeof x === 'object') {
      const nm = String(x.name || fallbackName || '文件');
      const rs = String(x.reason || x.error || '上传失败');
      return rs.indexOf(nm + '：') === 0 ? rs : `${nm}：${rs}`;
    }
    const s = String(x == null ? '' : x).trim();
    return s || (fallbackName ? `${fallbackName}：上传失败` : '');
  }

  // 多重集合合并：base 里的保留不动，extra 只补「base 中还没出现过的次数」，防止后端 extra_failed 回显与前端透传重复计数。
  function mergeFailedLists(baseLists, extraLists) {
    const base = [];
    (Array.isArray(baseLists) ? baseLists : []).forEach((arr) => {
      if (!Array.isArray(arr)) return;
      arr.forEach((x) => { const s = failToText(x); if (s) base.push(s); });
    });
    const have = new Map();
    base.forEach((s) => have.set(s, (have.get(s) || 0) + 1));
    const needList = [];
    (Array.isArray(extraLists) ? extraLists : []).forEach((arr) => {
      if (!Array.isArray(arr)) return;
      arr.forEach((x) => { const s = failToText(x); if (s) needList.push(s); });
    });
    const need = new Map();
    needList.forEach((s) => need.set(s, (need.get(s) || 0) + 1));
    const out = base.slice();
    need.forEach((n, s) => {
      const h = have.get(s) || 0;
      for (let i = h; i < n; i++) out.push(s);
    });
    return out;
  }

  // 前端上传预检纯函数（不读 DOM、不读剪贴板，方便 Node 直接单测）：
  // kind: 'fire' | 'tenant' | 'daily'，返回 { photos, videos, rejected:[{name,reason}], skippedUnsupported }。
  const VIDEO_OTHER_EXTS = ['.avi', '.mkv', '.webm', '.wmv', '.flv', '.m4v', '.mpg', '.mpeg', '.3gp', '.rmvb', '.rm', '.ts', '.mts', '.m2ts', '.vob'];
  function classifyUploadFiles(fileListLike, kind) {
    const pageKind = (kind === 'fire' || kind === 'tenant' || kind === 'daily') ? kind : 'daily';
    const photos = [];
    const videos = [];
    const rejected = [];
    for (const raw of Array.from(fileListLike || [])) {
      if (!raw) continue;
      const name = String(raw.name || '未命名文件');
      const lower = name.toLowerCase();
      const type = String(raw.type || '').toLowerCase();
      const rawSize = raw.size;
      const parsedSize = (rawSize === undefined || rawSize === null || rawSize === '') ? 0 : Number(rawSize);
      const size = Number.isFinite(parsedSize) ? parsedSize : 0;
      const dot = lower.lastIndexOf('.');
      const ext = dot >= 0 ? lower.slice(dot) : '';
      const pushRej = (reason) => rejected.push({ name, reason });

      if (lower === '.ds_store' || lower === 'thumbs.db' || lower === 'desktop.ini') {
        pushRej('系统/隐藏文件自动跳过');
        continue;
      }
      if (name.includes('/') || name.includes('\\') || name.includes(':') || /[\x00-\x1f]/.test(name)) {
        pushRej('文件名含不支持的特殊字符');
        continue;
      }
      if (name.startsWith('.')) {
        pushRej('文件名含不支持的特殊字符（系统/隐藏文件自动跳过）');
        continue;
      }

      const isMp4Mov = ext === '.mp4' || ext === '.mov';
      const isVideoLike = isMp4Mov || VIDEO_OTHER_EXTS.indexOf(ext) >= 0 || type.indexOf('video/') === 0;
      if (isVideoLike) {
        if (pageKind !== 'daily') {
          pushRej('视频只支持在「每日消防巡检」页上传，请到每日巡检页再传（本次未上传）');
        } else if (isMp4Mov) {
          if (size <= 0) pushRej('视频为空文件（0 字节）');
          else if (size > 1024 * 1024 * 1024) pushRej(`单个视频超过 1GB 上限（文件名：${name}）`);
          else videos.push(raw);
        } else {
          pushRej('视频格式不支持（仅支持 MP4/MOV），请先转码为 MP4');
        }
        continue;
      }

      const isPhotoExt = ext === '.jpg' || ext === '.jpeg' || ext === '.png' || ext === '.bmp';
      if (isPhotoExt) {
        if (size <= 0) pushRej('空文件（0 字节）');
        else if (size > 64 * 1024 * 1024) pushRej('单张照片超过 64MB 上限，请先压缩后再传');
        else photos.push(raw);
        continue;
      }

      if (ext === '.heic' || ext === '.heif') pushRej('暂不支持 HEIC 格式照片，请转成 JPG 后再传');
      else if (ext === '.webp') pushRej('暂不支持 WebP 格式，请转成 JPG 后再传');
      else if (ext === '.zip' || ext === '.rar' || ext === '.7z' || ext === '.tar' || ext === '.gz') pushRej('不支持压缩包文件');
      else if (['.txt', '.pdf', '.doc', '.docx', '.xlsx', '.xls', '.ppt', '.pptx', '.csv'].indexOf(ext) >= 0) pushRej('不支持文档类文件（仅支持 JPG/PNG/BMP 照片）');
      else pushRej('不支持的文件类型（支持 JPG/PNG/BMP 照片）');
    }
    return { photos, videos, rejected, skippedUnsupported: rejected.length };
  }
  window.classifyUploadFiles = classifyUploadFiles;

  function videoSavedOf(a) {
    const o = a || {};
    return Number(o.videoSaved != null ? o.videoSaved : o.saved) || 0;
  }
  function videoItemsOf(a) {
    const o = a || {};
    if (Array.isArray(o.videoSavedItems)) return o.videoSavedItems.slice();
    if (o.videoSaved != null) return [];
    return Array.isArray(o.saved_items) ? o.saved_items.slice() : [];
  }

  // 纯视频结果包装：saved/names/photos/saved_items 恒为照片（0 / []），视频数放 videoSaved / videoSavedItems。
  function wrapVideoOnlyResult(vOut, rejectedArg) {
    const a = vOut || {};
    const baseFailed = mergeFailedLists([Array.isArray(a.failed) ? a.failed : []], []);
    const rej = Array.isArray(rejectedArg) ? rejectedArg : (Array.isArray(a.rejected) ? a.rejected : []);
    const failed = mergeFailedLists([baseFailed], [rej.map((r) => failToText(r))]);
    return Object.assign(emptyUploadResult(''), a, {
      saved: 0, saved_items: [], names: [], photos: [],
      videoSaved: videoSavedOf(a),
      videoSavedItems: videoItemsOf(a),
      duplicates: Number(a.duplicates) || 0,
      duplicate_names: Array.isArray(a.duplicate_names) ? a.duplicate_names.slice() : [],
      failed,
      run_failed: Array.isArray(a.run_failed) ? a.run_failed.slice() : baseFailed,
      failed_count_total: failed.length,
      remaining_pending: Number(a.remaining_pending) || 0,
      cancelled: !!a.cancelled,
      skippedUnsupported: Number(a.skippedUnsupported) || 0,
      rejected: rej.slice(),
    });
  }

  // 混合结果合并：b 为照片子批汇总（saved/names/photos/saved_items 严格只代表照片），a 为视频子批汇总。
  function mergeVideoAndPhotoResults(vOut, pOut, rejectedArg) {
    const a = vOut || {};
    const b = pOut || {};
    const rej = Array.isArray(rejectedArg) ? rejectedArg
      : (Array.isArray(b.rejected) && b.rejected.length ? b.rejected : (Array.isArray(a.rejected) ? a.rejected : []));
    const failed = mergeFailedLists(
      [Array.isArray(b.failed) ? b.failed : [], Array.isArray(a.failed) ? a.failed : []],
      [rej.map((r) => failToText(r))],
    );
    const photoItems = Array.isArray(b.saved_items) ? b.saved_items.slice() : [];
    const photoNames = Array.isArray(b.names) && b.names.length ? b.names.slice()
      : (Array.isArray(b.photos) && b.photos.length ? b.photos.slice()
        : (photoItems.length ? photoItems.map((it) => String((it && it.name) || it || '')).filter(Boolean) : []));
    const runFailed = []
      .concat(Array.isArray(a.run_failed) ? a.run_failed : [])
      .concat(Array.isArray(b.run_failed) ? b.run_failed : []);
    return Object.assign(emptyUploadResult(''), b, {
      saved: Number(b.saved) || 0,
      saved_items: photoItems,
      names: photoNames,
      photos: photoNames.slice(),
      videoSaved: videoSavedOf(a),
      videoSavedItems: videoItemsOf(a),
      duplicates: (Number(a.duplicates) || 0) + (Number(b.duplicates) || 0),
      duplicate_names: [].concat(Array.isArray(a.duplicate_names) ? a.duplicate_names : [], Array.isArray(b.duplicate_names) ? b.duplicate_names : []),
      failed,
      run_failed: runFailed,
      failed_count_total: failed.length,
      remaining_pending: (Number(a.remaining_pending) || 0) + (Number(b.remaining_pending) || 0),
      skippedUnsupported: (Number(a.skippedUnsupported) || 0) + (Number(b.skippedUnsupported) || 0),
      cancelled: !!(a.cancelled || b.cancelled),
      rejected: rej.slice(),
    });
  }
  window.wrapVideoOnlyResult = wrapVideoOnlyResult;
  window.mergeVideoAndPhotoResults = mergeVideoAndPhotoResults;

  // 等待单个后台任务结束：onSettled 为主 + 每 2 秒一次 /api/progress 兜底自愈，Promise 绝不永久悬挂。
  // resolve 的是 result 结构（含 cancelled 标志），与三个原调用方期望一致；resolve 后立刻销毁定时器并退订。
  function waitTaskSettled(TC, taskId, opts) {
    const o = opts || {};
    const pollMs = Number(o.pollMs) > 0 ? Number(o.pollMs) : 2000;
    const tc = TC || (typeof window !== 'undefined' ? window.TaskCenter : null);
    return new Promise((resolve) => {
      let settled = false;
      let timer = null;
      let unsub = null;
      let pollBusy = false;
      const fallbackResult = (cancelled) => ({
        task: taskId, saved: 0, names: [], photos: [], saved_items: [],
        duplicates: 0, duplicate_names: [], failed: [], run_failed: [],
        videoSaved: 0, videoSavedItems: [], remaining_pending: 0,
        failed_count_total: 0, cancelled: !!cancelled,
      });
      const finish = (res) => {
        if (settled) return;
        settled = true;
        if (timer) { clearInterval(timer); timer = null; }
        if (typeof unsub === 'function') { try { unsub(); } catch (_) {} }
        unsub = null;
        resolve(res || fallbackResult(true));
      };
      const finishFromSnap = (snap) => {
        if (settled || !snap) return;
        if (snap.task && String(snap.task) !== String(taskId)) return;
        let res = null;
        if (snap.result && typeof snap.result === 'object') res = Object.assign({}, snap.result);
        else if (snap.saved !== undefined || snap.videoSaved !== undefined || Array.isArray(snap.failed)) res = Object.assign({}, snap);
        else res = fallbackResult(!!snap.cancelled);
        if (res.cancelled === undefined && snap.cancelled !== undefined) res.cancelled = !!snap.cancelled;
        if (res.batch_id === undefined && snap.context && snap.context.batch_id) res.batch_id = snap.context.batch_id;
        finish(res);
      };
      if (tc && typeof tc.onSettled === 'function') {
        try { unsub = tc.onSettled((snap) => finishFromSnap(snap)); } catch (_) {}
      }
      timer = setInterval(async () => {
        if (settled || pollBusy) return;
        pollBusy = true;
        try {
          const r = (tc && typeof tc.api === 'function')
            ? await tc.api('/api/progress?task=' + encodeURIComponent(taskId))
            : await api('/api/progress?task=' + encodeURIComponent(taskId));
          if (settled) return;
          const s = (r && (r.state || typeof r.running === 'boolean')) ? r
            : ((r && r.data && (r.data.state || typeof r.data.running === 'boolean')) ? r.data : null);
          if (!s) return; // 网络瞬时异常不算结束，下一轮再查
          if (s.running === true || s.state === 'running') return; // 仍在运行
          finishFromSnap(Object.assign({ task: taskId }, s));
          if (tc && typeof tc.refreshNow === 'function') { try { tc.refreshNow(); } catch (_) {} }
        } catch (_) {
          // 忽略单次查询异常，继续等待下一次
        } finally {
          pollBusy = false;
        }
      }, pollMs);
      if (tc && typeof tc.trackTask === 'function') {
        try { tc.trackTask(taskId); } catch (_) {}
      }
    });
  }
  window._waitTaskSettled = waitTaskSettled;

  // 跨调用串行化「/start 投递 + 等待 settled」：即便用户连拖两次或边拖边点选，也不会同时发起两个视频入库互抢后端锁。
  // 纯 Promise 链（不新增任何定时轮询）；暂存字节阶段不占入库锁。
  let _videoIngestSerialTail = Promise.resolve();
  function runVideoIngestSerial(fn) {
    const run = _videoIngestSerialTail.then(() => fn(), () => fn());
    _videoIngestSerialTail = run.then(() => undefined, () => undefined);
    return run;
  }

  // 新批次与断点续传共用的单文件分片上传循环（从 startOffset 字节偏移开始发到 fsize）：
  // - 每片带字节进度回调；同偏移最多重试 3 次，重试前查 /status 对齐后端已落盘 received（若该项已被入库 status=saved 则直接视为就绪）；
  // - 返回 { ok, cancelled, off, error }，绝不抛异常炸掉外层循环（AbortError 归一为 cancelled:true）。
  async function transferVideoFileChunks(batchId, seq, f, startOffset, ctx) {
    const c = ctx || {};
    const fsize = Number(c.fsize != null ? c.fsize : (f && f.size)) || 0;
    const chunkBytes = Number(c.chunkBytes) > 0 ? Number(c.chunkBytes) : (8 * 1024 * 1024);
    const signal = c.signal || null;
    const retryBaseMs = (c.retryBaseMs !== undefined && Number(c.retryBaseMs) >= 0) ? Number(c.retryBaseMs) : 400;
    const isCancelled = typeof c.isCancelled === 'function' ? c.isCancelled : () => !!(signal && signal.aborted);
    const onBytes = typeof c.onBytes === 'function' ? c.onBytes : () => {};
    let off = Math.max(0, Math.min(fsize, Number(startOffset) || 0));
    if (fsize <= 0) return { ok: false, cancelled: false, off: 0, error: '视频为空文件（0 字节）' };
    if (off >= fsize) return { ok: true, cancelled: false, off: fsize, alreadyComplete: true };
    let retriesAtOffset = 0;
    while (off < fsize) {
      if (isCancelled()) return { ok: false, cancelled: true, off };
      const end = Math.min(off + chunkBytes, fsize);
      const blob = (f && typeof f.slice === 'function') ? f.slice(off, end) : f;
      const offAtStart = off;
      try { onBytes(offAtStart, end, fsize, false); } catch (_) {}
      let r = null;
      try {
        r = await postBinary(`/api/daily/video/chunk?batch=${encodeURIComponent(batchId)}&seq=${seq}&offset=${off}`, blob, (loaded) => {
          const cur = Math.min(end, offAtStart + (Number(loaded) || 0));
          try { onBytes(cur, end, fsize, true); } catch (_) {}
        }, signal || undefined);
      } catch (e) {
        if (isAbortLike(e) || isCancelled()) return { ok: false, cancelled: true, off };
        r = { ok: false, error: String((e && e.message) || e || '视频分片上传中断') };
      }
      if (r && r.ok && r.data && typeof r.data.received === 'number' && Number(r.data.received) > off) {
        off = Math.min(fsize, Number(r.data.received));
        retriesAtOffset = 0;
        continue;
      }
      if (isCancelled() || (r && isAbortLike(r))) return { ok: false, cancelled: true, off };
      retriesAtOffset += 1;
      if (retriesAtOffset > 3) {
        return { ok: false, cancelled: false, off, error: (r && r.error) || '视频分片上传中断' };
      }
      await new Promise((res) => setTimeout(res, retryBaseMs * retriesAtOffset));
      if (isCancelled()) return { ok: false, cancelled: true, off };
      try {
        const st = await api('/api/daily/video/status', { batch_id: batchId });
        if (st && st.ok && st.data && Array.isArray(st.data.items)) {
          const it = st.data.items.find((x) => Number(x.seq) === Number(seq));
          if (it && it.status === 'saved') return { ok: true, cancelled: false, off: fsize, alreadySaved: true };
          if (it && Number(it.received) > off) { off = Math.min(fsize, Number(it.received)); retriesAtOffset = 0; }
        }
      } catch (_) {}
    }
    return { ok: true, cancelled: false, off };
  }
  window.transferVideoFileChunks = transferVideoFileChunks;

  // 视频单个子批（≤50 个）分片暂存 + allow_partial 入库：
  // - 单个视频分片连续失败只记入 preFailed 并 continue 下一个视频，绝不 break 连坐后面视频；
  // - 用户点「取消剩余」时停止继续暂存，但已传完整的视频仍提交入库，不白传。
  async function runVideoSubBatch(videoFiles, project, date, opts) {
    const o = opts || {};
    const files = Array.from(videoFiles || []);
    const signal = o.signal || null;
    const TC = o.taskCenter || (typeof window !== 'undefined' ? window.TaskCenter : null);
    const batchLabel = o.batchLabel || '';
    const toastKey = o.toastKey || ('daily-video-upload-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 5));
    const preFailed = [];
    let completeCount = 0;
    let cancelledNow = false;
    const isCancelled = () => {
      if (signal && signal.aborted) return true;
      if (typeof o.isCancelled === 'function' && o.isCancelled()) return true;
      return false;
    };
    const notifyPrep = (phase, pct, pctText, force) => {
      if (typeof o.onPrep === 'function') {
        o.onPrep({
          label: o.label || o.prefix || '上传视频',
          phase,
          percent: pct,
          pctText: pctText || (pct + '%'),
          cancellable: true,
          cancelLabel: '取消剩余（已传部分保留）',
          onCancel: o.onCancel,
        }, !!force);
      }
    };

    if (!files.length) {
      return { saved: 0, saved_items: [], names: [], photos: [], videoSaved: 0, videoSavedItems: [], duplicates: 0, duplicate_names: [], failed: [], backendFailed: [], preFailed: [], run_failed: [], remaining_pending: 0, cancelled: false, completeCount: 0 };
    }

    const bres = await api('/api/daily/video/begin', {
      project,
      date,
      files: files.map((f) => ({ name: (f && f.name) || 'video.mp4', size: Number(f && f.size) || 0 })),
    });
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      const why = (bres && bres.error) || '创建视频上传批次失败';
      files.forEach((f) => preFailed.push(`${(f && f.name) || 'video.mp4'}：${why}`));
      notifyPrep(batchLabel + '创建视频上传批次失败：' + why, 0, '未开始', true);
      return { saved: 0, saved_items: [], names: [], photos: [], videoSaved: 0, videoSavedItems: [], duplicates: 0, duplicate_names: [], failed: preFailed.slice(), backendFailed: [], preFailed, run_failed: [], remaining_pending: 0, cancelled: false, startBlocked: /已有.*(上传|入库)/.test(why), completeCount: 0, error: why };
    }
    const batchId = bres.data.batch_id;
    const rawChunkBytes = Number(bres.data.chunk_bytes) || (8 * 1024 * 1024);
    const chunkBytes = Math.max(64 * 1024, Math.min(rawChunkBytes, 16 * 1024 * 1024));
    const retryBaseMs = (o.retryBaseMs !== undefined && Number(o.retryBaseMs) >= 0) ? Number(o.retryBaseMs) : 400;
    let lastToastAt = 0;
    const pushToast = (text, isErr, force) => {
      if (typeof toast !== 'function') return;
      const now = Date.now();
      if (!force && now - lastToastAt < 300) return;
      lastToastAt = now;
      try { toast(text, !!isErr, { key: toastKey, duration: isErr ? 8000 : 60000 }); } catch (_) {}
    };

    for (let i = 0; i < files.length; i++) {
      if (isCancelled()) { cancelledNow = true; break; }
      const seq = i + 1; // 本批 begin 内 1 起始序号，与后端 create_batch 枚举一致
      const f = files[i];
      const name = (f && f.name) || `video_${seq}.mp4`;
      const fsize = Number(f && f.size) || 0;
      if (fsize <= 0) {
        preFailed.push(`${name}：视频为空文件（0 字节）`);
        continue;
      }
      const tr = await transferVideoFileChunks(batchId, seq, f, 0, {
        chunkBytes, signal, isCancelled, retryBaseMs, fsize,
        onBytes: (cur, end, size, isTick) => {
          if (isTick) {
            const fp = Math.min(100, Math.round((cur / fsize) * 100));
            const op = Math.max(0, Math.min(100, Math.round(((i + cur / fsize) / files.length) * 100)));
            notifyPrep(`${batchLabel}正在准备上传文件（暂存到本机）· 视频 ${seq}/${files.length}「${name}」 ${fp}%`, op, op + '%', false);
            return;
          }
          const overallPct = Math.max(0, Math.min(99, Math.round(((i + cur / fsize) / files.length) * 100)));
          const filePct = Math.max(0, Math.min(99, Math.round((cur / fsize) * 100)));
          notifyPrep(
            `${batchLabel}正在准备上传文件（暂存到本机）· 视频 ${seq}/${files.length}「${name}」 ${filePct}%`,
            overallPct, overallPct + '%', i === 0 && cur === 0,
          );
          pushToast(`正在上传视频 ${seq}/${files.length}「${name}」 ${filePct}%（已传 ${fmtBytesSafe(cur)} / ${fmtBytesSafe(fsize)}）`, false, false);
        },
      });
      if (tr.cancelled || isCancelled()) { cancelledNow = true; break; }
      if (tr.ok) {
        completeCount += 1;
        const donePct = Math.round(((i + 1) / files.length) * 100);
        notifyPrep(`${batchLabel}视频 ${seq}/${files.length}「${name}」暂存完成（已完成 ${completeCount} 个）`, donePct, donePct + '%', true);
        pushToast(`视频 ${seq}/${files.length}「${name}」分片已传完`, false, true);
      } else {
        preFailed.push(`${name}：${tr.error || '视频分片上传中断'}（已传部分保留在暂存区，可重新选择续传）`);
        pushToast(`${name} 上传中断：${tr.error || '连接失败'}`, true, true);
      }
      // fileOk === false 且非取消：已记入 preFailed，继续下一个视频（不 break 连坐）
    }

    let finalResult = null;
    let backendFailed = [];
    let runFailed = [];
    let startBlocked = false;
    if (completeCount > 0) {
      notifyPrep(`${batchLabel}已传完整 ${completeCount} 个视频，正在提交后台去重入库…`, 100, '提交中', true);
      pushToast('视频分片已传完，正在按内容去重并入库到每日巡检本页…', false, true);
      const started = await runVideoIngestSerial(async () => {
        const sr = await api('/api/daily/video/start', { batch_id: batchId, allow_partial: true });
        if (!sr || !sr.ok || !sr.data || !sr.data.task) return { sres: sr, finalResult: null };
        const fr = await waitTaskSettled(TC, sr.data.task, o.waitOpts);
        return { sres: sr, finalResult: fr };
      });
      const sres = started.sres;
      if (!sres || !sres.ok || !sres.data || !sres.data.task) {
        const msg = (sres && sres.error) || '启动视频入库失败';
        startBlocked = /已有.*(上传|入库)/.test(msg);
        preFailed.push(`${completeCount} 个已传完整视频：${msg}（已安全暂存，请稍后在任务中心继续或重试）`);
        pushToast(msg, true, true);
      } else {
        const taskId = sres.data.task;
        if (TC && typeof TC.clearLocalPrep === 'function' && o.prepKey) TC.clearLocalPrep(o.prepKey);
        pushToast('视频已转入后台去重入库，切页不会中断，进度看左侧任务条', false, true);
        finalResult = started.finalResult;
        backendFailed = Array.isArray(finalResult && finalResult.failed) ? finalResult.failed : [];
        runFailed = Array.isArray(finalResult && finalResult.run_failed) ? finalResult.run_failed : backendFailed.slice();
      }
    } else {
      // 一个完整视频都没有：不启动 /start；清理本次未启动的暂存分片（已失败的明细已在 preFailed 如实说明）。
      notifyPrep(batchLabel + '本批没有传完整的视频，未启动入库', 0, '未入库', true);
      try { await api('/api/video-batch/discard', { batch_id: batchId }); } catch (_) {}
    }

    const fr = finalResult || {};
    const mergedFailed = mergeFailedLists([backendFailed], [preFailed]);
    return {
      saved: 0, saved_items: [], names: [], photos: [],
      videoSaved: finalResult ? videoSavedOf(fr) : 0,
      videoSavedItems: finalResult ? videoItemsOf(fr) : [],
      duplicates: Number(fr.duplicates) || 0,
      duplicate_names: Array.isArray(fr.duplicate_names) ? fr.duplicate_names : [],
      failed: mergedFailed,
      backendFailed,
      preFailed,
      run_failed: runFailed,
      remaining_pending: Number(fr.remaining_pending) || 0,
      cancelled: !!(cancelledNow || fr.cancelled),
      stagingCancelled: cancelledNow,
      backendCancelled: !!fr.cancelled,
      startBlocked,
      batch_id: batchId,
      completeCount,
    };
  }

  function combineVideoResults(list) {
    const arr = Array.isArray(list) ? list : [];
    let videoSaved = 0;
    let duplicates = 0;
    let remaining_pending = 0;
    let cancelled = false;
    const videoSavedItems = [];
    const duplicate_names = [];
    const backendFailed = [];
    const preFailed = [];
    const run_failed = [];
    let completeCount = 0;
    for (const r of arr) {
      if (!r) continue;
      videoSaved += Number(r.videoSaved) || 0;
      videoItemsOf(r).forEach((it) => videoSavedItems.push(it));
      duplicates += Number(r.duplicates) || 0;
      if (Array.isArray(r.duplicate_names)) r.duplicate_names.forEach((n) => duplicate_names.push(n));
      if (Array.isArray(r.backendFailed)) r.backendFailed.forEach((s) => backendFailed.push(s));
      else if (Array.isArray(r.failed) && !Array.isArray(r.preFailed)) r.failed.forEach((s) => backendFailed.push(s));
      if (Array.isArray(r.preFailed)) r.preFailed.forEach((s) => preFailed.push(s));
      if (Array.isArray(r.run_failed)) r.run_failed.forEach((s) => run_failed.push(s));
      remaining_pending += Number(r.remaining_pending) || 0;
      completeCount += Number(r.completeCount) || 0;
      cancelled = cancelled || !!r.cancelled;
    }
    const failed = mergeFailedLists([backendFailed], [preFailed]);
    return {
      saved: 0, saved_items: [], names: [], photos: [],
      videoSaved, videoSavedItems, duplicates, duplicate_names,
      failed, backendFailed, preFailed, run_failed, failed_count_total: failed.length,
      remaining_pending, cancelled, completeCount,
    };
  }

  const PHOTO_SUB_BATCH_MAX = 2000;   // 与后端 MAX_ITEMS_PER_BATCH 一致
  const VIDEO_SUB_BATCH_MAX = 50;     // 与后端 MAX_FILES_PER_BATCH 一致

  // 查询待续传视频批次：只在本地视频上传开始时查一次（绝不定时轮询）；
  // 恢复备份期间（ok:false）或网络异常/返回非数组一律静默降级返回 []（按新建批次正常上传，不弹多余报错）。
  async function fetchPendingVideoBatches() {
    try {
      const res = await api('/api/video-batches/pending');
      if (!res || res.ok === false || !Array.isArray(res.data)) return [];
      return res.data;
    } catch (_) {
      return [];
    }
  }
  window.fetchPendingVideoBatches = fetchPendingVideoBatches;

  // 断点续传匹配纯函数（不读 DOM、不发请求）：
  // - 跳过 running===true 批次，严格核对 project / date（传入时）；
  // - 一个文件最多认领一个槽位，一个槽位（batch_id + seq）最多被一个文件认领；
  // - 只匹配 orig_name 与 size 完全一致、status !== 'saved' 且 !has_src_token 的项；已传字节数 received 作为本次起始偏移；
  // - resume 计划排前面（按候选批次原顺序），未匹配上的文件按 ≤50 个切成 mode:'new' 计划排后面。
  function planVideoBatchResume(pendingBatches, videoFiles, project, date) {
    const batches = Array.isArray(pendingBatches) ? pendingBatches : [];
    const files = Array.from(videoFiles || []);
    const candidates = [];
    for (const b of batches) {
      if (!b || typeof b !== 'object') continue;
      if (b.running === true) continue;
      if (!b.batch_id) continue;
      if (project !== undefined && project !== null && String(b.project) !== String(project)) continue;
      if (date !== undefined && date !== null && String(b.date) !== String(date)) continue;
      candidates.push(b);
    }

    const resumeMap = new Map(); // batch_id -> { mode:'resume', batch_id, items:[] }
    const claimedSlots = new Set(); // `${batchIdx}:${seq}` 防同一批次重复 seq 或并发认领
    const claimedFiles = new Array(files.length).fill(false);

    for (let fi = 0; fi < files.length; fi++) {
      const f = files[fi];
      if (!f) continue;
      const fname = String(f.name || '');
      const fsize = Number(f.size);
      for (let bi = 0; bi < candidates.length; bi++) {
        const b = candidates[bi];
        const items = Array.isArray(b.items) ? b.items : [];
        let hit = null;
        for (const it of items) {
          if (!it || typeof it !== 'object') continue;
          if (it.seq === undefined || it.seq === null || it.seq === '') continue;
          const slotKey = bi + ':' + String(it.seq);
          if (claimedSlots.has(slotKey)) continue;
          if (it.status === 'saved' || it.has_src_token) continue;
          if (String(it.orig_name || '') !== fname) continue;
          if (Number(it.size) !== fsize) continue;
          hit = { it, slotKey };
          break;
        }
        if (hit) {
          claimedSlots.add(hit.slotKey);
          claimedFiles[fi] = true;
          const bid = String(b.batch_id);
          if (!resumeMap.has(bid)) resumeMap.set(bid, { mode: 'resume', batch_id: b.batch_id, items: [] });
          const recvRaw = Number(hit.it.received);
          const recv = Number.isFinite(recvRaw) && recvRaw > 0 ? Math.min(fsize >= 0 ? fsize : recvRaw, recvRaw) : 0;
          resumeMap.get(bid).items.push({
            file: f,
            seq: Number(hit.it.seq),
            received: Math.max(0, recv),
            size: Number(hit.it.size) || 0,
          });
          break; // 一个文件只分配到一个批次槽位
        }
      }
    }

    const out = [];
    // 按候选批次在 pendingBatches 中的出现顺序输出 resume 计划（Map 插入序是首次匹配序，这里按 candidates 顺序排一次更稳）
    const orderedBids = [];
    const seenBid = new Set();
    for (const b of candidates) {
      const bid = String(b.batch_id);
      if (resumeMap.has(bid) && !seenBid.has(bid)) { seenBid.add(bid); orderedBids.push(bid); }
    }
    for (const bid of orderedBids) out.push(resumeMap.get(bid));

    const unmatched = [];
    for (let fi = 0; fi < files.length; fi++) {
      if (!claimedFiles[fi] && files[fi]) unmatched.push(files[fi]);
    }
    for (let i = 0; i < unmatched.length; i += VIDEO_SUB_BATCH_MAX) {
      out.push({ mode: 'new', files: unmatched.slice(i, i + VIDEO_SUB_BATCH_MAX) });
    }
    return out;
  }
  window.planVideoBatchResume = planVideoBatchResume;

  // 复用旧视频批次断点续传子批：从各 item.received 偏移补字节（绝不向 saved 项发 chunk，绝不重新 /begin）；
  // 全部处理完后，若本批至少新补完整 ≥1 个或 /status 显示已有 ≥1 个非 saved 完整项，则调 /start allow_partial:true 并等 settled。
  // 绝不调用 /api/video-batch/discard（旧批次里其他未传完项的字节必须保留给下次续传）。
  async function runVideoResumeSubBatch(resumeItems, project, date, opts) {
    const o = opts || {};
    const items = Array.from(resumeItems || []);
    const batchId = o.batchId || o.batch_id || '';
    const signal = o.signal || null;
    const TC = o.taskCenter || (typeof window !== 'undefined' ? window.TaskCenter : null);
    const batchLabel = o.batchLabel || '';
    const toastKey = o.toastKey || ('daily-video-resume-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 5));
    const rawChunk = Number(o.chunkBytes) > 0 ? Number(o.chunkBytes) : (8 * 1024 * 1024);
    const chunkBytes = Math.max(1024, Math.min(rawChunk, 16 * 1024 * 1024));
    const retryBaseMs = (o.retryBaseMs !== undefined && Number(o.retryBaseMs) >= 0) ? Number(o.retryBaseMs) : 400;
    const preFailed = [];
    let completeCount = 0;
    let cancelledNow = false;
    let lastToastAt = 0;
    const isCancelled = () => {
      if (signal && signal.aborted) return true;
      if (typeof o.isCancelled === 'function' && o.isCancelled()) return true;
      return false;
    };
    const notifyPrep = (phase, pct, pctText, force) => {
      if (typeof o.onPrep === 'function') {
        o.onPrep({
          label: o.label || o.prefix || '续传每日视频',
          phase,
          percent: pct,
          pctText: pctText || (pct + '%'),
          cancellable: true,
          cancelLabel: '取消剩余（已传部分保留）',
          onCancel: o.onCancel,
        }, !!force);
      }
    };
    const pushToast = (text, isErr, force) => {
      if (typeof toast !== 'function') return;
      const now = Date.now();
      if (!force && now - lastToastAt < 300) return;
      lastToastAt = now;
      try { toast(text, !!isErr, { key: toastKey, duration: isErr ? 8000 : 60000 }); } catch (_) {}
    };

    const emptyRet = (extra) => Object.assign({
      saved: 0, saved_items: [], names: [], photos: [], videoSaved: 0, videoSavedItems: [],
      duplicates: 0, duplicate_names: [], failed: [], backendFailed: [], preFailed: [],
      run_failed: [], remaining_pending: 0, cancelled: false, completeCount: 0, batch_id: batchId,
      resumeMode: true,
    }, extra || {});

    if (!batchId || !items.length) {
      return emptyRet({ remaining_pending: items.length });
    }

    for (let i = 0; i < items.length; i++) {
      if (isCancelled()) { cancelledNow = true; break; }
      const it = items[i] || {};
      const f = it.file;
      const seq = Number(it.seq) || 0;
      const fsize = Number(it.size != null ? it.size : (f && f.size)) || 0;
      const name = (f && f.name) || `video_${seq || i + 1}.mp4`;
      if (seq <= 0 || fsize <= 0) {
        preFailed.push(`${name}：续传文件序号或大小无效`);
        continue;
      }
      const startOff = Math.max(0, Math.min(fsize, Number(it.received) || 0));
      const tr = await transferVideoFileChunks(batchId, seq, f, startOff, {
        chunkBytes, signal, isCancelled, retryBaseMs, fsize,
        onBytes: (cur, end, size, isTick) => {
          const fp = Math.min(100, Math.round((cur / fsize) * 100));
          const op = Math.max(0, Math.min(100, Math.round(((i + cur / fsize) / items.length) * 100)));
          notifyPrep(`${batchLabel}正在续传视频（已传部分不重传）· 第 ${i + 1}/${items.length} 个「${name}」 ${fp}%`, op, op + '%', !isTick && i === 0);
          if (!isTick) {
            pushToast(`正在续传视频 ${i + 1}/${items.length}「${name}」：从已传 ${fmtBytesSafe(startOff)} 接着传（当前 ${fp}%）`, false, false);
          }
        },
      });
      if (tr.cancelled || isCancelled()) { cancelledNow = true; break; }
      if (tr.ok) {
        completeCount += 1;
        const donePct = Math.round(((i + 1) / items.length) * 100);
        notifyPrep(`${batchLabel}「${name}」已补传完整（已完成 ${completeCount} 个）`, donePct, donePct + '%', true);
        pushToast(`视频「${name}」已接着传完整`, false, true);
      } else {
        preFailed.push(`${name}：${tr.error || '视频分片续传中断'}（已传部分仍保留在原批次，再次拖入同一文件可继续接着传）`);
        pushToast(`${name} 续传中断：${tr.error || '连接失败'}`, true, true);
      }
    }

    let shouldStart = completeCount > 0;
    if (!shouldStart && !isCancelled()) {
      try {
        const st = await api('/api/daily/video/status', { batch_id: batchId });
        const list = (st && st.ok && st.data && Array.isArray(st.data.items)) ? st.data.items : [];
        shouldStart = list.some((x) => x && x.status !== 'saved' && Number(x.size) > 0 && Number(x.received) >= Number(x.size));
      } catch (_) {}
    }

    let finalResult = null;
    let backendFailed = [];
    let runFailed = [];
    let startBlocked = false;
    if (shouldStart) {
      notifyPrep(`${batchLabel}正在提交续传完整的视频去重入库…`, 100, '提交中', true);
      pushToast('续传视频已补齐，正在提交后台去重入库…', false, true);
      const started = await runVideoIngestSerial(async () => {
        const sr = await api('/api/daily/video/start', { batch_id: batchId, allow_partial: true });
        if (!sr || !sr.ok || !sr.data || !sr.data.task) return { sres: sr, finalResult: null };
        const fr = await waitTaskSettled(TC, sr.data.task, o.waitOpts);
        return { sres: sr, finalResult: fr };
      });
      const sres = started.sres;
      if (!sres || !sres.ok || !sres.data || !sres.data.task) {
        const msg = (sres && sres.error) || '启动视频入库失败';
        startBlocked = /已有.*(上传|入库)/.test(msg);
        preFailed.push(`已传完整视频：${msg}（已安全暂存在原批次，稍后可重试或重新拖入继续）`);
        pushToast(msg, true, true);
      } else {
        if (TC && typeof TC.clearLocalPrep === 'function' && o.prepKey) TC.clearLocalPrep(o.prepKey);
        pushToast('视频已转入后台去重入库，切页不会中断，进度看左侧任务条', false, true);
        finalResult = started.finalResult;
        backendFailed = Array.isArray(finalResult && finalResult.failed) ? finalResult.failed : [];
        runFailed = Array.isArray(finalResult && finalResult.run_failed) ? finalResult.run_failed : backendFailed.slice();
      }
    } else {
      notifyPrep(`${batchLabel}本批没有新补完整的视频，已传字节保留在暂存区`, 0, '保留暂存', true);
    }

    const fr = finalResult || {};
    const mergedFailed = mergeFailedLists([backendFailed], [preFailed]);
    return {
      saved: 0, saved_items: [], names: [], photos: [],
      videoSaved: finalResult ? videoSavedOf(fr) : 0,
      videoSavedItems: finalResult ? videoItemsOf(fr) : [],
      duplicates: Number(fr.duplicates) || 0,
      duplicate_names: Array.isArray(fr.duplicate_names) ? fr.duplicate_names : [],
      failed: mergedFailed,
      backendFailed,
      preFailed,
      run_failed: runFailed,
      remaining_pending: finalResult ? (Number(fr.remaining_pending) || 0) : Math.max(0, items.length - completeCount),
      cancelled: !!(cancelledNow || fr.cancelled),
      stagingCancelled: cancelledNow,
      backendCancelled: !!fr.cancelled,
      startBlocked,
      batch_id: batchId,
      completeCount,
      resumeMode: true,
    };
  }
  window.runVideoSubBatch = runVideoSubBatch;
  window.runVideoResumeSubBatch = runVideoResumeSubBatch;

  // 把普通本地视频列表生成串行执行计划：daily 下先查一次未完成批次做断点续传，剩余文件按 ≤50 拆新批次。
  async function buildVideoExecPlans(videos, project, date, opts) {
    const o = opts || {};
    const list = Array.from(videos || []);
    const out = [];
    if (!list.length) return out;
    if (o.resumeVideos === false || o.resume === false) {
      for (let i = 0; i < list.length; i += VIDEO_SUB_BATCH_MAX) out.push({ mode: 'new', list: list.slice(i, i + VIDEO_SUB_BATCH_MAX) });
      return out;
    }
    const pending = Array.isArray(o.pendingVideoBatches) ? o.pendingVideoBatches : await fetchPendingVideoBatches();
    const plan = planVideoBatchResume(pending, list, project, date);
    for (const p of plan) {
      if (p.mode === 'resume') out.push({ mode: 'resume', batch_id: p.batch_id, items: p.items, list: p.items.map((x) => x.file) });
      else out.push({ mode: 'new', list: p.files });
    }
    return out;
  }
  window.buildVideoExecPlans = buildVideoExecPlans;

  // 执行一个视频执行计划项（resume 或 new），统一返回标准子批结果形状。
  async function runVideoExecPlan(planItem, project, date, subOpts) {
    const so = subOpts || {};
    if (planItem && planItem.mode === 'resume') {
      return runVideoResumeSubBatch(planItem.items, project, date, Object.assign({}, so, {
        batchId: planItem.batch_id, chunkBytes: so.videoChunkBytes || so.chunkBytes,
      }));
    }
    return runVideoSubBatch((planItem && planItem.list) || [], project, date, so);
  }
  window.runVideoExecPlan = runVideoExecPlan;

  // 每日巡检纯视频上传（支持断点续传 + 自动按 ≤50 个拆子批，串行暂存与入库）：
  // 返回视频部分结果（videoSaved/videoSavedItems 为视频，saved/saved_items 恒为照片 0/[]），可直接传 wrapVideoOnlyResult。
  async function runDailyVideoUploadFlow(videoFiles, project, date, opts) {
    const o = opts || {};
    const list = Array.from(videoFiles || []);
    if (!list.length) return combineVideoResults([]);
    const execPlans = await buildVideoExecPlans(list, project, date, o);
    const results = [];
    for (let s = 0; s < execPlans.length; s++) {
      if (o.isCancelled && o.isCancelled()) break;
      const subOpts = Object.assign({}, o, {
        batchLabel: execPlans.length > 1 ? `视频第 ${s + 1}/${execPlans.length} 批 · ` : (o.batchLabel || ''),
      });
      try {
        results.push(await runVideoExecPlan(execPlans[s], project, date, subOpts));
      } catch (e) {
        const names = (execPlans[s].list || []).map((f) => (f && f.name) || 'video.mp4');
        results.push({ videoSaved: 0, videoSavedItems: [], duplicates: 0, failed: names.map((n) => `${n}：${(e && e.message) || '上传异常'}`), backendFailed: [], preFailed: names.map((n) => `${n}：${(e && e.message) || '上传异常'}`) });
      }
    }
    return combineVideoResults(results);
  }
  window.runDailyVideoUploadFlow = runDailyVideoUploadFlow;

  // 单个照片子批（≤2000 项）：begin → 逐项暂存（带 localPrep 与 signal 可取消）→ start → 等 settled。
  // 返回里 backendFailed 只放后端任务 failed；prepFailed 单独返回，供外层统一多重集合去重合并。
  async function runPhotoSubBatch(taskItems, beginBase, subOpts) {
    const o = subOpts || {};
    const TC = o.taskCenter || (typeof window !== 'undefined' ? window.TaskCenter : null);
    const signal = o.signal || null;
    const batchLabel = o.batchLabel || '';
    const isCancelled = () => {
      if (signal && signal.aborted) return true;
      if (typeof o.isCancelled === 'function' && o.isCancelled()) return true;
      return false;
    };
    const prepFailed = [];
    const failedStagedIds = [];
    const clearPrep = () => { if (TC && o.prepKey && typeof TC.clearLocalPrep === 'function') TC.clearLocalPrep(o.prepKey); };

    let bres = null;
    try { bres = await api('/api/photo-batch/begin', beginBase); } catch (e) { bres = { ok: false, error: String((e && e.message) || e) }; }
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      const why = (bres && bres.error) || '无法创建照片暂存批次';
      clearPrep();
      return { saved: 0, saved_items: [], names: [], photos: [], duplicates: 0, duplicate_names: [], backendFailed: [], prepFailed: taskItems.map((t) => `${t.label}：${why}`), run_failed: [], remaining_pending: 0, cancelled: false, batch_id: '', stagedOk: 0, failedStagedIds };
    }
    const batchId = bres.data.batch_id;
    const total = taskItems.length;
    let stagedOk = 0;
    let stagingCancelled = false;
    let lastBytePrepAt = 0;

    for (let i = 0; i < total; i++) {
      if (isCancelled()) { stagingCancelled = true; break; }
      const t = taskItems[i];
      if (typeof o.onPrep === 'function') {
        const pct = Math.round((i / total) * 100);
        o.onPrep({
          label: o.prefixLabel || '上传照片',
          phase: `${batchLabel}正在准备上传文件（暂存到本机）· 第 ${i + 1}/${total} 张：${t.label}`,
          pctText: `${pct}%`, percent: pct,
        }, i === 0);
      }
      if (t.kind === 'staged') {
        let r = null;
        try {
          r = await api('/api/photo-batch/add-staged', { batch_id: batchId, staged_batch: t.batch, staged_id: t.id, name: t.label });
        } catch (e) { r = { ok: false, error: String((e && e.message) || e) }; }
        if (r && r.ok) stagedOk += 1;
        else { prepFailed.push(`${t.label}：${(r && r.error) || '暂存失败'}`); failedStagedIds.push(t.id); }
      } else {
        const q = '?batch=' + encodeURIComponent(batchId) + '&name=' + encodeURIComponent(t.label || 'photo.jpg');
        let r = null;
        try {
          r = await postBinary('/api/photo-batch/add' + q, t.file, (loaded, bytesTotal) => {
            const now = Date.now();
            if (typeof o.onPrep !== 'function' || now - lastBytePrepAt < 200) return;
            lastBytePrepAt = now;
            const frac = bytesTotal > 0 ? Math.max(0, Math.min(1, loaded / bytesTotal)) : 0;
            const pct = Math.max(0, Math.min(99, Math.round(((i + frac) / total) * 100)));
            o.onPrep({
              label: o.prefixLabel || '上传照片',
              phase: `${batchLabel}正在准备上传文件（暂存到本机）· 第 ${i + 1}/${total} 张：${t.label}`,
              pctText: `${pct}%`, percent: pct,
            }, false);
          }, signal || undefined);
        } catch (e) {
          if (isAbortLike(e) || isCancelled()) { stagingCancelled = true; break; }
          r = { ok: false, error: String((e && e.message) || e || '暂存失败') };
        }
        if (r && r.ok) stagedOk += 1;
        else if ((r && isAbortLike(r)) || isCancelled()) { stagingCancelled = true; break; }
        else prepFailed.push(`${t.label}：${(r && r.error) || '暂存失败'}`);
      }
    }
    clearPrep();

    // 取消剩余时：已暂存完整的照片仍提交 /start 入库（pending 项都是完整落盘的项），零字节浪费。
    if (stagedOk === 0) {
      // 一张都没暂存成功：本批从未 start（后端 meta.task_id 为空），discard 只清理未启动批次，安全无残留。
      try { await api('/api/photo-batch/discard', { batch_id: batchId }); } catch (_) {}
      return { saved: 0, saved_items: [], names: [], photos: [], duplicates: 0, duplicate_names: [], backendFailed: [], prepFailed, run_failed: [], remaining_pending: 0, cancelled: stagingCancelled, batch_id: batchId, stagedOk: 0, failedStagedIds };
    }

    let sres = null;
    try { sres = await api('/api/photo-batch/start', { batch_id: batchId }); } catch (e) { sres = { ok: false, error: String((e && e.message) || e) }; }
    if (!sres || !sres.ok || !sres.data || !sres.data.task) {
      const msg = (sres && sres.error) || '未能启动照片入库任务';
      if (TC && typeof TC.loadUnfinishedBatches === 'function') { try { TC.loadUnfinishedBatches(); } catch (_) {} }
      if (typeof toast === 'function') {
        toast(`${msg}。这批 ${stagedOk} 张照片已暂存好，稍后在左侧任务条点「继续」即可接着传`, true, {
          sticky: true, level: 'warn', key: 'batch-held-' + batchId,
          actions: [{ label: '查看任务中心', primary: true, onClick: () => { if (typeof window.openTaskCenterModal === 'function') window.openTaskCenterModal(); } }],
        });
      }
      return {
        saved: 0, saved_items: [], names: [], photos: [], duplicates: 0, duplicate_names: [],
        backendFailed: [], prepFailed, run_failed: [], remaining_pending: stagedOk,
        cancelled: stagingCancelled, batch_id: batchId, stagedOk, startBlocked: true,
        extraBatchFail: [`${stagedOk} 张已暂存照片未开始入库：${msg}`], failedStagedIds,
      };
    }

    const taskId = sres.data.task;
    if (typeof o.onTaskStarted === 'function') o.onTaskStarted(taskId);
    const finalResult = await waitTaskSettled(TC, taskId, o.waitOpts);
    const out = Object.assign(emptyUploadResult(''), finalResult || {});
    out.backendFailed = Array.isArray(finalResult && finalResult.failed) ? finalResult.failed.slice() : [];
    out.prepFailed = prepFailed;
    out.run_failed = Array.isArray(finalResult && finalResult.run_failed) ? finalResult.run_failed.slice() : out.backendFailed.slice();
    out.remaining_pending = Number(finalResult && finalResult.remaining_pending) || 0;
    out.cancelled = !!(stagingCancelled || (finalResult && finalResult.cancelled));
    out.batch_id = batchId;
    out.stagedOk = stagedOk;
    out.failedStagedIds = failedStagedIds;
    return out;
  }

  // 统一上传入口：先预检分类（不合格写明具体原因进 rejected，不静默略过、不连坐好文件），
  // 再把照片子批（≤2000）与视频子批（≤50）放进同一个串行任务链依次「暂存→start→等 settled」执行。
  // 后端同一时刻最多跑 1 个 upload 任务，串行链既不会堆 held 批次，又让任一子批失败不阻断后续子批。
  async function uploadPhotosWithProgressImpl(prefix, items, endpoint, buildBody, opts) {
    const o = opts || {};
    const TC = window.TaskCenter;
    const kind = uploadKindFromEndpoint(endpoint);
    const fixedBody = (typeof buildBody === 'function' ? buildBody({}) : {}) || {};
    const project = fixedBody.project || (typeof S !== 'undefined' && S ? S.project : '') || '';
    const date = fixedBody.date || (typeof D !== 'undefined' && D ? D.date : '') || '';

    const stagedTasks = [];
    const localFiles = [];
    for (const item of Array.from(items || [])) {
      if (!item) continue;
      const sb = item.stagedBatch || item.staged_batch;
      const si = item.stagedId || item.staged_id;
      if (sb && si) {
        stagedTasks.push({ kind: 'staged', label: item.name || '剪贴板照片', batch: sb, id: si });
      } else {
        localFiles.push(item.file || item);
      }
    }

    const cls = classifyUploadFiles(localFiles, kind);
    const photos = cls.photos;
    const videos = cls.videos;
    const rejectedAll = cls.rejected || [];
    const rejectedStrings = rejectedAll.map((r) => failToText(r)).filter(Boolean);
    const extraFailedRaw = Array.isArray(o.extraFailed) ? o.extraFailed : [];
    const extraFailedStrings = extraFailedRaw.map((x) => failToText(x)).filter(Boolean);
    const nonImageSkipNum = Number(o.nonImageSkip) || 0;

    const photoTasks = stagedTasks.concat(photos.map((f) => ({ kind: 'file', label: (f && f.name) || 'photo.jpg', file: f })));
    const cleanOnce = (() => {
      let called = false;
      return async (failedStagedIds, keepClipboardBatch) => {
        if (called || typeof o.onBatchCleanup !== 'function') return;
        called = true;
        try { await o.onBatchCleanup({ failedStagedIds: failedStagedIds || [], keepClipboardBatch: !!keepClipboardBatch }); } catch (_) {}
      };
    })();

    if (!photoTasks.length && !videos.length) {
      await cleanOnce([], false);
      const failed = mergeFailedLists([], [rejectedStrings, extraFailedStrings]);
      return Object.assign(emptyUploadResult(''), {
        failed, failed_count_total: failed.length,
        skippedUnsupported: nonImageSkipNum, nonImageSkipped: nonImageSkipNum,
        rejected: rejectedAll, cancelled: false, empty: failed.length === 0 && nonImageSkipNum === 0,
      });
    }

    const prepKey = 'prep-upload-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 6);
    const controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const signal = controller ? controller.signal : null;
    let flowCancelled = false;
    let lastPrepAt = 0;
    const onCancelPrep = () => {
      flowCancelled = true;
      if (controller) { try { controller.abort(); } catch (_) {} }
      if (TC && typeof TC.setLocalPrep === 'function') {
        const cur = TC.localPrep.get(prepKey) || {};
        TC.setLocalPrep(prepKey, Object.assign({}, cur, {
          key: prepKey, cancelling: true,
          phase: '正在停止继续暂存，已传完整部分将照常提交入库…',
          cancellable: true, onCancel: onCancelPrep,
        }));
      }
    };
    const onPrep = (info, force) => {
      if (!TC || typeof TC.setLocalPrep !== 'function') return;
      const now = Date.now();
      if (!force && now - lastPrepAt < 200) return;
      lastPrepAt = now;
      TC.setLocalPrep(prepKey, Object.assign({
        key: prepKey, cancellable: true, cancelLabel: '取消剩余（已传部分保留）', onCancel: onCancelPrep,
      }, info || {}));
    };
    const isFlowCancelled = () => flowCancelled || !!(signal && signal.aborted);

    if (TC && typeof TC.setLocalPrep === 'function') {
      TC.setLocalPrep(prepKey, {
        label: String(prefix || '上传照片'),
        phase: '正在准备上传文件（暂存到本机）…',
        pctText: '0%', percent: 0,
        cancellable: true, cancelLabel: '取消剩余（已传部分保留）', onCancel: onCancelPrep,
      });
    }

    const photoChunks = [];
    for (let i = 0; i < photoTasks.length; i += PHOTO_SUB_BATCH_MAX) photoChunks.push(photoTasks.slice(i, i + PHOTO_SUB_BATCH_MAX));
    // videos 全部来自本地 File（剪贴板 src_token 视频走 uploadDailyClipVideos 独立通道，绝不进入断点续传匹配）。
    // 每次上传入口只查一次未完成视频批次；resume 与新子批一起进入下面同一个串行 chain 执行，绝不并发开两个 /start。
    const videoExecPlans = videos.length
      ? await buildVideoExecPlans(videos, project, fixedBody.date || date || '', {
        resumeVideos: kind === 'daily' && o.resumeVideos !== false,
        pendingVideoBatches: o.pendingVideoBatches,
      })
      : [];
    const jobs = []
      .concat(photoChunks.map((list) => ({ type: 'photo', list })))
      .concat(videoExecPlans.map((vp) => Object.assign({ type: 'video' }, vp)));

    let pSaved = 0, pDup = 0, pRem = 0;
    const pSavedItems = [], pNames = [], pDupNames = [];
    const pBackendFailed = [], pPrepFailed = [], pExtraBatchFail = [], pRunFailed = [];
    let pCancelled = false, pBatchId = '';
    let photoJobIdx = 0;
    const vSubResults = [];
    let stopLaunching = false;
    let skippedJobs = 0, skippedFiles = 0;
    const failedStagedIdsAll = [];
    let notifiedBgPhoto = false;

    let chain = Promise.resolve();
    jobs.forEach((job, jobIdx) => {
      chain = chain.then(async () => {
        if (stopLaunching) {
          skippedJobs += 1;
          skippedFiles += job.list.length;
          return;
        }
        const batchLabel = jobs.length > 1 ? `第 ${jobIdx + 1}/${jobs.length} 批 · ` : '';
        try {
          if (job.type === 'photo') {
            const curPhotoJob = photoJobIdx++;
            const subRes = await runPhotoSubBatch(job.list, {
              kind,
              prefix: jobs.length > 1 ? `${String(prefix || '上传照片')}（第 ${jobIdx + 1}/${jobs.length} 批）` : String(prefix || '上传照片'),
              month: fixedBody.month || '',
              date: fixedBody.date || date || '',
              building: fixedBody.building || '',
              tenant: fixedBody.tenant || '',
              project,
              // extra_failed 只放首个照片子批一次（后端会原样并入该批 result.failed，页面端多重集合去重防重复）
              extra_failed: curPhotoJob === 0 ? rejectedStrings.concat(extraFailedStrings) : [],
              non_image_skip: curPhotoJob === 0 ? nonImageSkipNum : 0,
            }, {
              taskCenter: TC, signal, isCancelled: isFlowCancelled, onPrep, prepKey,
              prefixLabel: String(prefix || '上传照片'), batchLabel, waitOpts: o.waitOpts,
              onTaskStarted: () => {
                if (!notifiedBgPhoto && typeof toast === 'function') {
                  notifiedBgPhoto = true;
                  toast('照片已开始后台入库，进度看左侧底部任务条；你可以切换到其他页面继续操作', false, { duration: 4200 });
                }
              },
            });
            pSaved += Number(subRes.saved) || 0;
            if (Array.isArray(subRes.saved_items)) subRes.saved_items.forEach((it) => pSavedItems.push(it));
            const namesPart = Array.isArray(subRes.names) && subRes.names.length ? subRes.names
              : (Array.isArray(subRes.photos) ? subRes.photos : []);
            namesPart.forEach((n) => pNames.push(n));
            pDup += Number(subRes.duplicates) || 0;
            if (Array.isArray(subRes.duplicate_names)) subRes.duplicate_names.forEach((n) => pDupNames.push(n));
            if (Array.isArray(subRes.backendFailed)) subRes.backendFailed.forEach((s) => pBackendFailed.push(s));
            if (Array.isArray(subRes.prepFailed)) subRes.prepFailed.forEach((s) => pPrepFailed.push(s));
            if (Array.isArray(subRes.extraBatchFail)) subRes.extraBatchFail.forEach((s) => pExtraBatchFail.push(s));
            if (Array.isArray(subRes.run_failed)) subRes.run_failed.forEach((s) => pRunFailed.push(s));
            if (Array.isArray(subRes.failedStagedIds)) subRes.failedStagedIds.forEach((id) => failedStagedIdsAll.push(id));
            pRem += Number(subRes.remaining_pending) || 0;
            pCancelled = pCancelled || !!subRes.cancelled;
            if (!pBatchId && subRes.batch_id) pBatchId = subRes.batch_id;
            // 后端任务被取消或 /start 被拒时，不再盲目连发后续子批
            if (subRes.startBlocked || subRes.backendCancelled || subRes.cancelled) stopLaunching = true;
          } else {
            const vres = await runVideoExecPlan(job, project, fixedBody.date || date || '', {
              taskCenter: TC, signal, isCancelled: isFlowCancelled, onPrep, prepKey,
              prefix: String(prefix || '上传视频'), label: String(prefix || '上传视频'),
              batchLabel, waitOpts: o.waitOpts, onCancel: onCancelPrep,
              videoChunkBytes: o.videoChunkBytes, retryBaseMs: o.retryBaseMs,
            });
            vSubResults.push(vres);
            if (vres.stagingCancelled || vres.backendCancelled || vres.startBlocked) {
              stopLaunching = true;
              if (vres.stagingCancelled) flowCancelled = true;
            }
          }
        } catch (e) {
          // 任一子批异常只记入总账，绝不中断后续子批
          const why = String((e && e.message) || e || '子批处理异常');
          pExtraBatchFail.push(`${batchLabel || '本批'}处理异常：${why}`);
        }
      });
    });

    try {
      await chain;
    } finally {
      if (TC && typeof TC.clearLocalPrep === 'function') TC.clearLocalPrep(prepKey);
      // 剪贴板暂存清理：只清理已全部拷入批次目录的情况；若有 add-staged 失败项尚未拷入，保留原剪贴板暂存防丢字节。
      await cleanOnce(failedStagedIdsAll, failedStagedIdsAll.length > 0);
    }

    if (skippedJobs > 0 || skippedFiles > 0) {
      pExtraBatchFail.push(`后续 ${skippedJobs} 个批次共 ${skippedFiles} 个文件未自动继续上传（${flowCancelled ? '已手动取消剩余' : '为避免与正在运行的任务冲突'}），已处理部分正常保留`);
    }

    const vCombined = combineVideoResults(vSubResults);
    const backendFailedAll = pBackendFailed.concat(vCombined.backendFailed);
    const extraStringsAll = []
      .concat(rejectedStrings)
      .concat(extraFailedStrings)
      .concat(pPrepFailed)
      .concat(vCombined.preFailed)
      .concat(pExtraBatchFail);
    const finalFailed = mergeFailedLists([backendFailedAll], [extraStringsAll]);
    const finalRunFailed = pRunFailed.concat(vCombined.run_failed || []);

    const vOut = {
      videoSaved: vCombined.videoSaved, videoSavedItems: vCombined.videoSavedItems,
      duplicates: vCombined.duplicates, duplicate_names: vCombined.duplicate_names,
      failed: vCombined.backendFailed, run_failed: vCombined.run_failed,
      remaining_pending: vCombined.remaining_pending, cancelled: vCombined.cancelled,
    };
    const pOut = {
      saved: pSaved, saved_items: pSavedItems, names: pNames, photos: pNames.slice(),
      duplicates: pDup, duplicate_names: pDupNames,
      failed: pBackendFailed, run_failed: pRunFailed,
      remaining_pending: pRem, cancelled: pCancelled, batch_id: pBatchId,
    };
    const out = photoTasks.length ? mergeVideoAndPhotoResults(vOut, pOut, []) : wrapVideoOnlyResult(vOut, []);
    out.failed = finalFailed;
    out.failed_count_total = finalFailed.length;
    out.run_failed = finalRunFailed;
    out.skippedUnsupported = nonImageSkipNum;
    out.nonImageSkipped = nonImageSkipNum;
    out.rejected = rejectedAll;
    out.cancelled = !!(flowCancelled || pCancelled || vCombined.cancelled);
    return out;
  }

  // 剪贴板混合粘贴中的视频（源文件已在本地磁盘，凭后端签发的 token 流式直接入库，不拷双份暂存）。
  // 返回按新契约归一：videoSaved/videoSavedItems 放视频，saved/saved_items 恒为照片 0/[]，带失败与取消标记。
  window.uploadDailyClipVideos = async function (videoItems, project, date) {
    const out = emptyUploadResult('');
    if (!Array.isArray(videoItems) || !videoItems.length) return wrapVideoOnlyResult(out);
    const bres = await api('/api/daily/video/begin', {
      project,
      date,
      files: videoItems.map((v) => ({ name: v.name || 'video.mp4', size: Number(v.size) || 0, src_token: v.srcToken || '' })),
    });
    if (!bres || !bres.ok || !bres.data || !bres.data.batch_id) {
      out.failed = [(bres && bres.error) || '创建剪贴板视频入库批次失败'];
      out.error = out.failed[0];
      return wrapVideoOnlyResult(out);
    }
    const batchId = bres.data.batch_id;
    toast(`正在识别剪贴板里的 ${videoItems.length} 个视频，按内容去重入库到每日巡检本页…`, false, { duration: 8000 });
    const sres = await api('/api/daily/video/start', { batch_id: batchId });
    if (!sres || !sres.ok || !sres.data || !sres.data.task) {
      const msg = (sres && sres.error) || '启动剪贴板视频入库失败';
      out.failed = out.failed.concat([msg]);
      toast(msg, true);
      return wrapVideoOnlyResult(out);
    }
    const taskId = sres.data.task;
    const finalResult = await waitTaskSettled(window.TaskCenter, taskId);
    return wrapVideoOnlyResult(Object.assign({}, out, finalResult || {}, { batch_id: batchId }));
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

  // ==================== 5. 图片/视频/文件夹拖拽上传（目录展开 + 断点续传 + 快照隔离落点分发） ====================
  const DROP_DEFAULT_MAX_DEPTH = 16;
  const DROP_DEFAULT_MAX_ENTRIES = 10000;
  const DROP_READ_TIMEOUT_MS = 15000;

  // 同步快照 DataTransfer 的 entries 与 files（必须在 drop 同步体内、任何 await 之前调用！）：
  // 事件派发结束后浏览器会清空 dataTransfer.items，之后再去 webkitGetAsEntry() 会全部拿不到。
  function snapshotDropEntries(dt) {
    const items = Array.from((dt && dt.items) || []);
    const entries = [];
    for (const it of items) {
      if (!it || typeof it.webkitGetAsEntry !== 'function') continue;
      let entry = null;
      try { entry = it.webkitGetAsEntry(); } catch (_) { entry = null; }
      if (entry) entries.push(entry);
    }
    const files = Array.from((dt && dt.files) || []);
    return { entries, files, hasEntries: entries.length > 0, itemCount: items.length };
  }
  window.snapshotDropEntries = snapshotDropEntries;

  // 单次 readEntries 包超时保护（默认 15 秒无回调判超时，防止异常目录把整批 Promise 永久挂死）。
  function readDirBatchOnce(reader, timeoutMs) {
    return new Promise((resolve, reject) => {
      let finished = false;
      const timer = setTimeout(() => {
        if (finished) return;
        finished = true;
        reject(new Error('读取目录超时（' + Math.round(timeoutMs / 1000) + ' 秒无响应）'));
      }, timeoutMs);
      const doneOk = (b) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        resolve(b || []);
      };
      const doneErr = (e) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        reject(e instanceof Error ? e : new Error(String((e && e.message) || e || '目录读取失败')));
      };
      try { reader.readEntries(doneOk, doneErr); } catch (e) { doneErr(e); }
    });
  }

  // 读取一个目录的全部子项：Chromium 每次 readEntries 最多返回 100 条，必须循环读到空数组 [] 才收工！
  // 同时严格执行共享扫描预算 state.seen < maxEntries：超预算立刻停止继续读下一批并置 state.truncated = true。
  // 返回条目数组（纯 entry 数组，调用方通过共享 state.truncated 判断截断）。
  async function readAllDirectoryEntries(dirEntry, opts) {
    const o = opts || {};
    const timeoutMs = Number(o.readTimeoutMs) > 0 ? Number(o.readTimeoutMs) : DROP_READ_TIMEOUT_MS;
    const state = o._state || o.state || { seen: 0, maxEntries: Number(o.maxEntries) > 0 ? Number(o.maxEntries) : DROP_DEFAULT_MAX_ENTRIES, truncated: false };
    if (!Number(state.maxEntries) || state.maxEntries <= 0) state.maxEntries = Number(o.maxEntries) > 0 ? Number(o.maxEntries) : DROP_DEFAULT_MAX_ENTRIES;
    if (typeof state.seen !== 'number') state.seen = 0;
    const reader = dirEntry.createReader();
    const all = [];
    while (state.seen < state.maxEntries && !state.truncated) {
      const batch = await readDirBatchOnce(reader, timeoutMs);
      if (!batch || !batch.length) break; // 必须读到空数组才算读完整个目录
      for (const entry of batch) {
        if (state.seen >= state.maxEntries) {
          state.truncated = true; // 确实有第 maxEntries+1 个条目被挡在预算外，才算截断
          break;
        }
        state.seen += 1;
        all.push(entry);
      }
    }
    // 返回本次预算内已读到的条目（最多 maxEntries 项）；截断只阻止继续读取新目录/新批次，已取回的这些项仍要照常处理
    return all;
  }
  window.readAllDirectoryEntries = readAllDirectoryEntries;

  function readFileEntryOnce(fileEntry, timeoutMs) {
    return new Promise((resolve, reject) => {
      let finished = false;
      const timer = setTimeout(() => {
        if (finished) return;
        finished = true;
        reject(new Error('读取文件超时'));
      }, timeoutMs);
      const doneOk = (f) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        resolve(f || null);
      };
      const doneErr = (e) => {
        if (finished) return;
        finished = true;
        clearTimeout(timer);
        reject(e instanceof Error ? e : new Error(String((e && e.message) || e || '文件读取失败')));
      };
      try { fileEntry.file(doneOk, doneErr); } catch (e) { doneErr(e); }
    });
  }

  function isHiddenOrSystemFileName(name) {
    const s = String(name || '');
    const lower = s.toLowerCase();
    return !s || s.startsWith('.') || lower === 'thumbs.db' || lower === 'desktop.ini';
  }

  // 递归展开拖入快照（带深度/总条目预算护栏、超时保护、隐藏系统文件跳过、空文件夹统计、单目录/单文件失败不连坐）：
  // - 返回的 files 全部是原始 File 对象（绝不改 file、绝不把 fullPath/webkitRelativePath 传给后端，后端只收 file.name）；
  // - 没有 entries（浏览器不支持或普通回退）时直接返回 fallbackFiles.slice()。
  async function expandDroppedEntries(snapshot, fallbackFiles, opts) {
    const o = opts || {};
    const entries = (snapshot && Array.isArray(snapshot.entries)) ? snapshot.entries : [];
    if (!entries.length) {
      const fb = (fallbackFiles && fallbackFiles.length !== undefined) ? Array.from(fallbackFiles)
        : ((snapshot && snapshot.files) ? Array.from(snapshot.files) : []);
      return {
        files: fb,
        scannedFiles: fb.length,
        scannedDirs: 0,
        emptyDirs: [],
        emptyDirsCount: 0,
        emptyDirNames: [],
        skippedHidden: 0,
        truncated: false,
        dirErrors: [],
      };
    }

    const maxDepth = (o.maxDepth !== undefined && o.maxDepth !== null && Number(o.maxDepth) >= 0)
      ? Math.floor(Number(o.maxDepth)) : DROP_DEFAULT_MAX_DEPTH;
    const maxEntries = Number(o.maxEntries) > 0 ? Math.floor(Number(o.maxEntries)) : DROP_DEFAULT_MAX_ENTRIES;
    const readTimeoutMs = Number(o.readTimeoutMs) > 0 ? Number(o.readTimeoutMs) : DROP_READ_TIMEOUT_MS;
    const state = { seen: 0, maxEntries, maxDepth, truncated: false, readTimeoutMs };
    const stats = {
      files: [], scannedFiles: 0, scannedDirs: 0,
      emptyDirsCount: 0, emptyDirNames: [], skippedHidden: 0, dirErrors: [], deepDirsSkipped: 0,
    };

    async function walkEntry(entry, depth) {
      if (!entry) return;
      if (entry.isDirectory) {
        // 预算已耗尽时不再打开任何新子目录读取字节（已取回清单里的文件仍会在上方父循环里照常处理）
        if (state.seen >= maxEntries) { state.truncated = true; return; }
        if (depth > maxDepth) {
          const dn = String(entry.name || '未命名文件夹');
          stats.deepDirsSkipped += 1;
          stats.dirErrors.push(`${dn}：目录层级过深已跳过（超过 ${maxDepth} 层）`);
          return;
        }
        stats.scannedDirs += 1;
        let children = [];
        try {
          children = await readAllDirectoryEntries(entry, { maxEntries, readTimeoutMs, _state: state });
        } catch (e) {
          if (!state.truncated) {
            stats.dirErrors.push(`${entry.name || '未命名文件夹'}：目录读取失败（${String((e && e.message) || e || '未知错误')}）`);
          }
          return;
        }
        const filesBefore = stats.files.length;
        let skippedChildDirByBudget = false;
        for (const child of children) {
          if (!child) continue;
          if (child.isDirectory && state.seen >= maxEntries) {
            state.truncated = true;
            skippedChildDirByBudget = true;
            continue;
          }
          await walkEntry(child, depth + 1);
        }
        // 目录及其子树在被完整扫描且没有文件落入 files（纯空目录或只有隐藏/系统文件）→ 记入空目录统计
        if (!skippedChildDirByBudget && stats.files.length === filesBefore) {
          stats.emptyDirsCount += 1;
          if (stats.emptyDirNames.length < 50) stats.emptyDirNames.push(String(entry.name || '未命名文件夹'));
        }
        return;
      }
      if (entry.isFile) {
        let file = null;
        try {
          file = await readFileEntryOnce(entry, readTimeoutMs);
        } catch (e) {
          stats.dirErrors.push(`${entry.name || '未命名文件'}：读取文件失败（${String((e && e.message) || e || '未知错误')}）`);
          return;
        }
        if (!file) return;
        stats.scannedFiles += 1;
        const fname = String(file.name || entry.name || '');
        if (isHiddenOrSystemFileName(fname)) {
          stats.skippedHidden += 1;
          return;
        }
        stats.files.push(file); // 只传 File 原对象（后端只取 file.name，绝不传路径）
      }
    }

    for (const topEntry of entries) {
      if (topEntry && topEntry.isDirectory && state.seen >= maxEntries) { state.truncated = true; break; }
      await walkEntry(topEntry, 1);
    }

    return {
      files: stats.files,
      scannedFiles: stats.scannedFiles,
      scannedDirs: stats.scannedDirs,
      emptyDirsCount: stats.emptyDirsCount,
      emptyDirNames: stats.emptyDirNames.slice(),
      emptyDirs: stats.emptyDirNames.slice(),
      skippedHidden: stats.skippedHidden,
      truncated: !!state.truncated,
      dirErrors: stats.dirErrors.slice(),
      deepDirsSkipped: stats.deepDirsSkipped,
    };
  }
  window.expandDroppedEntries = expandDroppedEntries;

  function notifyDropSummary(r, undoSpec) {
    const fn = (typeof window !== 'undefined' && typeof window.notifyUploadResultSummary === 'function')
      ? window.notifyUploadResultSummary
      : (typeof notifyUploadResultSummary === 'function' ? notifyUploadResultSummary : null);
    if (fn) {
      try { fn(r, undoSpec); } catch (e) {
        if (typeof toast === 'function') toast((e && e.message) || '汇总提示失败', true);
      }
    }
  }

  function appendDropFolderMetaToast(metaInfo) {
    const m = metaInfo || {};
    const emptyN = Number(m.emptyDirsCount) || 0;
    const hiddenN = Number(m.skippedHidden) || 0;
    const errs = Array.isArray(m.dirErrors) ? m.dirErrors : [];
    const truncated = !!m.truncated;
    if (!emptyN && !hiddenN && !truncated && !errs.length) return;
    const parts = [];
    if (emptyN) parts.push(`跳过空文件夹 ${emptyN} 个`);
    if (hiddenN) parts.push(`系统/隐藏文件跳过 ${hiddenN} 个`);
    if (truncated) {
      const cap = Number(m.maxEntries) > 0 ? Number(m.maxEntries) : DROP_DEFAULT_MAX_ENTRIES;
      parts.push(`文件夹过大，本次先处理前 ${cap} 项，请分批拖入剩余文件`);
    }
    if (errs.length) parts.push(`有 ${errs.length} 个目录读取失败或文件读取失败`);
    const opts = { duration: 6500, key: 'drop-folder-meta' };
    if (errs.length && typeof window !== 'undefined' && typeof window.showUploadFailReasonsDialog === 'function') {
      opts.actions = [{ label: '查看读取异常', onClick: () => window.showUploadFailReasonsDialog(errs) }];
    }
    try { toast('文件夹读取补充：' + parts.join('；'), false, opts); } catch (_) {}
  }

  // 上传完成后或撤销照片后，只刷新对应落点的照片墙 DOM（绝不重绘表单输入与问题项标签），不弹汇总 toast。
  async function refreshDropTargetDomSafe(zone, ctxSnap) {
    const ctx = ctxSnap || {};
    if (typeof window !== 'undefined' && typeof window.refreshDropTargetPhotosDom === 'function') {
      try { await window.refreshDropTargetPhotosDom(zone, ctx); } catch (_) {}
      return;
    }
    // 无 app.js 刷新助手（如纯 runners 沙箱）时的兜底安全刷新：全部带当前上下文快照核对
    try {
      if (zone === 'daily') {
        const curD = (typeof D !== 'undefined') ? D : null;
        if (typeof invalidateDailyVideoCovers === 'function') { try { invalidateDailyVideoCovers(); } catch (_) {} }
        if (typeof S !== 'undefined' && S && S.page === 'daily' && S.project === ctx.project
          && curD && String(curD.date) === String(ctx.date) && typeof reloadDailyKeep === 'function') {
          await reloadDailyKeep();
        }
      } else if (zone === 'fire') {
        if (typeof S !== 'undefined' && S && S.page === 'fire' && S.project === ctx.project && S.month === ctx.month
          && S.editing && S.editing.building === ctx.building
          && typeof window !== 'undefined' && typeof window._fireEditorPhotoRefresh === 'function' && window._fireEditorPhotoRefresh) {
          await window._fireEditorPhotoRefresh();
        }
      } else if (zone === 'tenant') {
        const root = (typeof document !== 'undefined' && document.getElementById) ? document.getElementById('teEditorRoot') : null;
        const mask = (typeof document !== 'undefined' && document.getElementById) ? document.getElementById('modalMask') : null;
        const rootAttr = (k, a) => root ? ((root.dataset && root.dataset[k] !== undefined) ? root.dataset[k] : (root.getAttribute ? root.getAttribute(a) : '')) : '';
        const modalOpen = !!(mask && !mask.classList.contains('hidden'));
        if (modalOpen && root && rootAttr('ownerProject', 'data-owner-project') === ctx.project
          && rootAttr('ownerMonth', 'data-owner-month') === ctx.month
          && rootAttr('ownerTenant', 'data-owner-tenant') === ctx.tenant
          && typeof window !== 'undefined' && typeof window._tenantEditorPhotoRefresh === 'function' && window._tenantEditorPhotoRefresh) {
          window._tenantEditorPhotoRefresh(); // app.js 已重构为只刷 #tePhotoWrap，不动 #teProblemList
        }
      }
    } catch (_) {}
  }
  window.refreshDropTargetDomSafe = refreshDropTargetDomSafe;

  // 统一落点上传分发入口（zone: 'daily' | 'fire' | 'tenant'）：
  // - ctxSnap 是 drop 瞬间锁死的目标上下文 { project, month, date, building, tenant, label }，后续切页/关窗都不会传错地方；
  // - 分类预检由 uploadPhotosWithProgressImpl 内部统一做一次（绝不重复分类导致 rejected 算两遍），allFiles 原样传入；
  // - 空文件夹 / 全部预检拒绝时不创建任何后端 /begin 批次；文件夹统计在汇总后追加一条轻量说明。
  async function startZoneDropUpload(zone, ctxSnap, files, metaInfo) {
    const ctx = ctxSnap || {};
    const m = metaInfo || {};
    const allFiles = Array.from(files || []);
    const zoneKind = (zone === 'fire' || zone === 'tenant' || zone === 'daily') ? zone : '';
    if (!zoneKind) {
      toast('当前落点不支持照片/视频上传（本次未上传）', true, { duration: 4500, key: 'drop-bad-zone' });
      return Object.assign(emptyUploadResult('当前落点不支持上传'), { empty: true });
    }

    // 快照关键身份字段校验（防止上下文残缺时静默传错目标）
    const project = String(ctx.project || '');
    const month = String(ctx.month || '');
    const date = String(ctx.date || '');
    const building = String(ctx.building || '');
    const tenant = String(ctx.tenant || '');
    if (!project || (zoneKind === 'daily' && !date) || (zoneKind === 'fire' && (!month || !building)) || (zoneKind === 'tenant' && (!month || !tenant))) {
      let why = '未识别到目标项目信息，请刷新页面后重试';
      if (zoneKind === 'daily') why = '未识别到当前巡检日期或项目，请回到每日消防巡检页确认日期后再拖入（本次未上传）';
      else if (zoneKind === 'fire') why = '未识别到当前楼栋或月份，请重新进入该楼栋实测编辑页后再拖入（本次未上传）';
      else if (zoneKind === 'tenant') why = '未识别到承租单位或月份，请重新打开该承租单位编辑弹窗后再拖入（本次未上传）';
      toast(why, true, { duration: 5500, key: 'drop-missing-ctx' });
      return Object.assign(emptyUploadResult(why), { empty: true });
    }

    const endpoint = zoneKind === 'daily' ? '/api/daily/photo/upload'
      : (zoneKind === 'fire' ? '/api/photo/upload' : '/api/tenant/photo/upload');
    const buildBody = (extra) => {
      const base = zoneKind === 'daily'
        ? { project: ctx.project, date: ctx.date }
        : (zoneKind === 'fire'
          ? { project: ctx.project, month: ctx.month, building: ctx.building }
          : { project: ctx.project, month: ctx.month, tenant: ctx.tenant });
      return Object.assign(base, extra || {});
    };
    const undoSpec = zoneKind === 'daily'
      ? {
        endpoint: '/api/daily/photo/delete', isDaily: true,
        makeBaseBody: () => ({ project: ctx.project, date: ctx.date }),
        onAfterUndo: async () => { await refreshDropTargetDomSafe('daily', ctx); },
      }
      : (zoneKind === 'fire'
        ? {
          endpoint: '/api/photo/delete', isDaily: false,
          makeBaseBody: () => ({ project: ctx.project, month: ctx.month, building: ctx.building }),
          onAfterUndo: async () => { await refreshDropTargetDomSafe('fire', ctx); },
        }
        : {
          endpoint: '/api/tenant/photo/delete', isDaily: false,
          makeBaseBody: () => ({ project: ctx.project, month: ctx.month, tenant: ctx.tenant }),
          onAfterUndo: async () => { await refreshDropTargetDomSafe('tenant', ctx); },
        });

    // 空文件夹 / 展开后 0 个文件：不发任何 /begin 请求
    if (!allFiles.length) {
      let msg = '拖入的文件夹是空的（没有发现任何文件），本次未上传';
      const extras = [];
      if (Number(m.skippedHidden) > 0) extras.push(`已自动跳过系统/隐藏文件 ${Number(m.skippedHidden)} 个`);
      if (Array.isArray(m.dirErrors) && m.dirErrors.length) extras.push(`另有 ${m.dirErrors.length} 个目录/文件读取失败`);
      if (m.truncated) extras.push('目录过大已触发扫描上限');
      if (extras.length) msg += '（' + extras.join('；') + '）';
      toast(msg, true, { duration: 6000, key: 'drop-empty-folder' });
      return Object.assign(emptyUploadResult(''), { empty: true, dropEmptyFolder: true });
    }

    const cls = classifyUploadFiles(allFiles, zoneKind);
    // 全部预检不合格：不建任何 /begin 批次，直接复用汇总提示列出具体「文件名：原因」+「查看原因」明细弹层
    if (!cls.photos.length && !cls.videos.length) {
      const failed = cls.rejected.map((x) => `${x.name}：${x.reason}`);
      const r = Object.assign(emptyUploadResult(''), {
        saved: 0, videoSaved: 0, saved_items: [], names: [], photos: [],
        duplicates: 0, failed, failed_count_total: failed.length, run_failed: [],
        rejected: cls.rejected.slice(), nonImageSkipped: 0, skippedUnsupported: cls.skippedUnsupported || 0,
        empty: false, allRejected: true,
      });
      notifyDropSummary(r, undoSpec);
      appendDropFolderMetaToast(m);
      return r;
    }

    // 设计文档 5.2：总照片数 >5000 张先给一个可取消的轻确认，普通几十几百张松手即传零打扰
    if (cls.photos.length > 5000 && typeof askConfirm === 'function') {
      const ok = await askConfirm(`检测到 ${cls.photos.length} 张照片，将分批在后台上传，确定开始？`, { okText: '开始上传' });
      if (!ok) {
        toast('已取消本次拖拽上传，未开始暂存（文件未上传）', false, { duration: 4500 });
        return Object.assign(emptyUploadResult(''), { empty: true, cancelled: true, userDeclined: true });
      }
    }

    const labelTarget = zoneKind === 'daily' ? `每日巡检（${date}）`
      : (zoneKind === 'fire' ? `「${building}」实测` : `承租「${tenant}」`);
    const prefix = `拖拽上传到${labelTarget}`;
    const uploadFn = (typeof window !== 'undefined' && typeof window.uploadPhotosWithProgress === 'function')
      ? window.uploadPhotosWithProgress : uploadPhotosWithProgressImpl;
    let r = null;
    try {
      r = await uploadFn(prefix, allFiles, endpoint, buildBody, { actionLabel: '上传' });
    } catch (e) {
      const why = String((e && e.message) || e || '上传异常中断');
      r = Object.assign(emptyUploadResult(why), { failed: [why], failed_count_total: 1 });
    }
    if (!r) r = emptyUploadResult('上传未返回结果');
    r.dropFolderMeta = {
      emptyDirsCount: Number(m.emptyDirsCount) || 0,
      skippedHidden: Number(m.skippedHidden) || 0,
      truncated: !!m.truncated,
      dirErrors: Array.isArray(m.dirErrors) ? m.dirErrors.slice() : [],
    };
    await refreshDropTargetDomSafe(zoneKind, ctx);
    notifyDropSummary(r, undoSpec);
    appendDropFolderMetaToast(m);
    return r;
  }
  window.startZoneDropUpload = startZoneDropUpload;

  // drop 异步后续流程：entries 已在 drop 同步体内抓好快照，这里再安全递归展开目录 → 走统一落点上传分发。
  async function handleDropForZone(zone, ctxSnap, entriesSnapshot, fallbackFiles, opts) {
    const snap = entriesSnapshot || { entries: [], files: Array.from(fallbackFiles || []) };
    const hasDir = Array.isArray(snap.entries) && snap.entries.some((e) => e && e.isDirectory);
    let readingToastEl = null;
    if (hasDir) {
      try { readingToastEl = toast('正在读取拖入的文件夹，展开文件清单…', false, { duration: 30000, key: 'drop-folder-reading' }); } catch (_) {}
    }
    let expanded = null;
    try {
      expanded = await expandDroppedEntries(snap, fallbackFiles, opts || {});
    } catch (e) {
      // 极端兜底（expandDroppedEntries 内部已逐目录捕获）：仍用普通文件回退继续上传能读到的部分
      expanded = { files: Array.from(fallbackFiles || snap.files || []), emptyDirsCount: 0, skippedHidden: 0, truncated: false, dirErrors: [`文件夹展开异常：${(e && e.message) || e}`] };
    } finally {
      if (readingToastEl) {
        try {
          if (readingToastEl.parentNode) readingToastEl.parentNode.removeChild(readingToastEl);
          else if (typeof readingToastEl.remove === 'function') readingToastEl.remove();
          if (typeof document !== 'undefined' && document.getElementById) {
            const tc = document.getElementById('toast');
            if (tc && tc.querySelector && !tc.querySelector('.toast-item')) tc.classList.add('hidden');
          }
        } catch (_) {}
      }
    }
    const metaInfo = {
      emptyDirsCount: Number(expanded.emptyDirsCount) || 0,
      skippedHidden: Number(expanded.skippedHidden) || 0,
      truncated: !!expanded.truncated,
      dirErrors: Array.isArray(expanded.dirErrors) ? expanded.dirErrors : [],
      maxEntries: (opts && Number(opts.maxEntries) > 0) ? Number(opts.maxEntries) : DROP_DEFAULT_MAX_ENTRIES,
    };
    return startZoneDropUpload(zone, ctxSnap || {}, expanded.files || [], metaInfo);
  }
  window.handleDropForZone = handleDropForZone;
  window.handleDroppedPayload = handleDropForZone;
})();
