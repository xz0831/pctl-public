// mdweb 화면. 서버 API: /api/ls?p=<폴더> → {path, entries:[{name,dir,size,mtime}]}, /api/raw?p=<파일> → 원문.
// 서버가 비밀 위치를 걸러서 보낸다. 여기서는 그리기만 한다. mermaid는 싣지 않는다(iOS 시뮬레이터 Safari 충돌, 2026-10-10).
"use strict";
const CFG = JSON.parse(document.getElementById("cfg").textContent);
const isMd = n => /\.(md|markdown)$/i.test(n);
const parent = p => p.replace(/\/[^/]+$/, "") || "/";
const join = (d, n) => (d === "/" ? "" : d) + "/" + n;
const api = (what, p) => `${CFG.base || ""}/api/${what}?p=${encodeURIComponent(p)}`;

const cache = new Map();
async function list(dir) {
  if (!cache.has(dir)) {
    const r = await fetch(api("ls", dir));
    if (!r.ok) throw new Error(await r.text());
    const j = await r.json();
    cache.set(dir, j.entries.sort((a, b) => (b.dir - a.dir) || a.name.localeCompare(b.name, "ko")));
  }
  return cache.get(dir);
}

// Keep shell references before document headings introduce their own anchor IDs.
const uiElements = new Map([...document.querySelectorAll('[id]')].map(element => [element.id, element]));
const $ = id => uiElements.get(id);
const app = $("app");
const store = { get(k) { try { return localStorage.getItem(k); } catch { return null; } }, set(k, v) { try { localStorage.setItem(k, v); } catch {} } };

let current = CFG.start || store.get("mdweb.last") || "";
const initialPath = current;
let root = current ? parent(current) : CFG.home + "/Projects";
const open = new Set();

const ICON = {
  chev: '<svg class="chev" viewBox="0 0 16 16"><path d="M6 4l4 4-4 4"/></svg>',
  dir: '<svg viewBox="0 0 16 16"><path d="M1.5 4.5h4l1.5 1.5h7.5v7.5h-13z"/></svg>',
  md: '<svg viewBox="0 0 16 16"><path d="M3.5 1.5h6l3 3v10h-9z"/><path d="M5.5 8h5M5.5 10.5h5"/></svg>',
  other: '<svg viewBox="0 0 16 16"><path d="M3.5 1.5h6l3 3v10h-9z"/></svg>',
};
async function rowsFor(dir, depth, q) {
  let entries;
  try { entries = await list(dir); } catch { const li = document.createElement('li'); li.className = 'empty'; li.textContent = 'Could not open folder'; return [li]; }
  const rows = [];
  for (const entry of entries) {
    const path = join(dir, entry.name), expanded = entry.dir && open.has(path);
    const kids = expanded ? await rowsFor(path, depth + 1, q) : [];
    if (q && !entry.name.toLowerCase().includes(q) && !kids.length) continue;
    const li = document.createElement('li'); li.setAttribute('role', 'none');
    const button = document.createElement('button'); button.className = 'row' + (entry.dir ? ' dir' : isMd(entry.name) ? '' : ' other') + (path === current ? ' on' : '');
    button.setAttribute('role', 'treeitem'); button.style.setProperty('--depth', depth);
    if (entry.dir) { button.dataset.dir = path; button.setAttribute('aria-expanded', expanded); button.innerHTML = ICON.chev + ICON.dir; }
    else { button.dataset.file = path; button.innerHTML = isMd(entry.name) ? ICON.md : ICON.other; }
    const name = document.createElement('span'); name.className = 'nm'; name.textContent = entry.name; button.append(name); li.append(button);
    if (kids.length) { const group = document.createElement('ul'); group.setAttribute('role', 'group'); group.append(...kids); li.append(group); }
    rows.push(li);
  }
  return rows;
}
let drawing = 0;
async function drawTree() {
  const my = ++drawing;
  $('rootName').textContent = root === '/' ? '/' : root.split('/').pop(); $('up').disabled = root === '/';
  const q = $('filter').value.trim().toLowerCase(), rows = await rowsFor(root, 0, q);
  if (my !== drawing) return;
  if (rows.length) $('list').replaceChildren(...rows);
  else { const li = document.createElement('li'); li.className = 'empty'; li.textContent = q ? 'No matching names' : 'Empty folder'; $('list').replaceChildren(li); }
}
function drawCrumbs(path) {
  const parts = path.split('/').filter(Boolean), nodes = []; let acc = '';
  const rootButton = document.createElement('button'); rootButton.dataset.root = '/'; rootButton.textContent = '/'; nodes.push(rootButton);
  parts.forEach((part, i) => {
    acc += '/' + part; if (CFG.home.startsWith(acc + '/')) return;
    const sep = document.createElement('span'); sep.className = 'sep'; sep.textContent = '/'; if (nodes.length > 1) nodes.push(sep);
    const here = i === parts.length - 1 && path === current;
    const item = document.createElement(here ? 'span' : 'button'); item.textContent = acc === CFG.home ? '~' : part;
    if (here) item.className = 'here'; else item.dataset.root = acc;
    nodes.push(item);
  });
  $('crumbs').replaceChildren(...nodes); $('crumbs').scrollLeft = 1e6;
}

