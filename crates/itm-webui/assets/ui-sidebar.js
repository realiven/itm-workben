/* 侧边栏重构配套：弹性滚动分组折叠、场所码图标化、缩放复位、版本号紧凑/原位进度渲染、任务汇总条入口。
   本文件在 app.js 之后同步加载（DOM 静态元素已在文档内），顶层只绑定事件与覆盖函数，不立即发请求。 */
(function () {
  'use strict';

  // ---- 1. 导航分组折叠（记忆状态；未来新增分组只需复用相同结构） ----
  const navToggle = document.getElementById('navGroupToggle');
  const navBody = document.getElementById('navGroupWork');
  const navCaret = document.getElementById('navGroupCaret');
  function applyNavCollapsed(collapsed) {
    if (!navBody || !navCaret) return;
    navBody.classList.toggle('collapsed', !!collapsed);
    navCaret.classList.toggle('collapsed', !!collapsed);
    if (navToggle) navToggle.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
  }
  try { applyNavCollapsed(localStorage.getItem('itm_nav_work_collapsed') === '1'); } catch (_) { applyNavCollapsed(false); }
  function toggleNavGroup() {
    const next = !(navBody && navBody.classList.contains('collapsed'));
    applyNavCollapsed(next);
    try { localStorage.setItem('itm_nav_work_collapsed', next ? '1' : '0'); } catch (_) {}
  }
  if (navToggle) {
    navToggle.onclick = toggleNavGroup;
    navToggle.onkeydown = (ev) => {
      if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); toggleNavGroup(); }
    };
  }

  // ---- 2. 任务汇总条与独立浮层基础事件 ----
  const summaryBar = document.getElementById('taskSummaryBar');
  if (summaryBar) {
    summaryBar.onclick = () => {
      if (typeof window.openTaskCenterModal === 'function') window.openTaskCenterModal();
    };
  }
  const tcMask = document.getElementById('taskDetailMask');
  if (tcMask) {
    tcMask.addEventListener('mousedown', (e) => {
      // 只有直接在半透明背景上按下才算点遮罩关闭，拖拽选中文字滑出去不误关。
      if (e.target === tcMask && typeof window.closeTaskCenterModal === 'function') {
        window.closeTaskCenterModal();
      }
    });
  }

  // ---- 3. 场所码：只显示一个小图标按钮，点击弹大图（不常驻占侧边栏大块高度） ----
  window.updateSidebarQr = function () {
    const btn = document.getElementById('sidebarQrBtn');
    if (!btn) return;
    const proj = (typeof S !== 'undefined' && S && S.project) ? S.project : '';
    const show = /亳州学院/.test(String(proj || ''));
    btn.classList.toggle('hidden', !show);
    if (!btn._bound) {
      btn._bound = true;
      btn.onclick = () => {
        showModal(`<h3>消防安全场所码</h3>
          <div style="text-align:center"><img src="/project-qr.png" alt="亳州学院消防安全场所码" style="display:block;margin:0 auto;max-width:100%;max-height:calc(84vh - 170px);width:auto;height:auto;border-radius:8px"></div>
          <div class="muted" style="margin-top:14px;text-align:center;font-size:13px;font-weight:600;letter-spacing:.5px;color:var(--text-2)">消防安全场所码·亳州学院</div>
          <div class="toolbar" style="margin-top:14px"><div class="spacer"></div>
            <button type="button" class="btn" id="qrClose">关闭</button></div>`, { dismissable: true });
        const c = document.getElementById('qrClose');
        if (c) c.onclick = closeModal;
      };
    }
  };
  if (typeof S !== 'undefined') window.updateSidebarQr();

  // ---- 4. 界面缩放复位小按钮：非 100% 时出现在版本行右侧，点一下恢复 100% ----
  const zoomBtn = document.getElementById('zoomResetBtn');
  function syncZoomResetBtn(level) {
    if (!zoomBtn) return;
    const pct = Math.round(Number(level || 1) * 100);
    zoomBtn.textContent = pct + '%';
    zoomBtn.classList.toggle('hidden', pct === 100);
  }
  if (zoomBtn) zoomBtn.onclick = () => { applyZoom(1, true); };
  if (typeof applyZoom === 'function') {
    const origApplyZoom = applyZoom;
    applyZoom = function (level, show) {
      origApplyZoom(level, show);
      const pct = Math.round(Number(level || 1) * 100);
      const hint = document.getElementById('zoomHint');
      if (hint) hint.textContent = `本机运行 · 数据在本机 · 缩放 ${pct}%（按住 Ctrl 滚轮缩放，点此按钮恢复 100%）`;
      syncZoomResetBtn(pct / 100);
    };
  }

  // ---- 5. 版本号紧凑行 + 原位更新进度（下载时版本行本身就是进度条） ----
  window._itmCurrentVer = window._itmCurrentVer || '';
  window.renderVersionBoxBase = function () {
    const box = document.getElementById('versionText');
    if (!box) return;
    box.classList.remove('is-updating');
    box.onclick = null;
    box.style.cursor = '';
    box.title = '';
    box.innerHTML = `版本 <span id="verNum">${esc(window._itmCurrentVer || '…')}</span> · <button class="link-btn" id="checkUpdateBtn" type="button">检查更新</button>`;
    const b = document.getElementById('checkUpdateBtn');
    if (b) b.onclick = (ev) => { ev.stopPropagation(); checkUpdate(true); };
  };
  window.renderVersionBoxUpdating = function (st) {
    const box = document.getElementById('versionText');
    if (!box || !st) return;
    const pct = Math.max(0, Math.min(100, Math.round(Number(st.percent) || 0)));
    const phase = st.phase || '正在更新…';
    box.classList.add('is-updating');
    box.innerHTML = `<div style="display:flex;justify-content:space-between;gap:6px"><span style="overflow:hidden;text-overflow:ellipsis">${esc(phase)}</span><b>${pct}%</b></div><span class="ver-mini-track"><i style="width:${pct}%"></i></span>`;
    box.title = '正在后台更新，点击查看详情（切页面不中断）';
    box.style.cursor = 'pointer';
    box.onclick = () => {
      if (typeof window.openUpdateDetailModal === 'function') window.openUpdateDetailModal();
    };
  };
  window.initVersionBox = function () {
    window.renderVersionBoxBase();
    fetch('/api/version', { headers: { 'X-Session': sessionToken() } })
      .then((r) => r.json())
      .then((j) => {
        if (j && j.data && j.data.current) {
          window._itmCurrentVer = j.data.current;
          const n = document.getElementById('verNum');
          if (n && !document.getElementById('versionText').classList.contains('is-updating')) {
            n.textContent = j.data.current;
          }
        }
      })
      .catch(() => {});
  };

  window.syncZoomResetBtn = syncZoomResetBtn;
})();
