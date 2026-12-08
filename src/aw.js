/* aw 四個頁面共用的小工具：跳脫、專案色相、時間字樣、側欄（分頁、專案篩選）與 1/2/3/4 快捷鍵。
   包在 IIFE 裡只露出 window.AW，頁面自己的 script 才不會撞到同名的頂層宣告。 */
(function () {
  const TABS = {
    list: { href: '/#list', label: '清單' },
    board: { href: '/#board', label: '看板' },
    diary: { href: '/diary', label: '日誌' },
    time: { href: '/time', label: '時間' },
    milestones: { href: '/milestones', label: '全局觀' },
  };
  const TAB_ORDER = ['list', 'board', 'diary', 'time', 'milestones'];
  const STATE_LABEL = { backlog: '待辦', working: '進行中', waiting: '等待', review: '審查', done: '完成' };

  // Safe in text AND attribute positions: task fields come from agents and
  // end up inside aria-label="…" / value="…", so quotes must be escaped too.
  function esc(text) {
    return String(text ?? '')
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
  }

  // 三頁同一個雜湊，同一個專案在哪一頁都是同一個顏色。
  function projectHue(name) {
    let hash = 0;
    for (const ch of String(name).toLowerCase()) hash = (hash * 31 + ch.codePointAt(0)) >>> 0;
    return hash % 360;
  }

  // 放進 style="…" 的專案色變數：--phue 給色點，--ptint 是專案標籤的淡底色。
  function hueVars(name) {
    const hue = projectHue(name);
    return `--phue:hsl(${hue},55%,42%); ` +
      `--ptint:hsl(${hue},55%,92%)`;
  }

  function fmtDuration(seconds) {
    const minutes = Math.floor((seconds || 0) / 60);
    if (minutes < 1) return '<1m';
    if (minutes < 60) return `${minutes}m`;
    return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, '0')}m`;
  }

  function ageZh(iso) {
    const seconds = Math.max(0, (Date.now() - new Date(iso)) / 1000);
    if (seconds < 60) return '剛剛';
    if (seconds < 3600) return Math.floor(seconds / 60) + ' 分鐘前';
    if (seconds < 86400) return Math.floor(seconds / 3600) + ' 小時前';
    return Math.floor(seconds / 86400) + ' 天前';
  }

  // 標出開著的分頁、更新 document.title。
  function setActive(name) {
    for (const link of document.querySelectorAll('.nav a[data-tab]')) {
      if (link.dataset.tab === name) link.setAttribute('aria-current', 'page');
      else link.removeAttribute('aria-current');
    }
    document.title = `${TABS[name].label} — aw`;
  }

  // counts: { list: 6, board: 2 }；沒給的分頁不顯示數字，看板是「N 件待辦」，0 件就不寫。
  // 時間分頁的字樣（「今天 1h 06m」）只有時間頁自己算（setTabNote），這裡永遠不去動它。
  function setCounts(counts) {
    for (const link of document.querySelectorAll('.nav a[data-tab]')) {
      if (link.dataset.tab === 'time') continue;
      if (link.dataset.tab === 'milestones' && counts.milestones === undefined) continue;
      const badge = link.querySelector('.n');
      const value = counts[link.dataset.tab];
      let text = value === undefined ? '' : String(value);
      if (link.dataset.tab === 'board') text = value ? `${value} 件待辦` : '';
      if (badge) badge.textContent = text;
    }
  }

  function setTabNote(name, text) {
    const badge = document.querySelector(`.nav a[data-tab="${name}"] .n`);
    if (badge) badge.textContent = text || '';
  }

  // 清單 = 非完成、非待辦；看板 = 待辦。board 每次輪詢與 diary 載入時都走這裡。
  function countsFrom(tasks) {
    return {
      list: tasks.filter(task => task.state !== 'done' && task.state !== 'backlog').length,
      board: tasks.filter(task => task.state === 'backlog').length,
    };
  }

  /* ---- 專案篩選：勾掉的專案在清單、看板、日誌明細裡都不顯示 ---- */
  const HIDDEN_KEY = 'aw.hiddenProjects';
  const DONE_WINDOW_MS = 7 * 86400 * 1000;
  const projectKey = name => String(name ?? '').toLowerCase();
  const filterListeners = [];
  let known = [];          // [{ key, name, count }]，側欄列出的專案
  let listSignature = '';  // 專案列表沒變就不重畫，勾選框的焦點才不會被輪詢吃掉

  function loadHidden() {
    try {
      const saved = JSON.parse(localStorage.getItem(HIDDEN_KEY) || '[]');
      return new Set(Array.isArray(saved) ? saved.map(projectKey) : []);
    } catch (error) { return new Set(); }   // 沒有 localStorage 或內容壞掉：全部都看
  }
  let hidden = loadHidden();

  function saveHidden() {
    try { localStorage.setItem(HIDDEN_KEY, JSON.stringify([...hidden])); }
    catch (error) { /* 私密視窗會擋，這次只在這一頁有效 */ }
  }

  const isHidden = name => hidden.has(projectKey(name));
  const hiddenKeys = () => [...hidden];   // 小寫的專案名，時間頁拿去請伺服器一起排除
  // 側欄列出的專案全被取消勾選：頁面要顯示「所有專案都被篩掉了」。
  const allHidden = () => known.length > 0 && known.every(project => hidden.has(project.key));
  const ALL_HIDDEN_TEXT = '所有專案都被篩掉了，在左邊勾選要看的專案。';
  const onFilter = callback => { filterListeners.push(callback); };
  const notifyFilter = () => { for (const callback of filterListeners) callback(); };

  // 時間頁另外補上「這段期間有時間」的專案，沒有未完成任務的也要能在側欄勾掉。
  const extra = new Map();   // key -> name
  function addProjects(names) {
    let changed = false;
    for (const name of names) {
      const key = projectKey(name);
      if (!extra.has(key)) { extra.set(key, name); changed = true; }
    }
    if (!changed) return;
    mergeExtra();
    renderProjects();
  }
  function mergeExtra() {
    const have = new Set(known.map(project => project.key));
    for (const [key, name] of extra) if (!have.has(key)) known.push({ key, name, count: 0 });
    known.sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
  }

  // 側欄只列「還有沒完成的，或 7 天內完成過」的專案；數字是這些任務的件數。
  function setProjects(tasks) {
    const cutoff = Date.now() - DONE_WINDOW_MS;
    const groups = new Map();
    for (const task of tasks) {
      if (task.state === 'done' && !(new Date(task.updated_at).getTime() >= cutoff)) continue;
      const key = projectKey(task.project);
      if (!groups.has(key)) groups.set(key, { key, name: task.project, count: 0 });
      if (task.state !== 'done') groups.get(key).count += 1;   // 數字 = 還沒完成的件數
    }
    known = [...groups.values()];
    mergeExtra();   // 內含排序
    renderProjects();
  }

  function renderProjects() {
    const box = document.getElementById('projlist');
    if (!box) return;
    const signature = JSON.stringify(known.map(p => [p.key, p.name, p.count, hidden.has(p.key)]));
    if (signature === listSignature) return;
    listSignature = signature;
    const focused = document.activeElement && document.activeElement.dataset
      ? document.activeElement.dataset.pkey : null;
    box.innerHTML = known.map(project =>
      `<label class="prow" style="${hueVars(project.name)}">` +
      `<input type="checkbox" data-pkey="${esc(project.key)}"${hidden.has(project.key) ? '' : ' checked'}>` +
      `<span class="pdot"></span><span class="pname">${esc(project.name)}</span>` +
      `<span class="pcnt">${project.count || ''}</span></label>`).join('');
    if (focused) {
      const again = box.querySelector(`input[data-pkey="${CSS.escape(focused)}"]`);
      if (again) again.focus({ preventScroll: true });
    }
  }

  // 日誌頁不輪詢：載入時抓一次 tasks.json 補上分頁數字與專案清單，失敗就安靜地留空。
  function loadCounts() {
    fetch('/tasks.json', { cache: 'no-store' })
      .then(response => (response.ok ? response.json() : Promise.reject()))
      .then(data => {
        setCounts(countsFrom(data.tasks));
        setProjects(data.tasks);
        if (hidden.size) notifyFilter();   // 有篩選時，頁面要用剛知道的專案清單重畫一次
      })
      .catch(() => { /* 沒有數字只是少一點資訊 */ });
  }

  // 側欄：logo、四個分頁、專案篩選，看板頁再加底部的同步狀態。四頁共用同一份。
  function initShell(options) {
    const side = document.getElementById('sidebar');
    const nav = TAB_ORDER.map((name, index) =>
      `<a href="${TABS[name].href}" data-tab="${name}" title="${TABS[name].label}（按 ${index + 1}）">` +
      `${TABS[name].label}<span class="n"></span></a>`).join('');
    side.innerHTML = '<div class="side-in">' +
      '<div class="logo"><span class="logo-sq">aw</span><span>Active Work</span></div>' +
      `<nav class="nav" aria-label="分頁">${nav}</nav>` +
      '<details class="projects" open><summary>專案篩選</summary>' +
      '<h2 class="phd">專案</h2><div id="projlist"></div></details>' +
      (options && options.sync
        ? '<div class="hb" id="hb"><span class="dot" id="hbdot"></span><span id="hbtext">載入中…</span></div>'
        : '') + '</div>';

    // 寬螢幕永遠展開（summary 被藏起來），窄螢幕預設收起。
    const details = side.querySelector('.projects');
    const narrow = window.matchMedia('(max-width: 819px)');
    const fit = () => { details.open = !narrow.matches; };
    fit();
    narrow.addEventListener('change', fit);

    side.querySelector('#projlist').addEventListener('change', event => {
      const box = event.target.closest('input[data-pkey]');
      if (!box) return;
      if (box.checked) hidden.delete(box.dataset.pkey); else hidden.add(box.dataset.pkey);
      saveHidden();
      listSignature = '';   // 下次 setProjects 會重畫（勾選狀態已經是畫面上的樣子）
      notifyFilter();
    });
    // 另一個分頁改了篩選：跟著換。
    window.addEventListener('storage', event => {
      if (event.key !== HIDDEN_KEY) return;
      hidden = loadHidden();
      listSignature = '';
      renderProjects();
      notifyFilter();
    });
  }

  // 同一頁內只換 hash（清單 <-> 看板不重新載入），跨頁才整頁跳。
  function go(name) {
    const target = new URL(TABS[name].href, location.href);
    if (target.pathname !== location.pathname) location.href = target.href;
    else if (target.hash && location.hash !== target.hash) location.hash = target.hash;
  }

  document.addEventListener('keydown', event => {
    if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
    const name = TAB_ORDER[Number(event.key) - 1];
    if (!name || event.key.length !== 1) return;
    const target = event.target;
    if (target && (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) return;
    go(name);
  });

  window.AW = {
    esc, projectHue, hueVars, fmtDuration, ageZh, setActive, setCounts, setTabNote, addProjects, countsFrom, hiddenKeys, loadCounts, go,
    initShell, setProjects, isHidden, allHidden, onFilter, ALL_HIDDEN_TEXT, STATE_LABEL,
  };
})();