function fmtSize(n) { return n < 1024 ? n + " B" : n < 1048576 ? (n / 1024).toFixed(1) + " KB" : (n / 1048576).toFixed(1) + " MB"; }
function fmtTime(s) { const d = new Date(s * 1000), z = n => String(n).padStart(2, "0"); return `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())} ${z(d.getHours())}:${z(d.getMinutes())}`; }

// Theme choice never replaces document nodes, selection, or an open draft.
const themeNames = ['portal-lab', 'blueprint', 'archive', 'night-signal'];
const darkDevice = matchMedia('(prefers-color-scheme: dark)');
let chosenTheme = store.get('mdv.theme.v1');
if (!themeNames.includes(chosenTheme)) chosenTheme = null;
function applyTheme() {
  document.documentElement.dataset.theme = chosenTheme || (darkDevice.matches ? 'night-signal' : 'portal-lab');
  document.documentElement.dataset.autoDark = String(!chosenTheme && darkDevice.matches);
  $('theme').value = chosenTheme || 'auto';
}
applyTheme();
$('theme').onchange = () => { chosenTheme = themeNames.includes($('theme').value) ? $('theme').value : null; store.set('mdv.theme.v1', chosenTheme || ''); applyTheme(); };
darkDevice.addEventListener('change', () => { if (!chosenTheme) applyTheme(); });

let documentData = null, rawBytes = null, markdownCopy = false, selectedBlock = null, selectedText = null;
let threadEvents = [], threadPoll = 0, rendering = 0, returnAnchor = null;
let pendingAnchor = null, lastAnchor = null, restoreFrame = 0, restoredY = null;
const benchNarrow = matchMedia('(max-width: 1159px)');
const bench = $('workbench'), benchBody = $('workbenchBody');
const askRestriction = 'Questions are not yet available in converted or original views';
const canAsk = () => !!documentData && documentData.ask !== false && documentData.view === 'markdown';
const cleanText = value => String(value || '').replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, '');
let chromeY = scrollY, lastScrollY = scrollY, noticeUntil = 0;
function revealChrome() { document.documentElement.classList.remove('chrome-hidden'); chromeY = lastScrollY = scrollY; }
const notice = text => { $('readingState').textContent = text; noticeUntil = performance.now() + 4000; revealChrome(); };
function scrollChrome() {
  const y = scrollY, end = document.documentElement.scrollHeight - innerHeight;
  if (y < 0 || y > end || pendingAnchor) return;
  const previous = lastScrollY; lastScrollY = y;
  if (y < previous || y < 2 || y >= end - 2 || performance.now() < noticeUntil || bench.open ||
      window.getSelection()?.toString() || document.activeElement?.closest('.bar,.statusbar,.selection-shelf')) revealChrome();
  else if (y - chromeY >= 24) { document.documentElement.classList.add('chrome-hidden'); chromeY = y; }
}
document.addEventListener('selectionchange', () => { if (window.getSelection()?.toString()) revealChrome(); });
document.addEventListener('focusin', event => { if (event.target.closest('.bar,.statusbar,.selection-shelf')) revealChrome(); });
const positionKey = path => 'mdv.read.v1.' + path;
// A paragraph's quote shows only its start: laying out a megabyte in that small box holds the page for half a minute.
const QUOTE_MAX = 4000, graphemes = new Intl.Segmenter(undefined, { granularity: 'grapheme' });
// Cut where a character starts, so a syllable written as several code points stays whole.
const preview = text => text.length > QUOTE_MAX ? text.slice(0, graphemes.segment(text).containing(QUOTE_MAX).index) + '…' : text;
function sectionFor(id) { return [...$('doc').querySelectorAll('section[data-b]')].find(s => Number(s.dataset.b) === id); }
function contentFor(id) { return sectionFor(id)?.querySelector('.block-content'); }
function readingEdge() { const css = getComputedStyle(document.documentElement); return parseFloat(css.getPropertyValue('--bar-h')) + parseFloat(css.getPropertyValue('--status-h')) + 12; }
function textOffset(content, node, offset) {
  const walk = document.createTreeWalker(content, NodeFilter.SHOW_TEXT); let at = 0;
  for (let n = walk.nextNode(); n; n = walk.nextNode()) { if (n === node) return at + offset; at += n.textContent.length; }
  return 0;
}
function rangeAt(content, offset) {
  const walk = document.createTreeWalker(content, NodeFilter.SHOW_TEXT); let last = null;
  for (let n = walk.nextNode(); n; n = walk.nextNode()) {
    last = n;
    if (offset <= n.textContent.length) {
      const r = document.createRange(); r.setStart(n, Math.max(0, offset)); r.setEnd(n, Math.min(n.textContent.length, offset + 1)); return r;
    }
    offset -= n.textContent.length;
  }
  if (!last) return null;
  const r = document.createRange(); r.selectNodeContents(last); r.collapse(false); return r;
}
function captureAnchor() {
  if (!documentData) return null;
  const edge = readingEdge();
  const sections = [...$('doc').querySelectorAll('section[data-b]')];
  const section = sections.find(s => s.getBoundingClientRect().bottom > edge) || sections.at(-1);
  if (!section) return null;
  const block = documentData.blocks.find(b => b.id === Number(section.dataset.b));
  const content = section.querySelector('.block-content'); if (!block || !content) return null;
  const box = content.getBoundingClientRect();
  let caret = null;
  const x = Math.max(0, box.left + 6), y = Math.max(edge + 1, box.top + 1);
  if (y < innerHeight) {
    if (document.caretPositionFromPoint) {
      const p = document.caretPositionFromPoint(x, y);
      if (p && content.contains(p.offsetNode)) { caret = document.createRange(); caret.setStart(p.offsetNode, p.offset); caret.collapse(true); }
    } else if (document.caretRangeFromPoint) {
      const p = document.caretRangeFromPoint(x, y); if (p && content.contains(p.startContainer)) caret = p;
    }
  }
  const offset = caret ? textOffset(content, caret.startContainer, caret.startOffset) : 0;
  const line = rangeAt(content, offset)?.getBoundingClientRect();
  return { block: block.id, fingerprint: block.fingerprint, range: block.range, offset, dy: (line?.height ? line.top : box.top) - edge, atTop: scrollY < 2 };
}
function loadAnchor(path) {
  try {
    const a = JSON.parse(store.get(positionKey(path)));
    return a && Number.isInteger(a.block) && Number.isInteger(a.offset) && a.offset >= 0 && Number.isFinite(a.dy) ? a : null;
  } catch { return null; }
}
function atRestoredPosition() { return restoredY !== null && Math.abs(scrollY - restoredY) <= 1; }
// A restore-generated scroll keeps its text offset across rewrapping until the person moves.
function saveReading(anchor = pendingAnchor || (atRestoredPosition() ? lastAnchor : captureAnchor())) {
  if (!anchor || !documentData) return;
  if (!atRestoredPosition()) restoredY = null;
  lastAnchor = anchor; store.set(positionKey(current), JSON.stringify(anchor));
}
function restoreReading(anchor) {
  if (!anchor || !documentData) return;
  cancelAnimationFrame(restoreFrame); pendingAnchor = anchor; saveReading(anchor);
  const restore = () => {
    if (anchor.atTop) { window.scrollTo(0, 0); restoredY = scrollY; return; }
    const candidates = documentData.blocks.filter(b => b.fingerprint === anchor.fingerprint);
    const b = candidates.find(b => b.id === anchor.block && JSON.stringify(b.range) === JSON.stringify(anchor.range)) || (candidates.length === 1 ? candidates[0] : documentData.blocks.find(b => b.id === anchor.block));
    const content = b && contentFor(b.id); if (!content) return;
    const r = rangeAt(content, anchor.offset)?.getBoundingClientRect();
    window.scrollBy(0, (r?.height ? r.top : content.getBoundingClientRect().top) - readingEdge() - anchor.dy); restoredY = scrollY;
  };
  restore();
  // Keep the intended anchor durable even if reload follows Return in the same frame.
  restoreFrame = requestAnimationFrame(() => { restore(); pendingAnchor = null; saveReading(anchor); });
}
window.addEventListener('scroll', () => { if (!pendingAnchor) saveReading(); scrollChrome(); }, { passive: true });
window.addEventListener('pagehide', () => saveReading());
window.addEventListener('beforeunload', () => saveReading());
window.addEventListener('resize', () => { if (lastAnchor) restoreReading(lastAnchor); });
if ('scrollRestoration' in history) history.scrollRestoration = 'manual';

