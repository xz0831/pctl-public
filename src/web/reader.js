// PCTL-owned reader. Byte anchors and question delivery follow mdweb's reviewed contract.
(() => {
'use strict';
const reader = document.getElementById('document');
reader.dataset.paragraphActions='false';
let CFG = {base:'', home:'', isolated:''}, active = false, polling = false, threadAgain = false, sourceNotice = '';
const reads = new Set();
async function read(url) {
  const controller = new AbortController(); reads.add(controller);
  const timeout = setTimeout(() => controller.abort(), 15000);
  try { const r = await fetch(url, {credentials:'same-origin', signal:controller.signal}); const bytes = await r.arrayBuffer(); if(r.status===401){PCTL.unauthorized();throw Error('Sign in again');} return new Response(bytes,{status:r.status,headers:r.headers}); }
  finally { clearTimeout(timeout); reads.delete(controller); }
}
function cancelReads() { for (const c of reads) c.abort(); reads.clear(); }
const isMd = n => /\.(md|markdown)$/i.test(n);
const parent = p => p.replace(/\/[^/]+$/, "") || "/";
const join = (d, n) => (d === "/" ? "" : d) + "/" + n;
const threadURL = () => {const q=new URLSearchParams();if(CFG.artifact){q.set('artifact','1');if(CFG.recipient){q.set('recipient',CFG.recipient.agent_id);q.set('run',CFG.recipient.run_id);}}return (CFG.base||'')+'/api/thread'+(q.size?'?'+q:'');};
const api = (what, p) => `${CFG.base || ""}/api/${what}?p=${encodeURIComponent(p)}`;

const cache = new Map();
async function list(dir) {
  if (!cache.has(dir)) {
    const owner = CFG.base;
    const r = await read(api("ls", dir));
    if (!r.ok) throw new Error(await r.text());
    const j = await r.json();
    if (owner !== CFG.base) throw Error('Document owner changed');
    if (cache.size >= 16) cache.delete(cache.keys().next().value);
    cache.set(dir, j.entries.sort((a, b) => (b.dir - a.dir) || a.name.localeCompare(b.name, "ko")));
  }
  return cache.get(dir);
}

// Keep shell references before document headings introduce their own anchor IDs.
const uiElements = new Map([...reader.querySelectorAll('[id]')].map(element => [element.id.replace(/^r-/, ''), element]));
const $ = id => uiElements.get(id);
const app = reader;
const store = { get(k) { try { return localStorage.getItem(k); } catch { return null; } }, set(k, v) { try { localStorage.setItem(k, v); } catch {} } };

let current = "", originalState = null, composerState = null, linking = 0;
let root = current ? parent(current) : "/";

const ICON = {
  dir: '<svg viewBox="0 0 16 16"><path d="M1.5 4.5h4l1.5 1.5h7.5v7.5h-13z"/></svg>',
  md: '<svg viewBox="0 0 16 16"><path d="M3.5 1.5h6l3 3v10h-9z"/><path d="M5.5 8h5M5.5 10.5h5"/></svg>',
  other: '<svg viewBox="0 0 16 16"><path d="M3.5 1.5h6l3 3v10h-9z"/></svg>',
};
async function rowsFor(dir, q = '') {
  let entries;
  try { entries = await list(dir); } catch { const li = document.createElement('li'); li.className = 'empty'; li.textContent = 'Could not open folder'; return [li]; }
  return entries.filter(entry => !q || entry.name.toLowerCase().includes(q)).map(entry => {
    const path = join(dir, entry.name), li = document.createElement('li');
    const button = document.createElement('button');
    button.className = 'row' + (entry.dir ? ' dir' : isMd(entry.name) ? '' : ' other') + (path === current || path === root ? ' on' : '');
    if (entry.dir) { button.dataset.dir = path; button.innerHTML = ICON.dir; }
    else { button.dataset.file = path; button.innerHTML = isMd(entry.name) ? ICON.md : ICON.other; }
    if (path === current || path === root) button.setAttribute('aria-current', 'true');
    const name = document.createElement('span'); name.className = 'nm'; name.textContent = entry.name; button.append(name); li.append(button);
    return li;
  });
}
let drawing = 0;
async function drawTree() {
  const my = ++drawing, dir = root;
  drawCrumbs(dir);
  $('rootName').textContent = dir === '/' ? '/' : dir.split('/').pop(); $('up').disabled = dir === '/';
  const [rows, parents] = await Promise.all([rowsFor(dir, $('filter').value.trim().toLowerCase()), dir === '/' ? [] : rowsFor(parent(dir))]);
  if (my !== drawing || !active) return;
  const empty = document.createElement('li'); empty.className = 'empty'; empty.textContent = $('filter').value ? 'No matching names' : 'Empty folder';
  $('list').replaceChildren(...(rows.length ? rows : [empty]));
  $('parent').replaceChildren(...parents);
  $('parentName').textContent = dir === '/' ? '/' : parent(dir).split('/').pop() || '/';
}
function drawCrumbs(path) {
  const paths = ['/']; let acc = '';
  for (const part of path.split('/').filter(Boolean)) { acc += '/' + part; paths.push(acc); }
  const button = value => {
    const b = document.createElement('button'); b.dataset.root = value;
    b.textContent = value === CFG.home ? '~' : value.split('/').pop() || '/'; b.title = value;
    if (value === path) b.setAttribute('aria-current', 'location');
    return b;
  };
  const nodes = [];
  if (paths.length > 2) {
    const more = document.createElement('details'), summary = document.createElement('summary');
    summary.textContent = '…'; summary.setAttribute('aria-label', 'More ancestor folders');
    const ancestors = document.createElement('div'); ancestors.className = 'ancestors';
    ancestors.append(...paths.slice(0, -2).map(button)); more.append(summary, ancestors); nodes.push(more);
  }
  for (const value of paths.slice(-2)) {
    if (nodes.length) { const sep = document.createElement('span'); sep.textContent = '/'; sep.setAttribute('aria-hidden', 'true'); nodes.push(sep); }
    nodes.push(button(value));
  }
  $('crumbs').replaceChildren(...nodes);
}

function fmtSize(n) { return n < 1024 ? n + " B" : n < 1048576 ? (n / 1024).toFixed(1) + " KB" : (n / 1048576).toFixed(1) + " MB"; }
function fmtTime(s) { const d = new Date(s * 1000), z = n => String(n).padStart(2, "0"); return `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())} ${z(d.getHours())}:${z(d.getMinutes())}`; }

let documentData = null, rawBytes = null, markdownCopy = false, selectedBlock = null, selectedText = null, selectedRange = null;
let threadEvents = [], threadPoll = 0, rendering = 0, returnAnchor = null;
// A plan page's answers (`htmlplan-response`): sent as `respond` threads after the person's Send; the page is told how each went.
let respondFrame = null, respondRetry = null;
const responses = new Map(), RESPOND_MAX = 16384;
// A paragraph's quote shows only its start: laying out a megabyte in that small box holds the page for half a minute.
const QUOTE_MAX = 4000, graphemes = new Intl.Segmenter(undefined, { granularity: 'grapheme' });
// Cut where a character starts, so a syllable written as several code points stays whole.
const preview = text => text.length > QUOTE_MAX ? text.slice(0, graphemes.segment(text).containing(QUOTE_MAX).index) + '…' : text;
function respondStatus(frame, state, text) {
  try { frame?.contentWindow?.postMessage({ type: 'htmlplan-status', state, text: String(text || '').slice(0, 4000) }, '*'); } catch {}
}
function respondState(delivery) {
  if (delivery === "Reached the agent's pane") return ['delivered', 'Reached the session'];
  if (delivery === 'Queued' || delivery === 'Waiting for a human decision · not sent' || delivery === '에이전트가 사람의 결정을 기다리는 중 · 보내지 않음') return ['queued', 'Waiting for the session'];
  if (delivery === 'Typed, not confirmed') return ['delivered', 'Typed in the session; not confirmed'];
  if (delivery === 'No recipient') return ['failed', 'The session that showed this plan is no longer running'];
  if (delivery === 'Held until unblocked' || delivery === 'Held until typing ends') return ['queued', delivery];
  if (delivery === 'Saved') return ['queued', 'Saved'];
  return ['failed', 'Could not confirm delivery'];
}
// The page only proposes an answer; it goes to the session when the person presses Send here, outside
// the page's frame, so a page's own script (on load, on a timer, by clicking itself) delivers nothing.
addEventListener('message', ev => {
  const frame = respondFrame, data = ev.data;
  if (!frame || ev.source !== frame.contentWindow || !data || data.type !== 'htmlplan-response' || typeof data.md !== 'string' || !data.md.trim()) return;
  if (new TextEncoder().encode(data.md).length > RESPOND_MAX) { respondStatus(frame, 'failed', 'Reply is too long (16 KiB maximum)'); return; }
  // A proposal on screen is not replaced, so Send always sends the text the person is looking at.
  if (bench.open && benchBody.firstElementChild?.classList.contains('respond-proposal')) return;
  const path = current, md = data.md, title = typeof data.title === 'string' ? data.title.slice(0, 200) : '';
  const target = document.createElement('p'); target.className = 'destination respond-proposal'; target.textContent = 'To: '+(CFG.artifact?(CFG.recipient?.name||'Choose a showing session in Details'):'The session that showed this plan');
  const quote = document.createElement('blockquote'); quote.textContent = md;
  const hint = document.createElement('p'); hint.className = 'form-status'; hint.textContent = 'This is the reply proposed by the plan page. Select Send to send it to the session.';
  const send = document.createElement('button'); send.type = 'button'; send.className = 'primary submit'; send.textContent = 'Send to session';
  send.onclick = click => {
    if (!click.isTrusted || current !== path) return;
    closeWorkbench(); sendRespond(frame, path, md, title);
  };
  benchBody.replaceChildren(target, quote, hint, send); openWorkbench('Send plan reply');
  respondStatus(frame, 'waiting', 'Select Send in the reader to send');
});
async function sendRespond(frame, path, md, title) {
  // The same text after a failed try keeps its request id, so a lost answer is not sent twice.
  if (!respondRetry || respondRetry.md !== md || respondRetry.path !== path) respondRetry = { md, path, req_id: crypto.randomUUID() };
  const event = { kind: 'respond', req_id: respondRetry.req_id, path, feed_id: null, block_id: 0, range: [0, 0], fingerprint: '', text: md, quote: title, source: 'web', time: 0, selected: null };
  respondStatus(frame, 'queued');
  try {
    const response = await fetch(threadURL(), { method: 'POST', headers: { 'X-PCTL': '1', 'X-MDV': '1', 'Content-Type': 'application/json' }, body: JSON.stringify(event) });
    if (!response.ok) {
      if (response.status === 401) PCTL.unauthorized();
      if ([401, 403, 404, 409, 413, 415, 429].includes(response.status)) respondRetry = null;
      throw new Error(await response.text());
    }
    const result = await response.json(), [state, note] = respondState(result.delivery);
    if (state !== 'failed') { responses.set(event.req_id, { frame, path, answered: false }); respondRetry = null; }
    respondStatus(frame, state, note);
  } catch (error) { respondStatus(frame, 'failed', 'Could not send: ' + cleanText(error.message)); }
}
function respondAnswers(events) {
  for (const [id, r] of responses) {
    const answer = events.find(e => e.req_id === id && e.kind === 'answer');
    if (answer && !r.answered && r.path === current) { r.answered = true; respondStatus(r.frame, 'answered', answer.text); }
  }
}
let pendingAnchor = null, lastAnchor = null, restoreFrame = 0, restoredY = null;
const benchNarrow = matchMedia('(max-width: 1159px)');
const bench = $('workbench'), benchBody = $('workbenchBody');
const askRestriction = 'Questions are not yet available in converted or original views';
const canAsk = () => !!documentData && documentData.ask !== false && documentData.view === 'markdown';
const cleanText = value => String(value || '').replace(/[\x00-\x08\x0b-\x1f\x7f-\x9f]/g, '');
let chromeY = scrollY, lastScrollY = scrollY, noticeUntil = 0;
function revealChrome() { document.documentElement.classList.remove('chrome-hidden'); chromeY = lastScrollY = scrollY; }
const notice = text => { $('readingState').textContent = text; $('readingState').title = text; noticeUntil = performance.now() + 4000; revealChrome(); };
function scrollChrome() {
  const y = scrollY, end = document.documentElement.scrollHeight - innerHeight;
  if (y < 0 || y > end || pendingAnchor) return;
  const previous = lastScrollY; lastScrollY = y;
  if (y < previous || y < 2 || y >= end - 2 || performance.now() < noticeUntil || bench.open ||
      window.getSelection()?.toString() || document.activeElement?.closest('.bar,.statusbar,.selection-shelf')) revealChrome();
  else if (y - chromeY >= 24) { document.documentElement.classList.add('chrome-hidden'); chromeY = y; }
}
document.addEventListener('selectionchange', () => { if (window.getSelection()?.toString()) revealChrome(); });
document.addEventListener('focusin', event => { if (!active) return; if (event.target.closest('.bar,.statusbar,.selection-shelf')) revealChrome(); });
const positionKey = path => 'mdv.read.v1.' + (CFG.machine ? CFG.machine + ':' : '') + path;
function sectionFor(id) { return [...$('doc').querySelectorAll('section[data-b]')].find(s => Number(s.dataset.b) === id); }
function contentFor(id) { return sectionFor(id)?.querySelector('.block-content'); }
function readingEdge() { const css = getComputedStyle(document.documentElement); return document.querySelector('header').getBoundingClientRect().height + parseFloat(css.getPropertyValue('--status-h')) + 12; }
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
  // The narrow folder view hides the document, so retain its saved text anchor.
  if (lastAnchor && app.classList.contains('tree-open') && matchMedia('(max-width:899px)').matches) return lastAnchor;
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
window.addEventListener('scroll', () => { if (!active) return; if (!pendingAnchor) saveReading(); scrollChrome(); }, { passive: true });
window.addEventListener('pagehide', () => saveReading());
window.addEventListener('beforeunload', () => saveReading());
let readingWidth = innerWidth;
window.addEventListener('resize', () => {
  if (innerWidth === readingWidth) return;
  readingWidth = innerWidth;
  if (active && lastAnchor) restoreReading(lastAnchor);
});
if ('scrollRestoration' in history) history.scrollRestoration = 'manual';

function selectBlock(block, selection = null) {
  if (!block || !contentFor(block.id)) return;
  revealChrome(); selectedBlock = block; selectedText = selection; if (!selection) selectedRange = null;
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
  if (block) {
    selectBlock(block, selection.toString());
    const range = selection.getRangeAt(0);
    selectedRange = [textOffset(content, range.startContainer, range.startOffset), textOffset(content, range.endContainer, range.endOffset)];
    return selectedText;
  }
  return null;
}
function openWorkbench(title) {
  revealChrome();
  if (!bench.open) { returnAnchor = captureAnchor(); saveReading(returnAnchor); }
  $('workbenchTitle').textContent = title;
  if (!bench.open) { if (benchNarrow.matches) bench.showModal(); else bench.showModal(); }
}
function closeWorkbench(restore = true) {
  if (!bench.open) return;
  const anchor = returnAnchor; returnAnchor = null;
  bench.close(); composerState = null;
  if (restore && anchor) restoreReading(anchor);
}
$('closeWorkbench').onclick = () => closeWorkbench();
bench.addEventListener('cancel', event => { event.preventDefault(); closeWorkbench(); });
benchNarrow.addEventListener('change', () => {
  if (!bench.open) return;
  const focus = document.activeElement; bench.close();
  if (benchNarrow.matches) bench.showModal(); else bench.showModal();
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
  markdownCopy = markdownCopy && matchesSource(block); check.checked = markdownCopy; check.disabled = !matchesSource(block);
  if (check.disabled && documentData.view === 'markdown') { const changed = document.createElement('p'); changed.textContent = sourceNotice || 'The source changed. Reload before copying Markdown; text copy is available.'; menu.append(changed); }
  if (check.disabled) check.parentElement.title = 'Cannot verify the Markdown source range. You can copy the text.';
  label();
  check.onchange = () => { markdownCopy = check.checked; label(); };
  copy.onclick = () => {
    if (markdownCopy && !matchesSource(block)) { copy.textContent = 'The source changed. Refresh to continue.'; return; }
    copyValue(markdownCopy ? new TextDecoder().decode(rawBytes.slice(...block.range)) : selection || content.innerText, copy);
  };
  menu.querySelector('[data-link]').onclick = e => copyValue(location.origin + CFG.base + '?p=' + encodeURIComponent(current) + '#b' + block.id + '-' + block.range.join('-') + '-' + block.fingerprint, e.currentTarget);
  for (const button of menu.querySelectorAll('[data-thread]')) { button.disabled = !canAsk(); button.onclick = () => openComposer(block, button.dataset.thread, selection); }
  if (!canAsk()) { const reason = document.createElement('p'); reason.className = 'ask-restriction'; reason.textContent = askRestriction; menu.append(reason); }
  benchBody.replaceChildren(quote, menu); openWorkbench('Paragraph actions');
}
function destination() {
  if(CFG.artifact)return CFG.recipient?.name || 'Choose a showing session in Details';
  const project = documentData?.project;
  return project ? `${project} · project main preferred` : 'Document agent · confirmed by server';
}
function openComposer(block = selectedBlock, kind = 'ask', selection = selectedText) {
  if (!block || !documentData) return;
  if (!canAsk()) { notice(askRestriction); return; }
  if(CFG.artifact&&!CFG.recipient&&kind==='ask'){ $('details').open=true;document.getElementById('artifact-recipient')?.focus();notice('Choose a showing session before sending.');return; }
  const path = current, version = rendering, data = documentData;
  composerState = {block: block.id, fingerprint: block.fingerprint, kind, selection};
  const form = document.createElement('form'); form.className = 'composer';
  const target = document.createElement('p'); target.className = 'destination'; target.textContent = kind === 'ask' ? 'To: ' + destination() : 'A note on this document';
  const quote = document.createElement('blockquote'); quote.textContent = preview(selection || contentFor(block.id)?.innerText || '');
  const label = document.createElement('label'); label.htmlFor = 'r-question'; label.textContent = kind === 'ask' ? 'Question' : 'Note';
  const area = document.createElement('textarea'); area.id = 'r-question'; area.maxLength = 2000; area.rows = 5;
  const submit = document.createElement('button'); submit.type = 'submit'; submit.className = 'primary submit'; submit.textContent = kind === 'ask' ? 'Send question' : 'Save note';
  const hint = document.createElement('p'); hint.className = 'form-status'; hint.textContent = kind === 'ask' ? 'Drafts are kept in this browser.' : 'Notes are saved and not sent to an agent.';
  const status = document.createElement('span'); status.className = 'form-status'; status.setAttribute('role', 'status');
  const draftKey = 'mdv.draft.' + (CFG.machine ? CFG.machine + ':' : '') + path + '.' + block.id + '.' + block.fingerprint + '.' + kind + (CFG.artifact?'.'+(CFG.recipient?.agent_id||'unselected')+'.'+(CFG.recipient?.run_id||''): '');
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
      const response = await fetch(threadURL(), { method: 'POST', headers: { 'X-PCTL': '1', 'X-MDV': '1', 'Content-Type': 'application/json' }, body: JSON.stringify(pending) });
      if (!response.ok) {
        if(response.status===401)PCTL.unauthorized();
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
  if (!active || !documentData || document.hidden) return;
  if(polling){threadAgain=true;return;}
  polling = true;
  const path = current, version = rendering, generation = ++threadPoll;
  try {
    const response = await read(api('threads', path)); if (!response.ok) return;
    const events = await response.json();
    if (document.hidden || current !== path || version !== rendering || generation !== threadPoll || !Array.isArray(events)) return;
    if (JSON.stringify(events) === JSON.stringify(threadEvents)) return;
    const oldAnswers = threadEvents.filter(e => e.kind === 'answer').length;
    threadEvents = events; updateReceipts(); respondAnswers(events);
    if (bench.open && benchBody.firstElementChild?.classList.contains('thread-list')) {
      const focused = benchBody.contains(document.activeElement) ? document.activeElement.dataset.reqId : null;
      openThreads();
      if (focused) [...benchBody.querySelectorAll('.receipt')].find(button => button.dataset.reqId === focused)?.focus({ preventScroll: true });
    }
    if (events.filter(e => e.kind === 'answer').length > oldAnswers) notice('A reply arrived. Open it in Replies.');
    // Arrival changes chrome only, never reading DOM, an open answer, or a draft.
  } catch { /* Keep the last observed state. */ } finally { polling = false;if(threadAgain){threadAgain=false;pollThreads();} }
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
document.addEventListener('pctl:updates', e => { if(e.detail?.threads)pollThreads(); });
document.addEventListener('visibilitychange', () => { if (!document.hidden) pollThreads(); });

function displayFormat(data, name) {
  const labels = {markdown:'Markdown', source:'Source preview', converted:'Converted preview', image:'Image', unsupported:'No preview'};
  $('viewKind').textContent = labels[data.view] || labels.unsupported;
  $('paperTitle').textContent = current===CFG.registeredPath ? data.title || name : name;
  $('formatReason').textContent = data.reason || '';
  $('originalNote').textContent = data.original_note || '';
  const link = $('originalLink'); link.hidden = !CFG.isolated; link.removeAttribute('href');
  const registeredPage = CFG.registeredKind === 'page' && current === CFG.registeredPath;
  const raw = api(registeredPage ? 'page' : 'raw', current), isolated = CFG.isolated ? new URL(raw, CFG.isolated).href : null;
  if (isolated) { link.href = isolated + '&download=1'; link.textContent = 'Download'; }
  $('formatNotice').hidden = link.hidden && !data.reason && !data.original_note;
  $('askNote').hidden = canAsk(); $('askNote').textContent = canAsk() ? '' : askRestriction;
  $('contextKeys').textContent = ''; $('shelfKeys').textContent = '';
  const framed = !data.download_only && /\.(html?|svg|pdf)$/i.test(current);
  if (framed) {
    $('viewKind').textContent = /\.pdf$/i.test(current) ? 'PDF' : 'Isolated original';
    $('formatReason').textContent='';
    if (!isolated) { $('doc').textContent = 'The isolated document service is not configured.'; return true; }
    const frame = document.createElement('iframe'); frame.className = 'original-frame'; frame.title = data.title || name;
    frame.referrerPolicy = 'no-referrer'; frame.setAttribute('allow','');
    if (!/\.pdf$/i.test(current)) frame.setAttribute('sandbox',registeredPage ? 'allow-scripts' : '');
    // A registered page may answer its session: the page sees `respond=parent` and posts its answer to this window, which asks the person.
    frame.src = registeredPage ? isolated + '&respond=parent' : isolated; respondFrame = registeredPage ? frame : null; $('doc').replaceChildren(frame);
    $('originalNote').textContent = /\.pdf$/i.test(current) ? 'If the PDF does not display completely, use Download.' : registeredPage ? 'Sealed page. No network, forms or access to PCTL.' : 'Isolated original. Scripts and access to PCTL are disabled.';
    $('formatNotice').hidden = false; return true;
  }
  if (data.view === 'image') {
    const image = document.createElement('img'); image.src = raw; image.alt = data.title || name;
    $('doc').replaceChildren(image); return true;
  }
  return false;
}

// A ```mermaid block is drawn by the sealed renderer of the isolated service: one hidden frame per
// reader page (pele loads once), holding no document. The reader posts it each top-level diagram's
// text and shows the SVG that comes back as an image (`data:`, never live DOM), in the reader's
// colours; the source stays one tap away below it, and shows when no picture comes in 5 s.
// The colours are read where the note is drawn: the reader's paper may differ from the page's.
function diagramColors(doc) {
  const probe = document.createElement('i'); doc.append(probe);
  // A mixed colour computes to `color(srgb r g b)` in fractions, a plain one to `rgb(r, g, b)`.
  const hex = v => {
    probe.style.color = ''; probe.style.color = v; const c = getComputedStyle(probe).color;
    const srgb = /^color\(srgb ([\d.]+) ([\d.]+) ([\d.]+)/.exec(c), rgb = /^rgba?\((\d+), (\d+), (\d+)/.exec(c);
    const parts = srgb ? srgb.slice(1, 4).map(n => Math.round(+n * 255)) : rgb ? rgb.slice(1, 4).map(Number) : null;
    return parts ? parts.map(n => Math.min(255, n).toString(16).padStart(2, '0')).join('') : '';
  };
  const colors = ['var(--ground)', 'var(--ink)', 'color-mix(in srgb, var(--ink) 35%, var(--ground))', 'color-mix(in srgb, var(--ink) 8%, var(--ground))'].map(hex); probe.remove();
  return colors.every(Boolean) ? colors.join(',') : '';
}
// pele's own output limit, and the colours the renderer adds.
const DIAGRAM_MAX = 4000000 + 1024, DIAGRAM_WAIT = 5000;
let renderer = null, diagramShow = null;
function rendererFrame() {
  if (renderer) return renderer;
  const frame = document.createElement('iframe'); frame.hidden = true; frame.title = 'Diagram renderer';
  frame.referrerPolicy = 'no-referrer'; frame.setAttribute('allow', ''); frame.setAttribute('sandbox', 'allow-scripts');
  const loaded = new Promise(resolve => frame.addEventListener('load', resolve, { once: true }));
  frame.src = new URL('/diagram-renderer', CFG.isolated).href;
  document.body.append(frame);
  renderer = { frame, loaded };
  return renderer;
}
function diagramState(job, text) {
  clearTimeout(job.timer); job.state.textContent = text; job.source.open = true;
}
function drawDiagrams(doc) {
  diagramShow = null;
  if (!CFG.isolated || documentData.view !== 'markdown') return;
  const colors = diagramColors(doc), jobs = new Map();
  for (const pre of doc.querySelectorAll('section[data-b] pre.mermaid')) {
    const section = pre.closest('section[data-b]'), b = Number(section.dataset.b);
    // A fence inside a quote or a list belongs to that block, which is no diagram: its text stays.
    if (documentData.blocks.find(x => x.id === b)?.kind !== 'Mermaid') continue;
    const figure = document.createElement('figure'); figure.className = 'diagram';
    const state = document.createElement('p'); state.className = 'diagram-state'; state.textContent = 'Drawing the diagram…';
    const source = document.createElement('details'); source.className = 'diagram-source';
    const summary = document.createElement('summary'); summary.textContent = 'Diagram source';
    pre.replaceWith(figure); source.append(summary, pre); figure.append(state, source);
    const job = { b, text: pre.textContent, figure, state, source };
    job.timer = setTimeout(() => diagramState(job, 'Diagram not drawn: no picture came in 5 s.'), DIAGRAM_WAIT);
    jobs.set(b, job);
  }
  if (!jobs.size) return;
  const id = crypto.randomUUID(), r = rendererFrame();
  diagramShow = { id, jobs };
  r.loaded.then(() => {
    if (diagramShow?.id !== id) return;
    for (const job of jobs.values()) r.frame.contentWindow.postMessage({ id, b: job.b, text: job.text, c: colors }, '*');
  });
}
// Only the renderer's answer to this showing, for a block it was asked, is taken; anything else changes nothing.
addEventListener('message', ev => {
  const m = ev.data, job = renderer && ev.source === renderer.frame.contentWindow && m && diagramShow && m.id === diagramShow.id
    && Number.isInteger(m.b) ? diagramShow.jobs.get(m.b) : null;
  if (!job || job.done) return;
  if (typeof m.svg === 'string' && m.svg.length <= DIAGRAM_MAX) {
    job.done = true; clearTimeout(job.timer);
    const img = document.createElement('img'); img.alt = 'Diagram';
    img.onerror = () => diagramState(job, 'Diagram not drawn: the picture did not load.');
    img.src = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(m.svg);
    job.state.replaceWith(img);
  } else if (typeof m.error === 'string') {
    job.done = true; diagramState(job, 'Diagram not drawn: ' + m.error.slice(0, 200));
  }
});

function snapshotOriginal() {
  rememberSelection();
  const selection = getSelection(), range = selection?.rangeCount ? selection.getRangeAt(0) : null;
  const content = selectedBlock && contentFor(selectedBlock.id);
  return {block: selectedBlock?.id, fingerprint: selectedBlock?.fingerprint, text: selectedText,
    range: range && !range.collapsed && content?.contains(range.startContainer) && content.contains(range.endContainer)
      ? [textOffset(content, range.startContainer, range.startOffset), textOffset(content, range.endContainer, range.endOffset)] : selectedRange,
    composer: bench.open ? composerState : null};
}
function restoreOriginal(state) {
  if (!state) return;
  const block = documentData.blocks.find(b => b.id === state.block && b.fingerprint === state.fingerprint);
  if (!block) return;
  selectBlock(block, state.text);
  selectedRange = state.range;
  if (state.range) {
    const content = contentFor(block.id), start = rangeAt(content, state.range[0]), end = rangeAt(content, state.range[1]);
    if (start && end) { start.setEnd(end.startContainer, end.startOffset); getSelection().removeAllRanges(); getSelection().addRange(start); }
  }
  if (state.composer) openComposer(block, state.composer.kind, state.composer.selection);
}
function readFailure(path, error, options) {
  PCTL.documentHistory(path, options, options.locator || '', null);
  const text = document.createElement('p'); text.textContent = 'Could not read ' + path + ': ' + error;
  const retry = document.createElement('button'); retry.textContent = 'Retry'; retry.onclick = () => show(path, {refresh:true});
  $('doc').replaceChildren(text, retry); notice('Could not read this file. Retry or Return to the original.');
}
async function show(path, options = {}) {
  linking++;
  if (documentData) { saveReading(); if (current === CFG.registeredPath) originalState = snapshotOriginal(); }
  if (options.history === 'push') PCTL.rememberReading(captureAnchor());
  const remembered = (options.refresh && (pendingAnchor || (atRestoredPosition() ? lastAnchor : captureAnchor()))) || loadAnchor(path);
  if (options.history === 'push' && matchMedia('(max-width:899px)').matches) drawerOpen(false);
  cancelReads(); const generation = ++rendering; closeWorkbench(false);
  cancelAnimationFrame(restoreFrame); pendingAnchor = null; lastAnchor = null; restoredY = null;
  const doc = $('doc'), name = path.split('/').pop(); reader.dataset.paragraphActions='false'; doc.textContent='Loading…';
  current = path; $('documentTitle').textContent = name; $('source').textContent = path; $('source').title = path;
  $('return').hidden = path === CFG.registeredPath; $('return').title = 'Return to ' + CFG.registeredPath;
  sourceNotice = ''; documentData = null; rawBytes = null; markdownCopy = false; selectedBlock = null; selectedText = null; threadEvents = []; updateReceipts();
  $('selectionAction').disabled = true; $('contextAsk').disabled = true;
  $('selectedNumber').textContent = '—'; $('contextNumber').textContent = '—'; $('selectedLabel').textContent = 'Select a paragraph'; $('contextExcerpt').textContent = 'Select a paragraph number to see its text.';
  $('formatNotice').hidden = true; $('askNote').hidden = true;
  notice('Loading document');
  if (options.refresh) cache.delete(parent(path));
  let entry = null;
  try { entry = (await list(parent(path))).find(e => e.name === name); } catch {}
  if (generation !== rendering) return;
  if (!entry || entry.dir) { $('meta').textContent = ''; readFailure(path, 'File unavailable', options); return; }
  current = path; store.set('mdweb.last', path); $('documentTitle').textContent = name;
  $('meta').replaceChildren();
  for (const [text, cls] of [[path.replace(CFG.home, '~'), 'path'], [fmtSize(entry.size), ''], [fmtTime(entry.mtime) + ' modified', '']]) { const span = document.createElement('span'); span.className = cls; span.textContent = text; $('meta').append(span); }
  try {
    let data;
    if (CFG.registeredKind==='other' && path===CFG.registeredPath) {
      data={view:'unsupported',ask:false,blocks:[],download_only:true,title:name,reason:'This file does not match a supported format. Download to inspect it.'};
    } else {
      const rendered = await read(api('doc', path));
      if (!rendered.ok) { const error = await rendered.text(); if (generation !== rendering) return; throw Error(error); }
      data = await rendered.json();
    }
    if (generation !== rendering) return;
    const view = data.view || 'markdown';
    if(data.retained)notice('Retained copy · original unavailable');
    documentData = { ...data, view, blocks: Array.isArray(data.blocks) ? data.blocks : [] };
    // Only original Markdown has byte ranges suitable for exact source copy.
    if (view === 'markdown') {
      if (entry.size > 5 * 1048576) { documentData = { ...documentData, view: 'unsupported', ask: false, blocks: [], reason: 'Files larger than 5 MB are not displayed.' }; }
      else {
        try {
          const response = await read(api('source', path));
          if (generation !== rendering) return;
          if (!response.ok) { sourceNotice = await response.text(); }
          else { const v = await response.json(); rawBytes = Uint8Array.from(atob(v.bytes), c => c.charCodeAt(0)); }
        } catch (e) { if (generation !== rendering) return; sourceNotice = 'Markdown copy unavailable: ' + e.message; }

      }
    }
    if (generation !== rendering) return;
    doc.replaceChildren(); const isolatedView = displayFormat(documentData, name);
    if (!isolatedView && ['markdown', 'source', 'converted'].includes(documentData.view)) {
      doc.innerHTML = DOMPurify.sanitize(typeof data.html === 'string' ? data.html : '', {FORBID_TAGS:['style','svg','math','iframe','object','embed','form','input','button','textarea','select'], FORBID_ATTR:['style','name']});
      for (const image of doc.querySelectorAll('img')) {
        const url = new URL(image.getAttribute('src') || '', location.href);
        if (url.origin !== location.origin || url.pathname !== CFG.base + '/api/raw') image.replaceWith(document.createTextNode(image.alt));
      }
      for (const link of doc.querySelectorAll('a')) {
        const value = link.getAttribute('href') || '', url = new URL(value, location.href);
        if (!['http:','https:'].includes(url.protocol) || value.startsWith('//')) link.removeAttribute('href');
        else if (url.origin !== location.origin) { link.target = '_blank'; link.rel = 'noopener noreferrer'; }
      }
      doc.querySelectorAll('table').forEach(table => { const wrap = document.createElement('div'); wrap.className = 'tbl'; wrap.tabIndex = 0; wrap.setAttribute('role', 'region'); wrap.setAttribute('aria-label', 'Table · scroll horizontally'); table.replaceWith(wrap); wrap.append(table); });
      doc.querySelectorAll('pre').forEach(pre => { pre.tabIndex=0; pre.setAttribute('role','region'); pre.setAttribute('aria-label','Code — scroll horizontally'); });
      blockActions(doc); drawDiagrams(doc);
      const first = documentData.blocks.find(b => sectionFor(b.id) && !/^Heading/.test(b.kind)) || documentData.blocks.find(b => sectionFor(b.id));
      if (first) selectBlock(first);
    } else {
      $('selectedLabel').textContent = 'No paragraph actions'; $('contextExcerpt').textContent = documentData.view === 'image' ? 'Select the image to open it full size in a new tab.' : 'This format has no selectable paragraphs.';
    }
    reader.dataset.paragraphActions=String(!!doc.querySelector('section[data-b] .actions'));
    pollThreads();
    if (sourceNotice) notice(sourceNotice);
  } catch (error) { if (generation !== rendering) return; readFailure(path, error.message, options); return; }
  if (generation !== rendering) return;
  const locator = options.locator || '';
  PCTL.documentHistory(path, options, locator, captureAnchor());
  drawTree();
  notice(sourceNotice || [documentData?.host, documentData?.project].filter(Boolean).join(' / ') || 'Read document');
  const preferRemembered = options.refresh || options.history === 'pop' || performance.getEntriesByType('navigation')[0]?.type === 'reload';
  locate(locator, remembered, preferRemembered);
  if (path === CFG.registeredPath) restoreOriginal(originalState);
}
function locate(locator, remembered = null, preferRemembered = false) {
  const exact = /^#b(\d+)-(\d+)-(\d+)-([a-f0-9]+)$/.exec(locator), fingerprint = /^#f([a-f0-9]{16})$/.exec(locator);
  const line = /^#L([1-9]\d*)(?:-L?([1-9]\d*))?$/.exec(locator);
  if (remembered && (!locator || preferRemembered)) restoreReading(remembered);
  else if (line && rawBytes) {
    let number = 1, offset = 0;
    for (; offset < rawBytes.length && number < Number(line[1]); offset++) if (rawBytes[offset] === 10) number++;
    const target = documentData?.blocks.find(b => b.range[1] > offset);
    if (target) { sectionFor(target.id)?.scrollIntoView(); selectBlock(target); saveReading(); }
    else notice('Linked line is unavailable in this document.');
  }
  else if (exact || fingerprint) {
    const fp = exact ? exact[4] : fingerprint[1];
    const blocks = documentData?.blocks || [], candidates = blocks.filter(b => b.fingerprint === fp);
    const target = (exact && candidates.find(b => b.id === Number(exact[1]) && b.range[0] === Number(exact[2]) && b.range[1] === Number(exact[3]))) || (candidates.length === 1 ? candidates[0] : null);
    if (target) { sectionFor(target.id)?.scrollIntoView(); selectBlock(target); saveReading(); }
    else { window.scrollTo(0, 0); notice('The linked source changed or the match is ambiguous.'); }
  } else if (locator) {
    let id; try { id = decodeURIComponent(locator.slice(1)); } catch { id = locator.slice(1); }
    [...$('doc').querySelectorAll('[id]')].find(e => e.id === id)?.scrollIntoView(); saveReading();
  } else { window.scrollTo(0, 0); saveReading(); }
}

const filesKey = () => 'mdv.files.v1.' + CFG.base;
function drawerOpen(value, remember = true) {
  const anchor = pendingAnchor || (atRestoredPosition() ? lastAnchor : captureAnchor());
  if (anchor) saveReading(anchor);
  app.classList.toggle('tree-open', value); $('tree').setAttribute('aria-hidden', String(!value)); $('toggle').setAttribute('aria-expanded', String(value));
  if (remember) store.set(filesKey(), value ? '1' : '0');
  $('toggle').textContent = value ? 'Preview' : 'Folder';
  revealChrome();
  const version = rendering;
  if (anchor && (!value || matchMedia('(min-width:900px)').matches)) requestAnimationFrame(() => { if (active && documentData && version === rendering) restoreReading(anchor); });
}
function goRoot(dir) { linking++; root = dir; $('filter').value = ''; drawTree(); drawerOpen(true); }
function browseClick(event) {
  const b = event.target.closest('button.row'); if (!b) return;
  if (b.dataset.dir) goRoot(b.dataset.dir);
  else show(b.dataset.file, {history:'push'});
}
$('list').addEventListener('click', browseClick);
$('parent').addEventListener('click', browseClick);
$('crumbs').addEventListener('click', event => { const b = event.target.closest('button[data-root]'); if (b) goRoot(b.dataset.root); });
$('doc').addEventListener('click', event => {
  if (event.target.closest('a[href^="#"]')) {
    PCTL.rememberReading(captureAnchor());
    return;
  }
  const a = event.target.closest('a[href]'); if (!a) return;
  const dest = new URL(a.href); if (dest.origin !== location.origin || dest.pathname !== CFG.base + '/') return;
  const path = dest.searchParams.get('p'); if (!path) return; event.preventDefault();
  const generation = ++linking;
  const follow = es => { if (!active || generation !== linking) return; const x = es.find(v => v.name === path.split('/').pop()); x && x.dir ? goRoot(path) : show(path, {history:'push', locator:dest.hash}); };
  list(parent(path)).then(follow, () => follow([]));
});
$('up').onclick = () => goRoot(parent(root));
let filterTimer; $('filter').oninput = () => { clearTimeout(filterTimer); filterTimer = setTimeout(drawTree, 150); };
$('toggle').onclick = () => drawerOpen(!app.classList.contains('tree-open'));
$('scrim').onclick = () => drawerOpen(false);
$('closeFiles').onclick = () => drawerOpen(false);
$('return').onclick = () => show(CFG.registeredPath, {history:'push'});
$('selectionAction').onpointerdown = rememberSelection; $('selectionAction').onclick = () => openActions();
$('contextAsk').onpointerdown = rememberSelection; $('contextAsk').onclick = () => openComposer();
$('answerStatus').onclick = openThreads;
$('refresh').onclick = () => { if (current) show(current, { refresh: true }); };
document.addEventListener('keydown', event => {
  if (!active || event.isComposing || event.ctrlKey || event.metaKey || event.altKey) return;
  const key = event.key.toLowerCase();
  if (key === 'escape') { if (bench.open) closeWorkbench(); else drawerOpen(false); return; }
  if (event.target.closest('input,textarea,select,[contenteditable=true]')) return;
  if (bench.open) { if (key === 'b') { event.preventDefault(); closeWorkbench(); } return; }
  if (key === 'a' && selectedBlock) { event.preventDefault(); rememberSelection(); openComposer(); }
  if (key === 'enter' && event.target === document.body && selectedBlock) { event.preventDefault(); openActions(); }
});

window.PCTLReader = {
  async open(config, path, options = {}) {
    linking++;
    const changed = CFG.base !== config.base || CFG.registeredPath !== config.registeredPath;
    if (changed) { saveReading(); documentData = null; cancelReads(); drawing++; cache.clear(); current = ''; }
    const entering = changed || !active;
    CFG = config; active = true;
    $('details').open=false;
    const tools=reader.querySelector('.reader-tools'),notice=reader.querySelector('.reader-notice');
    if(config.artifact)$('details').append(tools,notice);else {reader.prepend(notice);reader.prepend(tools);}
    if (entering) { originalState = null; root = parent(path); drawerOpen(store.get(filesKey()) === '1', false); }
    if (options.browse !== undefined) drawerOpen(options.browse);
    if (!changed && current === path && documentData && options.history === 'pop') {
      if (location.hash) locate(location.hash);
      else if (history.state?.reading) restoreReading(history.state.reading);
      return;
    }
    await show(path, options);
  },
  leave() {
    linking++;
    saveReading(); originalState=null; active=false; documentData=null; rendering++; drawing++; closeWorkbench(false); cancelReads(); cancelAnimationFrame(restoreFrame);
    // Unload isolated viewers so their scripts and PDF plugins end when the person leaves.
    $('doc').replaceChildren(); benchBody.replaceChildren(); rawBytes=null; selectedBlock=null; selectedText=null; threadEvents=[]; cache.clear();
    document.documentElement.classList.remove('chrome-hidden');
  },
  notice: text => { if (active) notice(text); },
  anchor: () => atRestoredPosition() ? lastAnchor : captureAnchor(),
};
})();
