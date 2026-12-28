/* 从每日巡检选照片关联到实测 / 承租月检（独立浮层 #dailyLinkMask，绝不顶掉 #modalBox 里的业务表单）。
   业务语义：关联 = 后端把选中照片按原字节落入目标楼栋/单位本月照片目录（哈希不变），
   每日巡检里原照片保留且按哈希合并为同一张卡（标齐来源）；报告、台账、照片包与双机同步自动生效。 */
(function () {
  'use strict';

  const MAX_LINK_ITEMS = 2000;
  const BATCH_RENDER = 60;
  let P = null; // 当前打开的浮层状态（单例）

  function localTodayStr() {
    const d = new Date();
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
  }

  function validDateStr(s) {
    return typeof s === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(s);
  }

  function shiftDate(dateStr, delta) {
    try { return typeof dailyShiftDate === 'function' ? dailyShiftDate(dateStr, delta) : dateStr; } catch (_) { return dateStr; }
  }

  function isPickerOpen() {
    const m = document.getElementById('dailyLinkMask');
    return !!(P && m && !m.classList.contains('hidden'));
  }
  window.isDailyLinkPickerOpen = isPickerOpen;

  /** 选哪个物理位置的源文件去关联：优先每日巡检本页直传原件（最稳定，不随某楼栋删图而消失），否则第一个来源。 */
  function pickSourceRel(it) {
    const list = (it && it.sources) || [];
    const local = list.find((s) => s.kind === 'local');
    if (local && local.rel) return local.rel;
    if (list[0] && list[0].rel) return list[0].rel;
    return (it && it.rel) || '';
  }

  function sourceTagsHtml(it) {
    const list = (it && it.sources) || [];
    const tags = list.slice(0, 2).map((s) => {
      const txt = s.kind === 'local' ? '本页' : (s.kind === 'fire' ? `实测·${s.target || ''}` : `月检·${s.target || ''}`);
      return `<span class="dl-src-tag ${s.kind === 'local' ? 'is-local' : ''}" title="${esc(s.label)}${s.target ? '（' + esc(s.target) + '）' : ''}">${esc(txt)}</span>`;
    });
    if (list.length > 2) tags.push(`<span class="dl-src-tag" title="还有 ${list.length - 2} 个来源">+${list.length - 2}</span>`);
    return tags.join('');
  }

  function openDailyLinkPicker(opts) {
    const o = opts || {};
    if (o.kind !== 'fire' && o.kind !== 'tenant') {
      toast('关联目标类型不正确', true);
      return;
    }
    const targetName = (o.kind === 'fire' ? o.building : o.tenant) || o.targetLabel || '';
    if (!o.project || !o.month || !targetName) {
      toast('请先确定项目、月份和楼栋/单位', true);
      return;
    }
    closePicker(true);

    const defDate = validDateStr(o.defaultDate) ? o.defaultDate : localTodayStr();
    P = {
      kind: o.kind,
      project: o.project,
      month: o.month,
      building: o.building || '',
      tenant: o.tenant || '',
      targetLabel: o.targetLabel || targetName,
      defaultDate: defDate,
      date: defDate,
      items: [],
      counts: { all: 0, local: 0, fire: 0, tenant: 0 },
      days: [],
      loaded: false,
      loading: false,
      error: '',
      seq: 0,
      source: 'all',
      relFilter: 'all',
      kw: '',
      selected: new Map(), // hash -> { hash, name, rel, date }
      renderLimit: BATCH_RENDER,
      viewIdx: -1,
      preselectSet: new Set(Array.isArray(o.preselectRels) ? o.preselectRels : []),
      preselectHashes: new Set(Array.isArray(o.preselectHashes) ? o.preselectHashes : []),
      returnFocus: document.activeElement,
      closed: false,
    };

    const mask = document.getElementById('dailyLinkMask');
    mask.innerHTML = `
      <div class="dl-card" role="dialog" aria-modal="true" aria-label="从每日巡检选择照片">
        <div class="dl-head">
          <div class="dl-head-main">
            <h3 id="dlTitle">🗂️ 从每日巡检选照片 → ${P.kind === 'fire' ? '实测' : '承租月检'}：${esc(P.targetLabel)}（${esc(P.month)}）</h3>
            <div class="dl-sub">勾选的照片会归入该项现场照片（报告 / 台账 / 照片包自动带上）；每日巡检里的原照片保留。点卡片勾选，点右上角 🔍 看大图。</div>
          </div>
          <button type="button" class="dl-close-x" id="dlCloseX" title="关闭（Esc）" aria-label="关闭">×</button>
        </div>
        <div class="dl-toolbar">
          <div class="dl-tb-row">
            <span class="dl-lbl">照片日期</span>
            <button type="button" class="btn sm" id="dlPrevD" title="前一天">◀</button>
            <input type="date" class="inp dl-date-inp" id="dlDate" value="${esc(P.date)}">
            <button type="button" class="btn sm" id="dlNextD" title="后一天">▶</button>
            <button type="button" class="btn sm" id="dlBackDef" title="回到本次录入表单的日期">回到录入日期</button>
            <span class="dl-lbl" id="dlDayCountInfo"></span>
          </div>
          <div class="dl-days-strip" id="dlDayStrip"></div>
          <div class="dl-tb-row">
            <span class="dl-lbl">来源</span>
            <span id="dlSourceChips" style="display:inline-flex;gap:6px;flex-wrap:wrap"></span>
            <span class="dl-sep"></span>
            <span class="dl-lbl">关联状态</span>
            <span id="dlRelChips" style="display:inline-flex;gap:6px;flex-wrap:wrap"></span>
            <span class="dl-sep"></span>
            <input type="search" class="dl-search" id="dlSearch" placeholder="搜文件名 / 楼栋 / 单位…" autocomplete="off">
            <button type="button" class="btn sm" id="dlSelectAllBtn">全选未关联</button>
          </div>
        </div>
        <div class="dl-body" id="dlBody"><div class="dl-empty">正在读取每日巡检照片…</div></div>
        <div class="dl-foot" id="dlFoot">
          <div class="dl-foot-sum" id="dlFootSum">已选 0 张</div>
          <button type="button" class="btn sm" id="dlClearBtn">清空已选</button>
          <button type="button" class="btn" id="dlCancelBtn">取消</button>
          <button type="button" class="btn primary" id="dlSubmitBtn" disabled>关联所选照片</button>
        </div>
        <div class="dl-foot" id="dlStageFoot" style="display:none">
          <div class="dl-foot-sum" id="dlStageSum"></div>
          <button type="button" class="btn" id="dlStageToggleBtn">勾选这张</button>
          <button type="button" class="btn primary" id="dlStageBackBtn">← 返回照片列表</button>
        </div>
      </div>`;
    mask.classList.remove('hidden');

    document.addEventListener('keydown', onKeyDownCapture, true);
    document.addEventListener('paste', onPasteCapture, true);

    mask.querySelector('#dlCloseX').onclick = () => closePicker();
    mask.querySelector('#dlCancelBtn').onclick = () => closePicker();
    mask.querySelector('#dlPrevD').onclick = () => changeDate(shiftDate(P.date, -1));
    mask.querySelector('#dlNextD').onclick = () => changeDate(shiftDate(P.date, 1));
    mask.querySelector('#dlBackDef').onclick = () => changeDate(P.defaultDate);
    mask.querySelector('#dlDate').onchange = (e) => {
      const v = String(e.target.value || '').trim();
      if (validDateStr(v)) changeDate(v);
    };
    // 搜索框只局部刷新网格，绝不重建 toolbar，保证连续打字不失焦。
    mask.querySelector('#dlSearch').oninput = (e) => {
      P.kw = String(e.target.value || '');
      P.renderLimit = BATCH_RENDER;
      P.viewIdx = -1;
      renderBody();
      renderSelectAllBtn();
    };
    mask.querySelector('#dlSelectAllBtn').onclick = onSelectAllBtn;
    mask.querySelector('#dlClearBtn').onclick = () => {
      P.selected.clear();
      renderBody();
      renderFooter();
      renderSelectAllBtn();
    };
    mask.querySelector('#dlSubmitBtn').onclick = submitLink;
    mask.querySelector('#dlStageToggleBtn').onclick = () => stageToggleCurrent();
    mask.querySelector('#dlStageBackBtn').onclick = () => exitStage();

    renderToolbar();
    renderFooter();
    loadDate(P.date);
  }
  window.openDailyLinkPicker = openDailyLinkPicker;

  function closePicker(force) {
    if (!P) return;
    // 用户主动关闭（× / 取消 / 网格 Esc）且已有勾选时，二次确认防误丢跨天挑选结果；
    // 确认框开着期间本选择器保持不关，放弃确认框后原样继续挑选。
    if (!force && P.selected.size > 0) {
      if (P.confirmingClose) return;
      P.confirmingClose = true;
      const n = P.selected.size;
      askConfirm(`已勾选 ${n} 张照片尚未关联，确定放弃本次选择并关闭吗？`, {
        title: '放弃已勾选的照片？', okText: '放弃并关闭', cancelText: '继续选择',
      }).then((ok) => {
        if (!P) return;
        P.confirmingClose = false;
        if (ok) closePicker(true);
      }).catch(() => { if (P) P.confirmingClose = false; });
      return;
    }
    const retFocus = P.returnFocus;
    P.closed = true;
    P.seq += 1;
    P = null;
    document.removeEventListener('keydown', onKeyDownCapture, true);
    document.removeEventListener('paste', onPasteCapture, true);
    const mask = document.getElementById('dailyLinkMask');
    if (mask) {
      mask.classList.add('hidden');
      mask.innerHTML = '';
    }
    if (retFocus && typeof retFocus.focus === 'function') {
      try { retFocus.focus(); } catch (_) { /* 元素可能已重绘 */ }
    }
  }
  window.closeDailyLinkPicker = closePicker;

  async function loadDate(date) {
    if (!P || P.closed) return;
    if (!validDateStr(date)) return;
    P.date = date;
    P.viewIdx = -1;
    P.renderLimit = BATCH_RENDER;
    P.loading = true;
    P.error = '';
    P.loaded = false;
    const seq = ++P.seq;
    renderToolbar();
    renderBody();

    const q = new URLSearchParams({
      project: P.project,
      date: date,
      source: 'all',
      month: date.slice(0, 7),
      link_kind: P.kind,
      link_month: P.month,
      building: P.building || '',
      tenant: P.tenant || '',
    });
    const res = await api('/api/daily/photos?' + q.toString());
    if (!P || P.closed || seq !== P.seq) return;
    P.loading = false;
    if (!res || !res.ok || !res.data) {
      P.error = (res && res.error) || '读取每日巡检照片失败';
      P.items = [];
      renderBody();
      renderToolbar();
      return;
    }
    const d = res.data;
    P.items = Array.isArray(d.items) ? d.items : [];
    P.counts = d.counts || { all: P.items.length, local: 0, fire: 0, tenant: 0 };
    P.days = Array.isArray(d.days) ? d.days : [];
    P.loaded = true;

    // 预选命中：匹配 rel（或其任一来源 rel）且尚未关联的项自动勾选，命中后从待预选集合移除。
    if (P.preselectSet.size || P.preselectHashes.size) {
      for (const it of P.items) {
        if (it.linked) continue;
        const rels = [it.rel, ...(it.sources || []).map((s) => s.rel)];
        const hitRel = rels.some((r) => r && P.preselectSet.has(r));
        const hitHash = it.hash && P.preselectHashes.has(it.hash);
        if (hitRel || hitHash) {
          P.selected.set(it.hash, { hash: it.hash, name: it.name, rel: pickSourceRel(it), date: P.date });
          rels.forEach((r) => r && P.preselectSet.delete(r));
          if (it.hash) P.preselectHashes.delete(it.hash);
        }
      }
    }
    renderToolbar();
    renderBody();
    renderFooter();
  }

  function changeDate(date) {
    if (!P || !validDateStr(date) || date === P.date) return;
    loadDate(date);
  }

  function filteredItems() {
    if (!P) return [];
    const kw = String(P.kw || '').trim();
    return (P.items || []).filter((it) => {
      const list = it.sources || [];
      if (P.source !== 'all' && !list.some((s) => s.kind === P.source)) return false;
      if (P.relFilter === 'unlinked' && it.linked) return false;
      if (kw) {
        const hay = [it.name || ''].concat(list.map((s) => `${s.label} ${s.target || ''} ${s.name || ''}`)).join(' ');
        if (typeof textSearchMatch === 'function' ? !textSearchMatch(hay, kw) : hay.indexOf(kw) < 0) return false;
      }
      return true;
    });
  }

  function renderToolbar() {
    if (!P || P.closed) return;
    const mask = document.getElementById('dailyLinkMask');
    if (!mask) return;
    const dateInp = mask.querySelector('#dlDate');
    if (dateInp && document.activeElement !== dateInp) dateInp.value = P.date;
    const backBtn = mask.querySelector('#dlBackDef');
    if (backBtn) backBtn.style.display = P.date !== P.defaultDate ? '' : 'none';
    const info = mask.querySelector('#dlDayCountInfo');
    if (info) {
      info.textContent = P.loading ? '正在读取…' : (P.loaded ? `当天去重后 ${P.counts.all || 0} 张` : '');
    }

    // 当月有照片的日期速览胶囊：一眼看到哪几天拍了照片，点击直达，不用一天一天翻。
    const strip = mask.querySelector('#dlDayStrip');
    if (strip) {
      const dayMonth = P.date.slice(0, 7);
      const pills = (P.days || []).filter((d) => String(d.date || '').startsWith(dayMonth) && (Number(d.count) > 0 || d.date === P.date));
      if (pills.length) {
        strip.style.display = '';
        const html = `<span class="dl-lbl">${esc(dayMonth)} 有照片日期</span>` + pills.map((d) => {
          const dayNum = Number(String(d.date).slice(8, 10));
          return `<button type="button" class="dl-day-pill ${d.date === P.date ? 'is-on' : ''}" data-dl-day="${esc(d.date)}">${dayNum}日<span>${Number(d.count) || 0}张</span></button>`;
        }).join('');
        if (strip._lastHtml !== html) {
          strip.innerHTML = html;
          strip._lastHtml = html;
          strip.querySelectorAll('[data-dl-day]').forEach((b) => {
            b.onclick = () => changeDate(b.getAttribute('data-dl-day'));
          });
        }
      } else {
        strip.style.display = P.loaded ? 'none' : '';
        if (strip._lastHtml !== '') { strip.innerHTML = ''; strip._lastHtml = ''; }
      }
    }

    const srcDefs = [
      ['all', '全部', P.counts.all],
      ['local', '本页上传', P.counts.local],
      ['fire', '实测记录', P.counts.fire],
      ['tenant', '承租月检', P.counts.tenant],
    ];
    const srcEl = mask.querySelector('#dlSourceChips');
    if (srcEl) {
      const html = srcDefs.map(([k, lbl, cnt]) =>
        `<button type="button" class="dl-chip ${P.source === k ? 'is-on' : ''}" data-dl-src="${k}">${lbl} ${Number(cnt) || 0}</button>`).join('');
      if (srcEl._lastHtml !== html) {
        srcEl.innerHTML = html;
        srcEl._lastHtml = html;
        srcEl.querySelectorAll('[data-dl-src]').forEach((b) => {
          b.onclick = () => {
            P.source = b.getAttribute('data-dl-src');
            P.renderLimit = BATCH_RENDER;
            P.viewIdx = -1;
            renderToolbar();
            renderBody();
            renderSelectAllBtn();
          };
        });
      }
    }

    const relEl = mask.querySelector('#dlRelChips');
    if (relEl) {
      const linkedCount = P.items.filter((it) => it.linked).length;
      const html = [
        `<button type="button" class="dl-chip ${P.relFilter === 'all' ? 'is-on' : ''}" data-dl-rel="all">全部</button>`,
        `<button type="button" class="dl-chip ${P.relFilter === 'unlinked' ? 'is-on' : ''}" data-dl-rel="unlinked">未关联 (${Math.max(0, P.items.length - linkedCount)})</button>`,
        linkedCount > 0 ? `<span class="dl-lbl" title="已关联到该项的照片，点击可看大图">✓ 已关联 ${linkedCount}</span>` : '',
      ].join('');
      if (relEl._lastHtml !== html) {
        relEl.innerHTML = html;
        relEl._lastHtml = html;
        relEl.querySelectorAll('[data-dl-rel]').forEach((b) => {
          b.onclick = () => {
            P.relFilter = b.getAttribute('data-dl-rel');
            P.renderLimit = BATCH_RENDER;
            P.viewIdx = -1;
            renderToolbar();
            renderBody();
            renderSelectAllBtn();
          };
        });
      }
    }
    renderSelectAllBtn();
  }

  function renderSelectAllBtn() {
    if (!P || P.closed) return;
    const btn = document.querySelector('#dailyLinkMask #dlSelectAllBtn');
    if (!btn) return;
    const list = filteredItems().filter((it) => !it.linked);
    const unsel = list.filter((it) => !P.selected.has(it.hash));
    btn.disabled = list.length === 0;
    btn.textContent = unsel.length === 0 ? '取消本页已选' : '全选未关联';
  }

  function onSelectAllBtn() {
    if (!P) return;
    const list = filteredItems().filter((it) => !it.linked);
    const unsel = list.filter((it) => !P.selected.has(it.hash));
    if (!unsel.length) {
      for (const it of list) P.selected.delete(it.hash);
    } else {
      let overflowWarned = false;
      for (const it of unsel) {
        if (P.selected.size >= MAX_LINK_ITEMS) {
          if (!overflowWarned) { toast(`单次最多关联 ${MAX_LINK_ITEMS} 张，已选满上限`, true); overflowWarned = true; }
          break;
        }
        P.selected.set(it.hash, { hash: it.hash, name: it.name, rel: pickSourceRel(it), date: P.date });
      }
    }
    renderBody();
    renderFooter();
    renderSelectAllBtn();
  }

  function renderBody() {
    if (!P || P.closed) return;
    const body = document.getElementById('dlBody');
    if (!body) return;

    if (P.viewIdx >= 0) {
      const list = filteredItems();
      if (!list.length) { P.viewIdx = -1; }
      else {
        P.viewIdx = ((P.viewIdx % list.length) + list.length) % list.length;
        body.classList.add('is-stage');
        body.innerHTML = `
          <div class="dl-stage">
            <div class="dl-stage-top">
              <span class="dl-lbl">大图预览（← → 翻页，空格勾选当前张，Esc 返回列表）</span>
              <span class="dl-lbl" id="dlStageIdxTxt"></span>
            </div>
            <div class="dl-stage-main">
              <img id="dlStageImg" src="" alt="照片大图">
              <button type="button" class="dl-stage-nav prev" id="dlStagePrev" title="上一张（←）" aria-label="上一张">‹</button>
              <button type="button" class="dl-stage-nav next" id="dlStageNext" title="下一张（→）" aria-label="下一张">›</button>
            </div>
            <div class="dl-stage-meta" id="dlStageMeta"></div>
          </div>`;
        body.querySelector('#dlStagePrev').onclick = () => stepStage(-1);
        body.querySelector('#dlStageNext').onclick = () => stepStage(1);
        updateStageDom();
        const foot = document.getElementById('dlFoot');
        const sfoot = document.getElementById('dlStageFoot');
        if (foot) foot.style.display = 'none';
        if (sfoot) sfoot.style.display = '';
        return;
      }
    }

    body.classList.remove('is-stage');
    const foot = document.getElementById('dlFoot');
    const sfoot = document.getElementById('dlStageFoot');
    if (foot) foot.style.display = '';
    if (sfoot) sfoot.style.display = 'none';

    if (P.loading) {
      body.innerHTML = '<div class="dl-empty">正在读取该日期的每日巡检照片…</div>';
      return;
    }
    if (P.error) {
      body.innerHTML = `<div class="dl-empty">读取失败：${esc(P.error)}<br><button type="button" class="btn sm primary" id="dlRetryLoad" style="margin-top:10px">重新加载</button></div>`;
      body.querySelector('#dlRetryLoad').onclick = () => loadDate(P.date);
      return;
    }
    const list = filteredItems();
    if (!list.length) {
      let msg;
      if (P.counts.all === 0) {
        msg = '这一天每日巡检还没有照片。<br>可先到「每日消防巡检」选这一天粘贴/上传照片，或用顶部日期 / 上方日期胶囊切换其他有照片的日子。';
      } else if (P.relFilter === 'unlinked') {
        msg = '这一天未关联的照片都已筛选完了，可点上方「全部」查看已关联照片或切换日期。';
      } else {
        msg = '当前筛选或搜索条件下没有照片，可清空搜索词或切换来源胶囊。';
      }
      body.innerHTML = `<div class="dl-empty">${msg}</div>`;
      return;
    }

    const shown = list.slice(0, P.renderLimit);
    body.innerHTML = `<div class="dl-grid">${shown.map((it) => {
      const src0 = (it.sources && it.sources[0]) || { rel: it.rel };
      const localSrc = it.sources && it.sources.find((s) => s.kind === 'local');
      const rel = (localSrc && localSrc.rel) || src0.rel || it.rel;
      const thumb = typeof photoThumbSrc === 'function'
        ? photoThumbSrc(dailyRelUrl('/thumb/', rel, 'w=360'))
        : dailyRelUrl('/thumb/', rel, 'w=360');
      const isSel = P.selected.has(it.hash);
      const name = String(it.name || '');
      return `<div class="dl-item ${isSel ? 'is-sel' : ''} ${it.linked ? 'is-linked' : ''}" data-dl-hash="${esc(it.hash)}"
          title="${it.linked ? '这张照片已关联到该项（点击看大图）' : (isSel ? '已勾选，点击取消勾选' : '点击勾选关联到该项')}">
        <div class="dl-thumb-box">
          <img class="dl-thumb" src="${esc(thumb)}" loading="lazy" alt="${esc(name)}">
          ${it.linked ? '<span class="dl-linked-tag">✓ 已关联</span>' : '<span class="dl-check">✓</span>'}
          <button type="button" class="dl-zoom" data-dl-zoom="${esc(it.hash)}" title="看大图再决定" aria-label="看大图">🔍</button>
        </div>
        <div class="dl-info">
          <div class="dl-src-line">${sourceTagsHtml(it)}</div>
          <div class="dl-name" title="${esc(name)}">${esc(name)}</div>
        </div>
      </div>`;
    }).join('')}</div>
    ${list.length > shown.length ? `<div class="dl-more-bar"><button type="button" class="btn sm" id="dlMoreBtn">显示更多（还有 ${list.length - shown.length} 张）</button></div>` : ''}`;

    body.querySelectorAll('[data-dl-hash]').forEach((card) => {
      card.onclick = (e) => {
        if (e.target && e.target.closest('[data-dl-zoom]')) return;
        const idx = list.findIndex((x) => x.hash === card.getAttribute('data-dl-hash'));
        const it = list[idx];
        if (!it) return;
        if (it.linked) {
          P.viewIdx = idx;
          renderBody();
          return;
        }
        toggleSelect(it);
      };
    });
    body.querySelectorAll('[data-dl-zoom]').forEach((btn) => {
      btn.onclick = (e) => {
        e.stopPropagation();
        const idx = list.findIndex((x) => x.hash === btn.getAttribute('data-dl-zoom'));
        if (idx >= 0) {
          P.viewIdx = idx;
          renderBody();
        }
      };
    });
    const moreBtn = body.querySelector('#dlMoreBtn');
    if (moreBtn) moreBtn.onclick = () => { P.renderLimit += BATCH_RENDER; renderBody(); };
  }

  function toggleSelect(it) {
    if (!P || !it || it.linked) return;
    if (P.selected.has(it.hash)) {
      P.selected.delete(it.hash);
    } else {
      if (P.selected.size >= MAX_LINK_ITEMS) {
        toast(`一次最多关联 ${MAX_LINK_ITEMS} 张照片`, true);
        return;
      }
      P.selected.set(it.hash, { hash: it.hash, name: it.name, rel: pickSourceRel(it), date: P.date });
    }
    renderFooter();
    renderSelectAllBtn();
    // 局部更新该卡选中样式，不重绘整个网格（保持滚动位置与图片缓存）。
    const body = document.getElementById('dlBody');
    const cards = body ? body.querySelectorAll('.dl-item') : [];
    for (const c of cards) {
      if (c.getAttribute('data-dl-hash') === it.hash) c.classList.toggle('is-sel', P.selected.has(it.hash));
    }
  }

  function renderFooter() {
    if (!P || P.closed) return;
    const sumEl = document.getElementById('dlFootSum');
    const btn = document.getElementById('dlSubmitBtn');
    const clearBtn = document.getElementById('dlClearBtn');
    const n = P.selected.size;
    const otherDate = Array.from(P.selected.values()).filter((x) => x.date !== P.date).length;
    if (sumEl) {
      sumEl.innerHTML = `已选 <b style="color:var(--primary)">${n}</b> 张` +
        (otherDate > 0 ? `<small>（含其他日期已选 ${otherDate} 张）</small>` : '') +
        (n > 0 ? '<small>· 重复照片自动去重</small>' : '<small>· 尚未选择照片</small>');
    }
    if (btn) {
      btn.disabled = n === 0;
      btn.textContent = n > 0 ? `关联所选照片（${n}）` : '关联所选照片';
    }
    if (clearBtn) clearBtn.disabled = n === 0;
  }

  // ==================== 内嵌大图预览 ====================
  function currentStageItem() {
    if (!P || P.viewIdx < 0) return null;
    const list = filteredItems();
    if (!list.length) return null;
    P.viewIdx = ((P.viewIdx % list.length) + list.length) % list.length;
    return list[P.viewIdx] || null;
  }

  function updateStageDom() {
    if (!P || P.viewIdx < 0) return;
    const list = filteredItems();
    const cur = currentStageItem();
    if (!cur) { exitStage(); return; }
    const img = document.getElementById('dlStageImg');
    const idxTxt = document.getElementById('dlStageIdxTxt');
    const meta = document.getElementById('dlStageMeta');
    const sum = document.getElementById('dlStageSum');
    const tgl = document.getElementById('dlStageToggleBtn');
    const prev = document.getElementById('dlStagePrev');
    const next = document.getElementById('dlStageNext');
    const src0 = (cur.sources && cur.sources[0]) || { rel: cur.rel };
    if (img) img.src = typeof photoThumbSrc === 'function' ? photoThumbSrc(dailyRelUrl('/photo/', src0.rel)) : dailyRelUrl('/photo/', src0.rel);
    if (idxTxt) idxTxt.textContent = `${P.viewIdx + 1} / ${list.length}`;
    if (meta) {
      const desc = (cur.sources || []).map((s) => `${s.label}${s.target ? '·' + s.target : ''}`).join('、');
      meta.textContent = `${cur.name} ｜ 来源：${desc}`;
    }
    const isSel = P.selected.has(cur.hash);
    if (sum) sum.textContent = cur.linked ? '✓ 这张照片已经关联到该项' : (isSel ? '✓ 已勾选这张照片' : '未勾选');
    if (tgl) {
      tgl.style.display = cur.linked ? 'none' : '';
      tgl.textContent = isSel ? '✓ 取消勾选这张' : '＋ 勾选这张';
      tgl.className = isSel ? 'btn' : 'btn primary';
    }
    if (prev) prev.disabled = list.length <= 1;
    if (next) next.disabled = list.length <= 1;
  }

  function stepStage(delta) {
    if (!P || P.viewIdx < 0) return;
    const list = filteredItems();
    if (!list.length) return;
    P.viewIdx = (P.viewIdx + delta + list.length) % list.length;
    updateStageDom();
  }

  function stageToggleCurrent() {
    const cur = currentStageItem();
    if (cur && !cur.linked) {
      toggleSelect(cur);
      updateStageDom();
    }
  }

  function exitStage() {
    if (!P) return;
    P.viewIdx = -1;
    renderBody();
    renderFooter();
  }

  // ==================== 键盘与粘贴隔离（不穿透到底下业务弹窗） ====================
  function onKeyDownCapture(e) {
    if (!P || P.closed) return;
    // 确认框或任务中心详情开在更上层时，交给它们自己的键盘规则处理。
    if (document.querySelector('.confirm-mask')) return;
    const tcMask = document.getElementById('taskDetailMask');
    if (tcMask && !tcMask.classList.contains('hidden')) return;
    if (document.getElementById('photoLightboxMask')) return;

    if (e.key === 'Escape') {
      if (e.isComposing || e.keyCode === 229) return;
      e.preventDefault();
      if (typeof e.stopImmediatePropagation === 'function') e.stopImmediatePropagation();
      else e.stopPropagation();
      if (P.viewIdx >= 0) exitStage();
      else closePicker();
      return;
    }
    if (P.viewIdx >= 0) {
      if (e.key === 'ArrowLeft') {
        e.preventDefault(); e.stopPropagation(); stepStage(-1);
      } else if (e.key === 'ArrowRight') {
        e.preventDefault(); e.stopPropagation(); stepStage(1);
      } else if (e.key === ' ' || e.code === 'Space') {
        const t = e.target;
        const onBtn = t && (t.tagName === 'BUTTON' || t.tagName === 'INPUT');
        if (!onBtn) {
          e.preventDefault(); e.stopPropagation(); stageToggleCurrent();
        }
      }
    }
  }

  function onPasteCapture(e) {
    if (!P || P.closed) return;
    // 选择器内不接收剪贴板照片上传，也不让 Ctrl+V 穿透到底下承租编辑器或实测页。
    e.stopPropagation();
  }

  // ==================== 提交关联（后台任务中心执行） ====================
  async function submitLink() {
    if (!P || P.closed) return;
    const btn = document.getElementById('dlSubmitBtn');
    if (btn && btn.disabled) return;
    const list = Array.from(P.selected.values());
    if (!list.length) { toast('请先勾选要关联的照片', true); return; }
    if (list.length > MAX_LINK_ITEMS) { toast(`一次最多关联 ${MAX_LINK_ITEMS} 张，请分批关联`, true); return; }

    const project = P.project;
    const target_kind = P.kind;
    const month = P.month;
    const building = P.building;
    const tenant = P.tenant;
    const targetLabel = P.targetLabel;
    const taskId = 'plk-' + Date.now() + '-' + Math.floor(Math.random() * 100000);

    if (btn) { btn.disabled = true; btn.textContent = '正在发起…'; }
    const res = await api('/api/daily/link', {
      project, target_kind, month, building, tenant,
      date: P.date, task: taskId,
      items: list.map((x) => ({ rel: x.rel, hash: x.hash })),
    });

    if (res && res.ok && res.data && res.data.task) {
      const tid = res.data.task;
      closePicker(true);
      if (window.TaskCenter && typeof window.TaskCenter.trackTask === 'function') {
        window.TaskCenter.trackTask(tid);
      }
      toast(`已开始后台关联 ${list.length} 张照片到「${targetLabel}」，切页不中断；完成后自动归入该项现场照片`, false, {
        duration: 4200,
        actionLabel: '查看进度',
        action: () => {
          if (typeof window.openTaskDetailInCenter === 'function') window.openTaskDetailInCenter(tid);
          else if (typeof window.openTaskCenterModal === 'function') window.openTaskCenterModal();
        },
      });
    } else {
      if (btn) { btn.disabled = false; btn.textContent = `关联所选照片（${list.length}）`; }
      toast((res && res.error) || '发起关联失败，请重试', true);
    }
  }

  // ==================== 后台任务结束：自动刷新对应照片墙 + 撤销入口 ====================
  async function refreshTargetPhotos(ctx) {
    if (!ctx || typeof S === 'undefined') return;
    try {
      try { _photoCacheVersion = Date.now(); } catch (_) { /* 忽略 */ }
      if (ctx.target_kind === 'fire') {
        if (S.page === 'fire' && S.month === ctx.month && S.editing && S.editing.building === ctx.building && _fireEditorPhotoRefresh) {
          await _fireEditorPhotoRefresh();
        }
      } else if (ctx.target_kind === 'tenant') {
        if (S.page === 'tenant' && typeof T !== 'undefined' && T && T.month === ctx.month && Array.isArray(T.rows)) {
          const idx = T.rows.findIndex((r) => r.name === ctx.tenant);
          if (idx >= 0) {
            await syncTenantEditorPhotosFromDisk(idx);
            if (typeof _tenantEditorPhotoRefresh === 'function') _tenantEditorPhotoRefresh();
            updateTenantRow(idx);
          }
        }
      }
    } catch (_) { /* 刷新失败不影响已落盘照片 */ }
  }

  async function undoLinkedItems(ctx, items) {
    let undone = 0;
    const keepReasons = [];
    for (const it of (items || [])) {
      const name = it && it.name;
      if (!name) continue;
      const r = ctx.target_kind === 'tenant'
        ? await api('/api/tenant/photo/delete', { project: ctx.project, month: ctx.month, tenant: ctx.tenant, filename: name, expect_hash: it.hash || '' })
        : await api('/api/photo/delete', { project: ctx.project, month: ctx.month, building: ctx.building, filename: name, expect_hash: it.hash || '' });
      if (r && r.ok) undone += 1;
      else keepReasons.push(name);
    }
    await refreshTargetPhotos(ctx);
    if (isPickerOpen() && P.kind === ctx.target_kind && P.month === ctx.month
      && (ctx.target_kind === 'fire' ? P.building === ctx.building : P.tenant === ctx.tenant)) {
      loadDate(P.date);
    }
    if (keepReasons.length) {
      toast(`已撤销 ${undone} 张关联；另有 ${keepReasons.length} 张因已被修改或删除已跳过（不会误删新内容）`, !undone, { duration: 6000 });
    } else {
      toast(`已撤销本次关联的 ${undone} 张照片（每日巡检里的原照片不受影响）`, false, { duration: 4500 });
    }
  }

  function handleLinkSettled(t) {
    if (!t || t.kind !== 'photo_link') return;
    const ctx = t.context || {};
    const r = t.result || {};
    const fullCtx = {
      target_kind: r.target_kind || ctx.target_kind || 'fire',
      project: ctx.project || '',
      month: r.month || ctx.month || '',
      building: r.building || ctx.building || '',
      tenant: r.tenant || ctx.tenant || '',
      target_label: r.target_label || ctx.target_label || ctx.building || ctx.tenant || '',
    };
    const saved = Number(r.saved || 0);
    const dups = Number(r.duplicates || 0);
    const failed = Array.isArray(r.failed) ? r.failed : [];
    const cancelled = !!(t.cancelled || r.cancelled || t.phase === '已停止');

    if (saved > 0 || cancelled || failed.length) {
      refreshTargetPhotos(fullCtx);
    }
    // 若选择器还开着且对应同一目标，刷新它内部的「已关联」标记。
    if (isPickerOpen() && P.kind === fullCtx.target_kind && P.month === fullCtx.month
      && (fullCtx.target_kind === 'fire' ? P.building === fullCtx.building : P.tenant === fullCtx.tenant)) {
      loadDate(P.date);
    }

    // 全部成功（无取消、无失败）：弹成功提示 + 「撤销」按钮。
    if (!cancelled && failed.length === 0 && t.state !== 'failed') {
      if (saved > 0) {
        const savedItems = Array.isArray(r.saved_items) ? r.saved_items.slice() : [];
        const dupNote = dups > 0 ? `（${dups} 张原本就有已自动去重）` : '';
        toast(`✓ 已把 ${saved} 张照片关联到「${fullCtx.target_label}」现场照片${dupNote}`, false, {
          duration: 12000,
          actionLabel: '撤销本次关联',
          action: () => undoLinkedItems(fullCtx, savedItems),
        });
      } else if (dups > 0) {
        toast(`所选照片在「${fullCtx.target_label}」中本来就有，${dups} 张已全部自动去重跳过`, false, { duration: 4500 });
      }
      return;
    }

    // 用户主动取消：任务中心不弹失败提醒，这里给一个明确反馈（若已关联一部分仍可撤销）。
    if (cancelled) {
      const savedItems = Array.isArray(r.saved_items) ? r.saved_items.slice() : [];
      toast(`已停止关联：已关联 ${saved} 张${saved > 0 ? '，其余未继续' : '，没有新增照片'}`, false, saved > 0 ? {
        duration: 9000,
        actionLabel: '撤销已关联部分',
        action: () => undoLinkedItems(fullCtx, savedItems),
      } : { duration: 5000 });
    }
    // 失败/部分失败：交给任务中心聚合提醒统一处理（重试 / 去对应页面，不重复刷屏）。
  }

  if (window.TaskCenter && typeof window.TaskCenter.onSettled === 'function') {
    window.TaskCenter.onSettled(handleLinkSettled);
  }

  // 供任务中心「去对应页面」跳转后自动重开选择器并预选未成功项。
  window._openDailyLinkAfterGoto = function (ctx, failedItems) {
    if (!ctx) return;
    openDailyLinkPicker({
      kind: ctx.target_kind === 'tenant' ? 'tenant' : 'fire',
      project: ctx.project,
      month: ctx.month,
      building: ctx.building || '',
      tenant: ctx.tenant || '',
      targetLabel: ctx.target_label || ctx.building || ctx.tenant || '',
      defaultDate: validDateStr(ctx.date) ? ctx.date : '',
      preselectRels: (failedItems || []).map((x) => x && x.rel).filter(Boolean),
      preselectHashes: (failedItems || []).map((x) => x && x.hash).filter(Boolean),
    });
  };
})();