function selectBlock(block, selection = null) {
  if (!block || !contentFor(block.id)) return;
  revealChrome(); selectedBlock = block; selectedText = selection;
  $('doc').querySelectorAll('.selected').forEach(s => s.classList.remove('selected'));
  sectionFor(block.id)?.classList.add('selected');
  const number = String(block.id + 1).padStart(2, '0');
  $('selectedNumber').textContent = number; $('contextNumber').textContent = number;
  const text = contentFor(block.id)?.innerText.trim() || '';
  $('selectedLabel').textContent = text.slice(0, 64); $('contextExcerpt').textContent = text;
  $('selectionAction').disabled = false; $('contextAsk').disabled = !canAsk();
}
function rememberSelection() {
  const selection = window.getSelection();
  if (!selection || selection.isCollapsed) return null;
  const section = selection.anchorNode?.parentElement?.closest('section[data-b]');
  const content = section?.querySelector('.block-content');
  if (!content?.contains(selection.anchorNode) || !content.contains(selection.focusNode)) return null;
  const block = documentData?.blocks.find(b => b.id === Number(section.dataset.b));
  if (block) { selectBlock(block, selection.toString()); return selectedText; }
  return null;
}
function openWorkbench(title) {
  revealChrome();
  if (!bench.open) { returnAnchor = captureAnchor(); saveReading(returnAnchor); }
  $('workbenchTitle').textContent = title;
  if (!bench.open) { if (benchNarrow.matches) bench.showModal(); else bench.show(); }
}
function closeWorkbench(restore = true) {
  if (!bench.open) return;
  const anchor = returnAnchor; returnAnchor = null;
  bench.close();
  if (restore && anchor) restoreReading(anchor);
}
$('closeWorkbench').onclick = () => closeWorkbench();
bench.addEventListener('cancel', event => { event.preventDefault(); closeWorkbench(); });
benchNarrow.addEventListener('change', () => {
  if (!bench.open) return;
  const focus = document.activeElement; bench.close();
  if (benchNarrow.matches) bench.showModal(); else bench.show();
  if (focus && bench.contains(focus)) focus.focus({ preventScroll: true });
});
function copyValue(value, button) {
  const fallback = () => {
    let area = benchBody.querySelector('.copy-fallback');
    if (!area) { area = document.createElement('textarea'); area.className = 'copy-fallback'; area.readOnly = true; area.setAttribute('aria-label', 'Text to select and copy'); button.after(area); }
    area.value = value; area.focus(); area.select(); button.textContent = 'Select and copy';
  };
  try { navigator.clipboard.writeText(value).then(() => { button.textContent = 'Copied'; }, fallback); }
  catch { fallback(); }
}
function matchesSource(block) {
  if (!rawBytes) return false;
  let fp = 0xcbf29ce484222325n;
  for (const byte of rawBytes.slice(...block.range)) fp = BigInt.asUintN(64, (fp ^ BigInt(byte)) * 0x100000001b3n);
  return fp.toString(16).padStart(16, '0') === block.fingerprint;
}
function openActions(block = selectedBlock) {
  if (!block || !documentData) return;
  const selection = selectedText, content = contentFor(block.id);
  const quote = document.createElement('blockquote'); quote.textContent = preview(selection || content.innerText);
  const menu = document.createElement('div'); menu.className = 'block-menu';
  menu.innerHTML = '<button data-copy></button><label><input type="checkbox"> Full paragraph as Markdown</label><button data-link>Copy paragraph link</button><button data-thread="comment">Add a note</button><button data-thread="ask" class="primary">Ask about this paragraph</button>';
  const check = menu.querySelector('input'), copy = menu.querySelector('[data-copy]');
  const label = () => { copy.textContent = markdownCopy ? 'Copy full paragraph as Markdown' : selection ? 'Copy selected text' : 'Copy full paragraph text'; };
  check.checked = markdownCopy; check.disabled = !matchesSource(block);
  if (check.disabled) check.parentElement.title = 'Cannot verify the Markdown source range. You can copy the text.';
  label();
  check.onchange = () => { markdownCopy = check.checked; label(); };
  copy.onclick = () => {
    if (markdownCopy && !matchesSource(block)) { copy.textContent = 'The source changed. Refresh to continue.'; return; }
    copyValue(markdownCopy ? new TextDecoder().decode(rawBytes.slice(...block.range)) : selection || content.innerText, copy);
  };
  menu.querySelector('[data-link]').onclick = e => copyValue(location.origin + (documentData.feed?.id ? '/d/' + encodeURIComponent(documentData.feed.id) : (CFG.base || '') + '/?p=' + encodeURIComponent(current)) + '#b' + block.id + '-' + block.range.join('-') + '-' + block.fingerprint, e.currentTarget);
  for (const button of menu.querySelectorAll('[data-thread]')) { button.disabled = !canAsk(); button.onclick = () => openComposer(block, button.dataset.thread, selection); }
  if (!canAsk()) { const reason = document.createElement('p'); reason.className = 'ask-restriction'; reason.textContent = askRestriction; menu.append(reason); }
  benchBody.replaceChildren(quote, menu); openWorkbench('Paragraph actions');
}
function destination() {
  const project = documentData?.project;
  return project ? `${project} · project main preferred` : 'Document agent · confirmed by server';
}
function openComposer(block = selectedBlock, kind = 'ask', selection = selectedText) {
  if (!block || !documentData) return;
  if (!canAsk()) { notice(askRestriction); return; }
  const path = current, version = rendering, data = documentData;
  const form = document.createElement('form'); form.className = 'composer';
  const target = document.createElement('p'); target.className = 'destination'; target.textContent = kind === 'ask' ? 'To: ' + destination() : 'A note on this document';
  const quote = document.createElement('blockquote'); quote.textContent = preview(selection || contentFor(block.id)?.innerText || '');
  const label = document.createElement('label'); label.htmlFor = 'question'; label.textContent = kind === 'ask' ? 'Question' : 'Note';
  const area = document.createElement('textarea'); area.id = 'question'; area.maxLength = 2000; area.rows = 5;
  const submit = document.createElement('button'); submit.type = 'submit'; submit.className = 'primary submit'; submit.textContent = kind === 'ask' ? 'Send question' : 'Save note';
  const hint = document.createElement('p'); hint.className = 'form-status'; hint.textContent = kind === 'ask' ? 'The server checks the recipient. Drafts are kept in this browser.' : 'Notes are saved and not sent to an agent.';
  const status = document.createElement('span'); status.className = 'form-status'; status.setAttribute('role', 'status');
  const draftKey = 'mdv.draft.' + path + '.' + block.id + '.' + block.fingerprint + '.' + kind;
  area.value = store.get(draftKey) || ''; area.oninput = () => store.set(draftKey, area.value);
  let pending = null;
  try { pending = JSON.parse(store.get(draftKey + '.pending')); } catch {}
  if (pending) { area.value = pending.text; area.readOnly = true; status.textContent = 'Save unconfirmed · checking again with the same request'; submit.textContent = 'Check save again'; }
  form.onsubmit = async event => {
    event.preventDefault(); if (!area.value.trim() || submit.disabled) return;
    if (!pending) pending = { kind, req_id: crypto.randomUUID(), path, feed_id: data.feed?.id || null, block_id: block.id, range: block.range, fingerprint: block.fingerprint, text: area.value, source: 'web', time: 0, selected: selection };
    store.set(draftKey + '.pending', JSON.stringify(pending));
    submit.disabled = true; area.readOnly = true; status.textContent = 'Checking save';
    try {
      const response = await fetch((CFG.base || '') + '/api/thread', { method: 'POST', headers: { 'X-MDV': '1', 'Content-Type': 'application/json' }, body: JSON.stringify(pending) });
      if (!response.ok) {
        const error = await response.text();
        if ([401,403,404,409,413,415,429].includes(response.status)) { pending = null; area.readOnly = false; store.set(draftKey + '.pending', ''); }
        throw new Error(error);
      }
      const result = await response.json();
      area.readOnly = false; area.value = ''; store.set(draftKey, ''); store.set(draftKey + '.pending', ''); pending = null;
      status.textContent = result.delivery && result.delivery !== 'Saved' ? 'Saved · ' + cleanText(result.delivery) : 'Saved';
      if (version === rendering && current === path) { await pollThreads(); notice('Question or note saved. You can keep reading.'); }
    } catch (error) { status.textContent = 'Could not confirm: ' + error.message + (pending ? ' · Retry uses the same request.' : ''); }
    finally { submit.disabled = false; }
  };
  const body = document.createElement('div'); body.className = 'composer-body'; body.append(target, quote, label, area, hint);
  const actions = document.createElement('div'); actions.className = 'composer-actions';
  const cancel = document.createElement('button'); cancel.type = 'button'; cancel.textContent = 'Cancel'; cancel.onclick = () => closeWorkbench();
  actions.append(submit, cancel, status); form.append(body, actions);
  benchBody.replaceChildren(form); openWorkbench(kind === 'ask' ? 'Selected context' : 'Add a note'); area.focus({ preventScroll: true });
}
function blockActions(doc) {
  for (const section of doc.querySelectorAll('section[data-b]')) {
    const block = documentData.blocks.find(b => String(b.id) === section.dataset.b); if (!block) continue;
    section.dataset.fingerprint = block.fingerprint;
    const content = document.createElement('div'); content.className = 'block-content';
    while (section.firstChild) content.append(section.firstChild); section.append(content);
    const actions = document.createElement('button'); actions.className = 'actions'; actions.textContent = String(block.id + 1).padStart(2, '0'); actions.setAttribute('aria-label', `Paragraph ${block.id + 1} actions`);
    actions.onpointerdown = () => { const value = rememberSelection(); if (!value) selectBlock(block); };
    actions.onclick = () => { if (selectedBlock?.id !== block.id) selectBlock(block); openActions(block); };
    section.prepend(actions);
    content.addEventListener('click', event => { if (!event.target.closest('a') && !window.getSelection()?.toString()) selectBlock(block); });
  }
}
function threadTarget(event) {
  if (!documentData) return null;
  const candidates = documentData.blocks.filter(b => b.fingerprint === event.fingerprint);
  const exact = candidates.find(b => b.id === event.block_id && b.range && event.range && b.range[0] === event.range[0] && b.range[1] === event.range[1]);
  return exact || (candidates.length === 1 ? candidates[0] : null);
}
function questions() { return threadEvents.filter(e => e.kind === 'ask' || e.kind === 'comment'); }
function related(event) { return threadEvents.filter(e => e.req_id === event.req_id); }
function eventState(event) {
  const events = related(event), delivery = events.find(e => e.kind === 'delivery');
  if (events.some(e => e.kind === 'answer')) return 'Reply received';
  if (event.kind === 'comment') return 'Note saved';
  if (!delivery || delivery.text === 'Saved') return 'Saved';
  if (delivery.text === 'Held until unblocked' || delivery.text === '보관(열리면 전달)') return 'Held until unblocked';
  if (delivery.text === 'Held until typing ends' || delivery.text === '보관(입력을 마치면 전달)') return 'Held until typing ends';
  if (delivery.text === 'Typed but unconfirmed' || delivery.text === '입력함·확인 안 됨') return 'Typed but unconfirmed';
  if (delivery.text === 'Waiting for a human decision · not sent' || delivery.text === '에이전트가 사람의 결정을 기다리는 중 · 보내지 않음') return 'Waiting for a human decision · not sent';
  if (delivery.text.includes('no recipient')) return 'No recipient';
  if ((delivery.text.includes('대기열') || delivery.text === 'Queued')) return 'Delivery queued';
  if ((delivery.text.includes('도달') || delivery.text === 'Reached')) return 'Reached the agent pane';
  return 'Delivery unconfirmed';
}
function receipt(event) {
  const button = document.createElement('button'); button.className = 'receipt'; button.dataset.reqId = event.req_id;
  const ready = related(event).some(e => e.kind === 'answer'), changed = !threadTarget(event);
  button.classList.toggle('ready', ready); button.classList.toggle('changed', changed);
  const label = document.createElement('span'); label.textContent = cleanText(event.text);
  const state = document.createElement('small'); state.textContent = eventState(event) + (changed ? ' · Source changed' : '');
  button.append(label, state); button.onclick = () => openThread(event); return button;
}
function updateReceipts() {
  const qs = questions(), answers = qs.filter(q => related(q).some(e => e.kind === 'answer')).length;
  $('answerStatus').textContent = `Questions ${qs.length} · Replies ${answers}`; $('receiptCount').textContent = String(qs.length);
  if (qs.length) $('receipts').replaceChildren(...qs.map(receipt));
  else { const p = document.createElement('p'); p.textContent = 'No questions yet.'; $('receipts').replaceChildren(p); }
}
async function pollThreads() {
  if (!documentData || document.hidden) return;
  const path = current, version = rendering, generation = ++threadPoll;
  try {
    const response = await fetch(api('threads', path)); if (!response.ok) return;
    const events = await response.json();
    if (current !== path || version !== rendering || generation !== threadPoll || !Array.isArray(events)) return;
    if (JSON.stringify(events) === JSON.stringify(threadEvents)) return;
    const oldAnswers = threadEvents.filter(e => e.kind === 'answer').length;
    threadEvents = events; updateReceipts();
    if (bench.open && benchBody.firstElementChild?.classList.contains('thread-list')) {
      const focused = benchBody.contains(document.activeElement) ? document.activeElement.dataset.reqId : null;
      openThreads();
      if (focused) [...benchBody.querySelectorAll('.receipt')].find(button => button.dataset.reqId === focused)?.focus({ preventScroll: true });
    }
    if (events.filter(e => e.kind === 'answer').length > oldAnswers) notice('A reply arrived. Open it in Replies.');
    // Arrival changes chrome only, never reading DOM, an open answer, or a draft.
  } catch { /* A failed poll keeps the last observed state. */ }
}
function renderEvents(container, events, heading = '') {
  const nodes = [];
  const node = (tag, text, cls) => { const n = document.createElement(tag); n.textContent = cleanText(text); if (cls) n.className = cls; nodes.push(n); return n; };
  if (heading) node('p', 'Link broken · The paragraph changed or the match is ambiguous. It was not attached to the current text.', 'thread-connection broken');
  for (const event of events.filter(e => e.kind === 'ask' || e.kind === 'comment')) {
    node('p', event.kind === 'ask' ? 'Text at the time of the question' : 'Text at the time of the note', 'original-quote-label');
    if (typeof event.quote !== 'string') node('p', 'Original text was not recorded (older record)');
    else node('pre', event.quote, 'original-quote');
    if (event.selected) node('p', 'Selected text: ' + cleanText(event.selected));
    node('p', (event.kind === 'ask' ? 'Question: ' : 'Note: ') + event.text);
    node('p', eventState(event), 'thread-connection');
    for (const answer of events.filter(e => e.req_id === event.req_id && e.kind === 'answer')) node('p', answer.text, 'answer-text');
    const details = document.createElement('details'); details.className = 'thread-details';
    const summary = document.createElement('summary'); summary.textContent = 'Document and surrounding context at the time'; details.append(summary);
    for (const [label, value] of [['Document SHA-256', event.doc_hash], ['Before', event.before], ['After', event.after]]) if (value) { const p = document.createElement('p'); p.textContent = label + ': ' + cleanText(value); details.append(p); }
    nodes.push(details);
  }
  container.replaceChildren(...nodes);
}
function openThread(event) {
  const currentEvent = questions().find(q => q.req_id === event.req_id); if (!currentEvent) return;
  renderEvents(benchBody, related(currentEvent), threadTarget(currentEvent) ? '' : 'changed');
  openWorkbench(threadTarget(currentEvent) ? 'Reply' : 'Text at the time of the question');
}
function openThreads() {
  const list = document.createElement('div'); list.className = 'thread-list';
  if (questions().length) list.append(...questions().map(receipt));
  else { const p = document.createElement('p'); p.textContent = 'No questions yet.'; list.append(p); }
  benchBody.replaceChildren(list); openWorkbench('Questions and replies');
}
setInterval(pollThreads, 2000);
document.addEventListener('visibilitychange', () => { if (!document.hidden) pollThreads(); });

function originalAddress(value) {
  if (typeof value !== 'string') return null;
  try {
    const url = new URL(value, location.href);
    return url.origin === location.origin && !url.username && !url.password && url.pathname === (CFG.base || '') + '/api/raw' && url.searchParams.has('p') ? url.href : null;
  } catch { return null; }
}
function displayFormat(data, name) {
  const labels = { markdown: 'Markdown', source: 'Source view · not executed', converted: 'Converted preview · layout may differ', image: 'Image', unsupported: 'No preview' };
  $('viewKind').textContent = labels[data.view] || labels.unsupported;
  $('paperTitle').textContent = typeof data.title === 'string' ? data.title : name;
  const original = originalAddress(data.original), link = $('originalLink');
  link.hidden = !original || !['converted', 'image', 'source'].includes(data.view); link.removeAttribute('href');
  if (!link.hidden) { link.href = original; link.textContent = data.view === 'source' ? 'Open full source' : data.view === 'image' ? 'Open full-size image' : 'Open original'; }
  $('originalNote').textContent = !original && typeof data.original_note === 'string' ? data.original_note : '';
  $('formatReason').textContent = typeof data.reason === 'string' ? data.reason : '';
  $('formatNotice').hidden = link.hidden && !$('originalNote').textContent && !$('formatReason').textContent;
  $('askNote').hidden = canAsk(); $('askNote').textContent = canAsk() ? '' : askRestriction;
  $('contextKeys').textContent = canAsk() ? 'A Ask · B Back to reading' : 'Enter Paragraph actions · B Back to reading';
  $('shelfKeys').textContent = canAsk() ? 'Enter Paragraph actions · A Ask · B Back to reading' : 'Enter Paragraph actions · B Back to reading';
  if (data.view === 'image') {
    const figure = document.createElement('figure'); figure.className = 'image-view';
    if (original) {
      const enlarge = document.createElement('a'); enlarge.href = original; enlarge.target = '_blank'; enlarge.rel = 'noopener noreferrer'; enlarge.setAttribute('aria-label', 'Open full-size image in a new tab');
      const image = document.createElement('img'); image.src = original; image.alt = 'Original image'; enlarge.append(image); figure.append(enlarge);
      const caption = document.createElement('figcaption'); caption.textContent = typeof data.title === 'string' ? data.title : name; figure.append(caption);
    } else { const reason = document.createElement('p'); reason.textContent = 'Cannot determine the original image URL'; figure.append(reason); }
    $('doc').replaceChildren(figure);
  }
}

async function show(path, options = {}) {
  if (documentData) saveReading();
  const remembered = options.refresh ? pendingAnchor || captureAnchor() : loadAnchor(path);
  const generation = ++rendering; closeWorkbench(false);
  cancelAnimationFrame(restoreFrame); pendingAnchor = null; lastAnchor = null; restoredY = null;
  const doc = $('doc'), name = path.split('/').pop();
  documentData = null; rawBytes = null; markdownCopy = false; selectedBlock = null; selectedText = null; threadEvents = []; updateReceipts();
  $('selectionAction').disabled = true; $('contextAsk').disabled = true;
  $('selectedNumber').textContent = '—'; $('contextNumber').textContent = '—'; $('selectedLabel').textContent = 'Select a paragraph'; $('contextExcerpt').textContent = 'Select a paragraph number to see its text.';
  $('formatNotice').hidden = true; $('askNote').hidden = true;
  notice('Loading document');
  if (options.refresh) cache.delete(parent(path));
  let entry = null;
  try { entry = (await list(parent(path))).find(e => e.name === name); } catch {}
  if (generation !== rendering) return;
  if (!entry || entry.dir) { $('meta').textContent = ''; const error = document.createElement('p'); error.className = 'empty'; error.textContent = 'Cannot open file: ' + path; doc.replaceChildren(error); notice('Cannot open document'); return; }
  current = path; store.set('mdweb.last', path); $('documentTitle').textContent = name;
  $('meta').replaceChildren();
  for (const [text, cls] of [[path.replace(CFG.home, '~'), 'path'], [fmtSize(entry.size), ''], [fmtTime(entry.mtime) + ' modified', '']]) { const span = document.createElement('span'); span.className = cls; span.textContent = text; $('meta').append(span); }
  try {
    const rendered = await fetch(api('doc', path));
    if (!rendered.ok) { const error = await rendered.text(); if (generation !== rendering) return; throw Error(error); }
    const data = await rendered.json(); if (generation !== rendering) return;
    const view = data.view || 'markdown';
    documentData = { ...data, view, blocks: Array.isArray(data.blocks) ? data.blocks : [] };
    // Only original Markdown has byte ranges suitable for exact source copy.
    if (view === 'markdown') {
      if (entry.size > 5 * 1048576) { documentData = { ...documentData, view: 'unsupported', ask: false, blocks: [], reason: 'Files larger than 5 MB are not displayed.' }; }
      else {
        const response = await fetch(api('raw', path)), bytes = new Uint8Array(await response.arrayBuffer());
        if (generation !== rendering) return;
        if (!response.ok) throw Error(new TextDecoder().decode(bytes));
        rawBytes = bytes;
      }
    }
    doc.replaceChildren(); displayFormat(documentData, name);
    if (['markdown', 'source', 'converted'].includes(documentData.view)) {
      doc.innerHTML = DOMPurify.sanitize(typeof data.html === 'string' ? data.html : '');
      doc.querySelectorAll('table').forEach(table => { const wrap = document.createElement('div'); wrap.className = 'tbl'; wrap.tabIndex = 0; wrap.setAttribute('role', 'region'); wrap.setAttribute('aria-label', 'Table · scroll horizontally'); table.replaceWith(wrap); wrap.append(table); });
      blockActions(doc);
      const first = documentData.blocks.find(b => sectionFor(b.id) && !/^Heading/.test(b.kind)) || documentData.blocks.find(b => sectionFor(b.id));
      if (first) selectBlock(first);
    } else {
      $('selectedLabel').textContent = 'No paragraph actions'; $('contextExcerpt').textContent = documentData.view === 'image' ? 'Select the image to open it full size in a new tab.' : 'This format has no selectable paragraphs.';
    }
    await pollThreads();
  } catch (error) { if (generation !== rendering) return; doc.textContent = 'Could not open document: ' + error.message; notice('Could not read document'); return; }
  if (generation !== rendering) return;
  const locator = options.locator || '';
  history[options.history === 'push' ? 'pushState' : 'replaceState']({...((options.history !== 'push' && history.state?.p === path) ? history.state : {}),p:path}, '', (documentData?.feed?.id ? '/d/' + encodeURIComponent(documentData.feed.id) : (CFG.base || '') + '/?p=' + encodeURIComponent(path)) + locator);
  drawCrumbs(path); drawTree(); drawerOpen(false);
  notice([documentData?.host, documentData?.project, documentData?.feed?.agent].filter(Boolean).join(' / ') || 'Read document');
  const preferRemembered = options.refresh || options.history === 'pop' || performance.getEntriesByType('navigation')[0]?.type === 'reload';
  locate(locator, remembered, preferRemembered);
}
function locate(locator, remembered = null, preferRemembered = false) {
  const exact = /^#b(\d+)-(\d+)-(\d+)-([a-f0-9]+)$/.exec(locator), fingerprint = /^#f([a-f0-9]{16})$/.exec(locator);
  if (remembered && (!locator || preferRemembered)) restoreReading(remembered);
  else if (exact || fingerprint) {
    const fp = exact ? exact[4] : fingerprint[1];
    const blocks = documentData?.blocks || [], candidates = blocks.filter(b => b.fingerprint === fp);
    const target = (exact && candidates.find(b => b.id === Number(exact[1]) && b.range[0] === Number(exact[2]) && b.range[1] === Number(exact[3]))) || (candidates.length === 1 ? candidates[0] : null);
    if (target) { sectionFor(target.id)?.scrollIntoView(); selectBlock(target); saveReading(); }
    else { window.scrollTo(0, 0); notice('The linked source changed or the match is ambiguous.'); }
  } else if (locator) {
    let id; try { id = decodeURIComponent(locator.slice(1)); } catch { id = locator.slice(1); }
    document.getElementById(id)?.scrollIntoView(); saveReading();
  } else { window.scrollTo(0, 0); saveReading(); }
}
window.addEventListener('popstate', event => {
  const path = event.state?.p || new URLSearchParams(location.search).get('p') || initialPath;
  if (!path) return;
  if (path === current && documentData) {
    cancelAnimationFrame(restoreFrame); pendingAnchor = null;
    history.replaceState({...history.state,p:path}, '', location.href);
    if (location.hash) locate(location.hash);
    else if (event.state?.reading) restoreReading(event.state.reading);
  } else show(path, {history:'pop', locator:location.hash});
});

function drawerOpen(value) {
  app.classList.toggle('tree-open', value); $('tree').setAttribute('aria-hidden', String(!value)); $('toggle').setAttribute('aria-expanded', String(value));
}
function goRoot(dir) { root = dir; open.clear(); $('filter').value = ''; drawCrumbs(dir); drawTree(); drawerOpen(true); }
$('list').addEventListener('click', event => { const b = event.target.closest('.row'); if (!b) return; if (b.dataset.dir) { open.has(b.dataset.dir) ? open.delete(b.dataset.dir) : open.add(b.dataset.dir); drawTree(); } else show(b.dataset.file, {history:'push'}); });
$('list').addEventListener('dblclick', event => { const b = event.target.closest('.row.dir'); if (b) goRoot(b.dataset.dir); });
$('crumbs').addEventListener('click', event => { const b = event.target.closest('button[data-root]'); if (b) goRoot(b.dataset.root); });
$('doc').addEventListener('click', event => {
  if (event.target.closest('a[href^="#"]')) {
    history.replaceState({...history.state,p:current,reading:captureAnchor()}, '', location.href);
    return;
  }
  const a = event.target.closest('a[href^="' + (CFG.base || '') + '/?p="]'); if (!a) return;
  event.preventDefault(); const dest = new URL(a.href), path = dest.searchParams.get('p'); if (!path) return;
  list(parent(path)).then(es => { const x = es.find(v => v.name === path.split('/').pop()); x && x.dir ? goRoot(path) : show(path, {history:'push', locator:dest.hash}); }).catch(() => show(path, {history:'push', locator:dest.hash}));
});
$('up').onclick = () => { const dir = root; root = parent(root); open.clear(); open.add(dir); drawTree(); };
let filterTimer; $('filter').oninput = () => { clearTimeout(filterTimer); filterTimer = setTimeout(drawTree, 150); };
$('toggle').onclick = () => drawerOpen(!app.classList.contains('tree-open'));
$('scrim').onclick = () => drawerOpen(false);
$('selectionAction').onpointerdown = rememberSelection; $('selectionAction').onclick = () => openActions();
$('contextAsk').onpointerdown = rememberSelection; $('contextAsk').onclick = () => openComposer();
$('answerStatus').onclick = openThreads;
$('refresh').onclick = () => { if (current) show(current, { refresh: true }); };
document.addEventListener('keydown', event => {
  if (event.isComposing || event.ctrlKey || event.metaKey || event.altKey) return;
  const key = event.key.toLowerCase();
  if (key === 'escape') { if (bench.open) closeWorkbench(); else drawerOpen(false); return; }
  if (event.target.closest('input,textarea,select,[contenteditable=true]')) return;
  if (bench.open) { if (key === 'b') { event.preventDefault(); closeWorkbench(); } return; }
  if (key === 'a' && selectedBlock) { event.preventDefault(); rememberSelection(); openComposer(); }
  if (key === 'enter' && event.target === document.body && selectedBlock) { event.preventDefault(); openActions(); }
});
for (let p = parent(current); current && p.length > root.length; p = parent(p)) open.add(p);
if (current) show(current, { locator: location.hash });
else { drawCrumbs(root); drawTree(); $('doc').innerHTML = '<p class="empty">Choose a file from the Documents menu.</p>'; drawerOpen(true); }
