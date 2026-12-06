'use strict';
// Remove tokens saved by older pages; authentication now uses an HttpOnly cookie.
const shellElements = new Map([...document.querySelectorAll('[id]')].map(e => [e.id,e]));
const $ = id => shellElements.get(id);
try { localStorage.removeItem('pctl-token'); } catch (e) { /* private mode */ }

let current = null, authenticated = false;
let currentMachine = '', currentSession = null;
let updateStream=null, updateHealthy=false, updateRetry=null, updateFallback=null, updateHeartbeat=null;
let updateBackoff=1000, updatePending=new Set(), updateWork=null, updateLastRead=-Infinity, updating=false;
let updatePage=null,targetRequest=null,updateEvictedUntil=0;
let updateTarget='', hiddenUpdateTimer=null, hiddenSuspended=false, streamFrame=null, streamFrameVersion=0, streamDraw=0;
const CATALOG_KINDS=['sessions','projects','documents'];
const CATALOG_VERSION=Symbol('catalog version'),catalogVersions=new Map();
let updateCatalogs=false,catalogEpoch='';
const UPDATE_KINDS=['catalog','screen','conversation','threads'];
function stopUpdates() {
  updateStream?.close();updateStream=null;updateHealthy=false;updateTarget='';updatePage=null;targetRequest=null;
  updateCatalogs=false;
  clearTimeout(updateRetry);clearTimeout(updateHeartbeat);clearInterval(updateFallback);clearTimeout(updateWork);clearTimeout(hiddenUpdateTimer);
  updateRetry=updateHeartbeat=updateFallback=updateWork=hiddenUpdateTimer=null;updatePending.clear();
}
function requestUpdates(kinds=UPDATE_KINDS) {
  for(const kind of kinds)updatePending.add(kind);
  if(document.hidden||!authenticated||updating||updateWork)return;
  updateWork=setTimeout(async()=>{
    updateWork=null;if(document.hidden||!authenticated)return;
    updating=true;updateLastRead=performance.now();
    const kinds=new Set(updatePending);updatePending.clear();const reads=[];
    const catalogs=kinds.has('catalog')?CATALOG_KINDS:CATALOG_KINDS.filter(kind=>kinds.has(kind));
    if(catalogs.length)reads.push(reloadSessions([''],catalogs));
    if(kinds.has('screen')&&!currentMachine)reads.push(refresh());
    else if(kinds.has('conversation')&&!currentMachine)reads.push(pollConversation());
    if(kinds.has('threads')&&document.body.dataset.page==='document'&&!activeDocument?.machine)document.dispatchEvent(new CustomEvent('pctl:updates',{detail:{threads:true}}));
    try {await Promise.allSettled(reads);}finally{updating=false;if(updatePending.size)requestUpdates([]);}
  },Math.max(0,250-(performance.now()-updateLastRead)));
}
function fallbackUpdates() {
  if(document.hidden||!authenticated)return;
  if(!updateHealthy)requestUpdates();
  // Remote bridges without transcript/thread notifications retain their slow fallback.
  for(const owner of computers)refreshOwner(owner,dataLoading);
  if(currentMachine)refresh();
  if(document.body.dataset.page==='document'&&activeDocument?.machine)document.dispatchEvent(new CustomEvent('pctl:updates',{detail:{threads:true}}));
}
function applyStreamFrame() {
  streamDraw=0;
  if(document.hidden||!streamFrame||!latest||currentMachine||$('view').hidden)return;
  if(streamFrame.agent_id!==currentSession?.agent_id||streamFrame.run!==latest.run)return;
  latest={...latest,text:streamFrame.text};if(following)drawLatest();
}
function startUpdates() {
  if(!authenticated||hiddenSuspended)return;
  if(document.hidden&&!hiddenUpdateTimer)hiddenUpdateTimer=setTimeout(()=>{hiddenSuspended=true;stopUpdates();},30000);
  if(computers.length&&!updateFallback)updateFallback=setInterval(fallbackUpdates,15000);
  const selected=!currentMachine&&current&&!$('view').hidden?currentSession:null;
  const target={agent:selected?.agent_id||'',run:selected?.run_id||'',frames:!!selected&&!$('screen').hidden};
  const key=JSON.stringify([target.agent,target.run,target.frames]);
  if(updateStream){
    if(updatePage&&key!==updateTarget&&!targetRequest){
      const request={source:updateStream,key};targetRequest=request;streamFrame=null;
      api('/api/stream-target',{page:updatePage,...target}).then(()=>{
        if(updateStream===request.source)updateTarget=key;
      }).catch(()=>{if(updateStream===request.source)request.source.onerror?.();}).finally(()=>{
        if(targetRequest===request){targetRequest=null;startUpdates();}
      });
    }
    return;
  }
  if(updateRetry||updateEvictedUntil)return;
  updateTarget=key;
  updateCatalogs=false;
  const query=new URLSearchParams({updates:'1',catalogs:'1',agent:target.agent,run:target.run,frames:target.frames?'1':'0'});
  const source=new EventSource('/api/stream?'+query);updateStream=source;
  const lost=()=>{
    if(updateStream!==source)return;
    const wasHealthy=updateHealthy;
    source.close();updateStream=null;updatePage=null;targetRequest=null;updateHealthy=false;clearTimeout(updateHeartbeat);
    if(hiddenSuspended||updateEvictedUntil)return;
    if(wasHealthy)requestUpdates(['catalog']);
    if(!updateFallback)updateFallback=setInterval(fallbackUpdates,15000);
    updateRetry=setTimeout(()=>{updateRetry=null;startUpdates();},updateBackoff);updateBackoff=Math.min(updateBackoff*2,30000);
  };
  const alive=()=>{
    if(updateStream!==source)return false;
    clearTimeout(updateHeartbeat);updateHeartbeat=setTimeout(lost,45000);updateHealthy=true;updateBackoff=1000;
    if(!computers.length){clearInterval(updateFallback);updateFallback=null;}return true;
  };
  source.addEventListener('updates',e=>{
    if(!alive())return;
    try {
      const value=JSON.parse(e.data),changes=value.changes;
      if(value.catalogs===true&&typeof value.catalog_epoch==='string'){
        updateCatalogs=true;
        if(catalogEpoch!==value.catalog_epoch){catalogEpoch=value.catalog_epoch;catalogVersions.clear();}
      }
      if(typeof value.page==='string'){updatePage=value.page;startUpdates();}
      if(!changes||typeof changes!=='object'||Array.isArray(changes))throw Error('invalid update');
      const read=[];
      if(changes.resync)read.push(...UPDATE_KINDS);
      if(changes.catalog){
        const kinds=changes.catalog;
        read.push(...(Array.isArray(kinds)&&kinds.length&&kinds.every(kind=>CATALOG_KINDS.includes(kind))?kinds:['catalog']));
      }
      if(changes.state&&!updateCatalogs)read.push('catalog');
      if(!currentMachine){
        if(changes.state?.includes(currentSession?.agent_id))read.push('screen');
        if(changes.conversation?.includes(currentSession?.agent_id))read.push('conversation');
      }
      if(changes.threads)read.push('threads');requestUpdates(read);
    }catch{lost();}
  });
  source.addEventListener('catalog',e=>{
    if(!alive())return;
    try {
      const {kind,value,version}=JSON.parse(e.data),index=CATALOG_KINDS.indexOf(kind);
      if(!updateCatalogs||index<0||!value||typeof version!=='string')throw Error('invalid catalog frame');
      Object.defineProperty(value,CATALOG_VERSION,{value:version});
      const data=[null,null,null,beginOwnerRead('')];data[index]=value;receivedOwner('',...data);
    }catch{lost();}
  });
  source.addEventListener('frame',e=>{
    if(!alive())return;
    try {
      const frame=JSON.parse(e.data);
      if(currentMachine||$('screen').hidden||frame.agent_id!==currentSession?.agent_id||frame.run!==currentSession?.run_id||typeof frame.text!=='string')return;
      streamFrame=frame;streamFrameVersion++;
      if(!document.hidden&&!streamDraw)streamDraw=requestAnimationFrame(applyStreamFrame);
    }catch{lost();}
  });
  source.addEventListener('evicted',()=>{if(updateStream!==source)return;updateEvictedUntil=Date.now()+30000;source.close();updateStream=null;updatePage=null;targetRequest=null;updateHealthy=false;clearTimeout(updateHeartbeat);if(!updateFallback)updateFallback=setInterval(fallbackUpdates,15000);});
  source.addEventListener('ping',alive);source.onerror=lost;
  updateHeartbeat=setTimeout(lost,15000);
  if(!updateFallback)updateFallback=setInterval(fallbackUpdates,15000);
}
let viewing = 0;
let screenRequest = 0;
let screenPoll = null;
let screenDone = Promise.resolve(), screenAgain = null, conversationAgain = false;
let following = true;
let latest = null;
let blocked = true;
let stopped = false;
// A dialog's choice counts once it has been on screen a moment: a tap aimed at what was there just
// before it appeared, moved or opened again (a new dialog, the folded bar, a look switch, the pane
// to the conversation) must not answer it.
let answerArmed = 0, confirmationArmed = 0, confirmationTimer = null, sheetAt = '';
function patternDialog() {
  if(shownDialog?.confirm_key)return shownDialog;
  return latest?.dialog_cut_off&&latest.dialog?.confirm_key?{...latest.dialog,run:latest.run}:null;
}
let answerAppearanceTimer = null;
function armAnswer() {
  answerArmed = performance.now() + 400;
  $('answer').dataset.arming='true';
  clearTimeout(answerAppearanceTimer);
  answerAppearanceTimer=setTimeout(()=>{delete $('answer').dataset.arming;answerAppearanceTimer=null;},400);
  confirmationArmed = patternDialog() ? performance.now() + 1000 : 0;
  clearTimeout(confirmationTimer);
  if (confirmationArmed) confirmationTimer = setTimeout(controls,1000);
}
function sheetMoved() {
  const at = document.body.dataset.look + (conversationEl().hidden ? ':pane' : ':conversation');
  if (at !== sheetAt) {
    sheetAt = at; armAnswer();
    if([earlyConfirmation,earlyAnswer,selectionHint].includes($('note').textContent))terminalNote(blocked&&!shownDialog?(conversationEl().hidden?BLOCKED:CHAT_BLOCKED):'');
  }
}
const controlPresses = new WeakMap();
let activeControlPress = null;
const earlyConfirmation = 'Read the pattern, then tap again.';
const earlyAnswer = 'Wait a moment, then tap again.';
const selectionHint = 'Check the selection, then tap to confirm.';
function confirmsPattern(key,screen=false) { const dialog=patternDialog();return !!dialog && key===(screen?'Enter':dialog.confirm_key); }
function pressIdentity(button) {
  const screen=!!button.closest('#keys'),shown=confirmsPattern(button.dataset.key,screen)&&!latest?.dialog_cut_off?patternDialog():screen?latest?.seen:shownDialog;
  return JSON.stringify([viewing,shown?.run,shown?.inputs,shown?.text]);
}
function earlyPressNote(confirming) {
  if (!navigationReceipt(latest?.run)) terminalNote(latest?.dialog_cut_off?CUT_OFF:confirming?earlyConfirmation:earlyAnswer);
}
function beginControlPress(event) {
  const button=event.target.closest?.('#answer button[data-key],#keys button[data-key]');
  if (!button) return;
  if (event.type==='keydown' && (!['Enter',' '].includes(event.key)||event.repeat)) return;
  if (event.isPrimary===false || event.touches?.length>1) { if(activeControlPress)activeControlPress.eligible=false;return; }
  if (event.type==='touchstart' && activeControlPress?.active && activeControlPress.button===button) return;
  const confirming=confirmsPattern(button.dataset.key,!!button.closest('#keys'));
  const at=event.timeStamp>performance.timeOrigin?event.timeStamp-performance.timeOrigin:event.timeStamp;
  const eligible=!document.hidden && at>=answerArmed && (!confirming||at>=confirmationArmed);
  activeControlPress={button,at,identity:pressIdentity(button),eligible,active:true,keyboard:event.type==='keydown',consumed:false};
  controlPresses.set(button,activeControlPress);
  if(!eligible)earlyPressNote(confirming);
}
for(const name of ['pointerdown','touchstart','keydown'])document.addEventListener(name,beginControlPress,{capture:true,passive:true});
for(const name of ['pointerup','touchend','keyup'])document.addEventListener(name,()=>{if(activeControlPress)activeControlPress.active=false;},{capture:true,passive:true});
for(const name of ['pointercancel','touchcancel'])document.addEventListener(name,()=>{if(activeControlPress){activeControlPress.active=false;activeControlPress.eligible=false;}},{capture:true,passive:true});
function pressAllowed(key,event,screen=false) {
  const confirming=confirmsPattern(key,screen),button=event?.currentTarget,press=button&&controlPresses.get(button);
  if (event && (event.detail>0||event.pointerType||press?.keyboard)) {
    if(!press||press.consumed||!press.eligible||press.at<answerArmed||confirming&&press.at<confirmationArmed||!button.isConnected||press.identity!==pressIdentity(button)){earlyPressNote(confirming);return false;}
    press.consumed=true;
  }
  if(performance.now()<answerArmed || confirming&&(document.hidden||performance.now()<confirmationArmed)){earlyPressNote(confirming);return false;}
  return true;
}
let sending = false;
const drafts = new Map();
const draftStorage = 'pctl.drafts.v1';
try {
  const saved=JSON.parse(sessionStorage.getItem(draftStorage)||'[]');
  if(Array.isArray(saved))for(const entry of saved)if(Array.isArray(entry)&&entry.length===2&&typeof entry[0]==='string'&&entry[1]&&typeof entry[1].text==='string')drafts.set(...entry);
} catch {}
function storeDraft(key,update) {
  const record={text:'',...drafts.get(key),...update};
  if(record.text||record.attachments?.length||record.attempt)drafts.set(key,record);else drafts.delete(key);
  try {sessionStorage.setItem(draftStorage,JSON.stringify([...drafts]));return true;} catch {return false;}
}
const keyButtons = [...document.querySelectorAll('#keys button')];
for (const key of ['1','2','3','4','5','6','7','8','9','0']) {
  const b = document.createElement('button'); b.type = 'button'; b.dataset.key = key;
  b.dataset.fallback = 'true'; b.setAttribute('aria-label', key === 'BTab' ? 'Shift Tab' : key); b.textContent = key === 'BTab' ? '⇤' : key; b.hidden = true;
  $('keys').append(b); keyButtons.push(b);
}
const fallbackOpen = document.createElement('button'); fallbackOpen.type='button'; fallbackOpen.id='fallback-open';
fallbackOpen.textContent='Open terminal keys'; fallbackOpen.hidden=true;
fallbackOpen.onclick=()=>{$('to-pane').click();armAnswer();};
$('waiting-controls').append(fallbackOpen);
let fallbackIdentity = null, numericKeys = false;
const fallbackDigits = document.createElement('button'); fallbackDigits.type='button'; fallbackDigits.id='fallback-digits';fallbackDigits.hidden=true;
fallbackDigits.textContent='0–9';fallbackDigits.setAttribute('aria-label','Show digit keys');
Object.assign(fallbackDigits.style,{minWidth:'44px',minHeight:'44px',padding:'0 6px',margin:'0'});
fallbackDigits.onclick=()=>{numericKeys=!numericKeys;armAnswer();controls();};
$('terminal-controls').append(fallbackDigits);
const opButtons = [...document.querySelectorAll('#session-ops button[data-op]')];
// Web viewers fit their own copy unless the person explicitly takes the size.
const terminalViews = new WeakMap();
const terminalDrawerEdge=document.createElement('div');
terminalDrawerEdge.id='terminal-drawer-edge';terminalDrawerEdge.setAttribute('aria-hidden','true');
function layoutTerminalDrawerEdge() {
  if(innerWidth>=900||$('screen').hidden||$('view').hidden)return;
  const rect=$('screen').getBoundingClientRect();
  terminalDrawerEdge.style.top=rect.top+'px';terminalDrawerEdge.style.height=rect.height+'px';
}
new ResizeObserver(layoutTerminalDrawerEdge).observe($('screen'));
let terminalZoom = 1;
try { const z = Number(localStorage.getItem('pctl.terminal.zoom.v1')); if (Number.isFinite(z) && z > 0) terminalZoom = Math.max(.5, Math.min(3, z)); } catch {}
function fitTerminal(pre, size) {
  if (!pre.isConnected) return;
  if(pre.id==='screen'&&terminalDrawerEdge.parentElement!==pre)pre.append(terminalDrawerEdge);
  let v = terminalViews.get(pre);
  if (!v) {
    const st = getComputedStyle(pre), base = parseFloat(st.fontSize);
    const measure = document.createElement('canvas').getContext('2d');
    measure.font = `${base}px ${st.fontFamily}`;
    const hint = document.createElement('small'); hint.className = 'terminal-hint';
    pre.before(hint);
    v = {base, measure, cw: measure.measureText('M').width, lh: parseFloat(st.lineHeight), hint, zoom: terminalZoom, fit:pre.id==='screen'};
    terminalViews.set(pre, v);
    if(pre.id==='screen') {
      v.toggle=document.createElement('button');v.toggle.type='button';v.toggle.id='terminal-fit';
      v.toggle.onclick=()=>{v.fit=!v.fit;fitTerminal(pre);layoutComposer();};
      v.earlier=document.createElement('button');v.earlier.type='button';v.earlier.id='terminal-earlier';
      v.earlier.onclick=()=>{follow(false);loadTerminalHistory(true);};hint.append(v.earlier,v.toggle);
    }
    const zoom = z => {
      v.zoom = terminalZoom = Math.max(.5, Math.min(3, z));
      try { localStorage.setItem('pctl.terminal.zoom.v1', String(v.zoom)); } catch {}
      fitTerminal(pre, v.size);
    };
    pre.addEventListener('wheel', e => {
      if (!e.ctrlKey) return;
      e.preventDefault(); e.stopPropagation(); zoom(v.zoom * Math.exp(-e.deltaY * .005));
    }, {passive: false});
    let pinch = null;
    const distance = e => Math.hypot(e.touches[0].clientX - e.touches[1].clientX, e.touches[0].clientY - e.touches[1].clientY);
    pre.addEventListener('touchstart', e => {
      if (e.touches.length !== 2) return;
      e.preventDefault(); clearTimeout(pre.terminalFocus); pre.terminalPinching = true; pinch = [distance(e), v.zoom];
    }, {passive: false});
    pre.addEventListener('touchmove', e => {
      if (!pinch || e.touches.length !== 2) return;
      e.preventDefault(); zoom(pinch[1] > 0 && pinch[0] > 0 ? pinch[1] * distance(e) / pinch[0] : v.zoom);
    }, {passive: false});
    const end = () => { pinch = null; pre.terminalPinching = false; };
    pre.addEventListener('touchend', end); pre.addEventListener('touchcancel', end);
    pre.addEventListener('keydown', e => {
      if (!(e.ctrlKey || e.metaKey) || !['+', '=', '-', '0'].includes(e.key)) return;
      e.preventDefault(); e.stopPropagation(); zoom(e.key === '0' ? 1 : v.zoom * (e.key === '-' ? 1 / 1.2 : 1.2));
    });
    pre.tabIndex = 0;
  }
  v.size = size;
  const lines = size ? null : pre.textContent.split('\n');
  const width = size ? size[0] * v.cw : Math.max(v.cw, ...lines.map(line => v.measure.measureText(line).width));
  const height = (size ? size[1] : lines.length) * v.lh;
  const st = getComputedStyle(pre);
  const room = pre.clientWidth - parseFloat(st.paddingLeft) - parseFloat(st.paddingRight);
  // Below 11px, keep readable text and expose panning instead of hiding the missing columns.
  const auto = Math.max(11, Math.min(v.base, v.base * room / width, size ? v.base * pre.clientHeight / height : v.base));
  const font = (v.toggle ? v.base : auto) * v.zoom;
  pre.classList.toggle('terminal-fit',v.fit);
  pre.style.fontSize = font + 'px';
  if (size) for (const row of pre.children) row.style.minWidth = size[0] * v.cw / v.base + 'em';
  const pans = pre.scrollWidth > pre.clientWidth + 1 || pre.scrollHeight > pre.clientHeight + 1;
  if(v.toggle) {
    v.hint.hidden=pre.hidden;v.toggle.hidden=width*v.zoom<=room+1;
    v.toggle.textContent=v.fit?'Actual size':'Fit width';v.toggle.setAttribute('aria-pressed',String(v.fit));
    v.earlier.textContent=terminalHistory?'Loading…':terminalLines===500?'History loaded':'Earlier output';
    v.earlier.disabled=terminalLines===500||!!terminalHistory||!pre.textContent;
  } else v.hint.textContent = `${size ? size.join('×') + ' · ' : ''}${font.toFixed(1)}px · ${pans ? 'pan/scroll · ' : ''}pinch or ctrl+wheel to zoom`;
  pre.dispatchEvent(new Event('pctl:terminal-fit'));
}
const recipientKey = (name=current, computer=currentMachine) => JSON.stringify([computer,(name===current&&computer===currentMachine?currentSession:sessionRows.find(s=>s.name===name&&s.machine===computer))?.agent_id || null]);
const partialReceipt = 'The cursor may have moved. Enter was not sent; nothing was chosen. Check the terminal before answering.';
const staleDialogNotes = {
  checking:'That dialog changed. Checking the current screen…',
  dialog:'That dialog changed; this is the one on screen now.',
  keys:'That dialog changed. Check the current screen with the terminal keys.',
  gone:'That dialog is no longer waiting for an answer.'
};
const navigationReceipts = new Map();
function navigationReceipt(run, pending, recipient=recipientKey()) {
  const key = 'pctl.navigation-receipt.v1:' + JSON.stringify([recipient,run]);
  try {
    if (pending === undefined && !navigationReceipts.has(key)) {
      const stored=JSON.parse(sessionStorage.getItem(key)||'null');
      const saved=stored?.kind==='uncertain'?stored.receipt:stored?.kind===undefined&&stored?.warning===undefined?stored:null;
      if (saved && typeof saved.dialog==='string' && typeof saved.question==='string' && (saved.frame===null || typeof saved.frame==='string') && (saved.warning===undefined || typeof saved.warning==='string'&&typeof saved.status==='string')) navigationReceipts.set(key,saved);
    }
    if (pending && typeof pending==='object') sessionStorage.setItem(key,JSON.stringify(pending.warning?{kind:'uncertain',receipt:pending}:pending));
    if (pending === false) sessionStorage.removeItem(key);
  } catch {}
  if (pending && typeof pending==='object') navigationReceipts.set(key,pending);
  if (pending === false) navigationReceipts.delete(key);
  return navigationReceipts.get(key);
}
function receiptText(text) {
  const lines=String(text||'').replace(/\x1b\][\s\S]*?(?:\x07|\x1b\\)/g,'').replace(/\x1b\[[0-?]*[ -/]*[@-~]/g,'').split('\n')
    .map(line=>line.replace(/^[\s│┃]+|[\s│┃]+$/g,'').replace(/^[❯›»]\s*(?=(?:\d+\.\s|Submit$|No, exit$|Yes, I trust this folder$))/,''))
    .filter(line=>line&&!line.startsWith('─'));
  const footer=lines.at(-1)?.replace(/\s+/g,' ').toLowerCase();
  if (['esc to cancel','esc to cancel · tab to amend',
    'enter to select · tab/arrow keys to navigate · esc to cancel',
    'enter to select · ↑/↓ to navigate · esc to cancel',
    'enter to select · ↑/↓ to navigate · ctrl+g to edit in vim · esc to cancel',
    'tab to add notes | enter to submit answer | esc to interrupt',
    'tab or esc to clear notes | enter to submit answer | esc to interrupt'].includes(footer)) lines.pop();
  return lines.join('\n');
}
function receiptFrame(text, question) {
  const frame=receiptText(text),anchor=receiptText(question),at=anchor?frame.lastIndexOf(anchor):0;
  return at<0?null:frame.slice(at);
}
function navigationContext(dialog, text) {
  const lines=(dialog.prompt||'').split('\n');
  if (dialog.active_tab!=null && lines.at(-1)==='Active tab: '+dialog.active_tab) lines.pop();
  const question=lines.join('\n');
  return {dialog:dialog.text,question,frame:receiptFrame(text,question)};
}
function inputContext() {
  const dialog=shownDialog||latest?.dialog;
  return {...(dialog?navigationContext(dialog,latest?.text):{dialog:'',question:'',frame:receiptFrame(latest?.text,'')}),status:latest?.status||'unknown'};
}
function uncertainInput(error,context,run,recipient=recipientKey()) {
  if(error.code==='outcome_unknown'||!error.code&&/\boutcome_unknown\b/.test(error.message)) navigationReceipt(run,{...context,warning:error.message},recipient);
  return error.message;
}
const sessionAddress = (name, computer='') => (computer ? '/m/'+encodeURIComponent(computer) : '')+'/s/'+encodeURIComponent(name);
function saveDraft(event) {
  if(current){
    const key=recipientKey(),patch={text:$('text').value};
    if(event?.type==='input'&&!patch.text&&drafts.get(key)?.text&&!attachments.items().length)patch.attempt=null;
    storeDraft(key,patch);
  }
  layoutComposer();
}
function layoutKeys() {
  const keys=$('keys'),width=keys.getBoundingClientRect().width||innerWidth;
  const columns=numericKeys?(width>=244?5:4):(width>=394?8:4);
  const rows=document.body.matches('.keyboard-tight,.viewport-compact')?1:Math.ceil((numericKeys?10:8)/columns);
  keys.style.height=keys.style.maxHeight=(rows*44+(rows-1)*6)+'px';
  keys.style.gridTemplateColumns=`repeat(${columns},minmax(0,1fr))`;
  keys.style.alignContent='start';
}
function syncAnswerPrompt() {
  const ask=$('answer').querySelector('.ask');
  if(ask)ask.hidden=!$('screen').hidden&&receiptText($('screen').textContent).includes(receiptText(ask.textContent));
}
function controls() {
  const unproven = latest?.harness==='hermes' && !!latest?.input_notice;
  const disabled = blocked || unproven || stopped || sending || !current || $('view').hidden;
  $('send').disabled = disabled || attachments.items().some(a => !a.path || a.error); $('text').disabled = stopped;
  attachments.controls($('send').disabled);
  const guardedKeys = blocked && !!latest?.seen;
  const identity = guardedKeys ? JSON.stringify([latest.seen.run,shownDialog?.confirm_key?shownDialog.text:latest.seen.text]) : null;
  if (identity !== fallbackIdentity) { fallbackIdentity = identity; numericKeys=false; if (guardedKeys) armAnswer(); }
  const paneKeys=guardedKeys&&conversationEl().hidden;
  fallbackOpen.hidden=!guardedKeys||conversationEl().hidden;
  fallbackDigits.hidden=!paneKeys; fallbackDigits.textContent=numericKeys?'Keys':'0–9';fallbackDigits.setAttribute('aria-label',numericKeys?'Show terminal keys':'Show digit keys');
  layoutKeys();
  const paneFallback = guardedKeys && !shownDialog && conversationEl().hidden;
  if (guardedKeys && [BLOCKED,CHAT_BLOCKED].includes($('note').textContent)) terminalNote(paneKeys?BLOCKED:CHAT_BLOCKED);
  $('note').style.display='block';
  $('attach').hidden=paneFallback;
  Object.assign($('note').style, {position:paneFallback?'absolute':'',bottom:paneFallback?'calc(100% + 8px)':'',left:paneFallback?'8px':'',right:paneFallback?'8px':'',background:paneFallback?'var(--ground)':'',padding:paneFallback?'4px 8px':''});
  for (const button of keyButtons) {
    button.disabled = unproven || stopped || sending || !current || $('view').hidden || (blocked && !guardedKeys) || confirmsPattern(button.dataset.key,true)&&(document.hidden||performance.now()<confirmationArmed);
    button.hidden = button.dataset.fallback ? !guardedKeys || !numericKeys : guardedKeys && numericKeys;
  }
  for (const button of $('answer').querySelectorAll('button')) button.disabled = sending || button.dataset.key===shownDialog?.confirm_key && (document.hidden || performance.now()<confirmationArmed);
  syncAnswerPrompt();
  for (const button of opButtons) button.disabled = sending || !current || $('view').hidden;
}
function screenSelected() {
  const selection=window.getSelection?.(), pre=$('screen');
  return selection && !selection.isCollapsed && (pre.contains(selection.anchorNode) || pre.contains(selection.focusNode));
}
function drawLatest() {
  if (!latest || screenSelected()) return;
  terminalHistory?.abort();terminalHistory=null;terminalLines=60;
  const pre = $('screen');
  if (pre.textContent !== latest.text) pre.textContent = latest.text;
  fitTerminal(pre);
  pre.scrollTop = pre.scrollHeight;
  layoutComposer();
  syncAnswerPrompt();
}
document.addEventListener('selectionchange', () => {
  $('selection-held').hidden=!screenSelected();
  if (following && !screenSelected()) drawLatest();
});
function follow(value) {
  const resume = value && !following;
  following = value; $('jump-latest').hidden = value;
  if (value && (resume || $('screen').textContent !== latest?.text)) drawLatest();
}
$('screen').onscroll = () => {
  if(terminalHistory)return;
  const pre = $('screen'); follow(pre.scrollTop + pre.clientHeight >= pre.scrollHeight - 8);
  if(!following&&pre.scrollTop<48)loadTerminalHistory();
};
let terminalLines=60, terminalHistory=null;
async function loadTerminalHistory(reveal=false) {
  const pre=$('screen');
  if(terminalLines===500||terminalHistory||$('view').hidden||pre.hidden||screenSelected()||!latest)return;
  const version=viewing,run=latest.run,controller=new AbortController();terminalHistory=controller;
  fitTerminal(pre);
  const deadline=setTimeout(()=>controller.abort(),15000);
  try {
    const v=await api('/api/screen',{name:current,machine:currentMachine,lines:500},undefined,controller.signal);
    if(version!==viewing||latest?.run!==run||v.run!==run||$('view').hidden||pre.hidden||following||screenSelected())return;
    const text=pre.textContent,lines=text.split('\n'),anchorText=lines.slice(0,5).join('\n');
    const index=v.text.lastIndexOf(anchorText),range=document.createRange();
    // Match older rows, since the live prompt can repaint while this text stays frozen.
    if(index<0)return;
    const older=v.text.slice(0,index).split('\n');if(older.at(-1)==='')older.pop();
    const room=Math.max(0,500-lines.length),prefix=room?older.slice(-room).join('\n'):'';
    const offset=prefix?prefix.length+1:0;
    range.setStart(pre.firstChild,0);range.collapse(true);const anchor=range.getBoundingClientRect().top;
    pre.textContent=(prefix?prefix+'\n':'')+text;terminalLines=500;fitTerminal(pre);
    range.setStart(pre.firstChild,offset);range.collapse(true);
    if(reveal)pre.scrollTop=0;else pre.scrollTop+=range.getBoundingClientRect().top-anchor;
  } catch(e) {if(version===viewing&&!controller.signal.aborted)terminalNote(e.message);}
  finally {clearTimeout(deadline);if(terminalHistory===controller){terminalHistory=null;fitTerminal(pre);}}
}
$('jump-latest').onclick = () => { terminalLines=60;follow(true);refresh(); };
const viewport = globalThis.visualViewport;
let composerFrame = 0;
function layoutComposer() {
  if (!viewport || composerFrame) return;
  composerFrame = requestAnimationFrame(() => {
    composerFrame = 0;
    const style = document.documentElement.style;
    const viewportReadout = new URLSearchParams(location.search).get('viewport') === '1';
    const terminalVisible=!$('view').hidden;
    if(terminalVisible&&viewport.scale===1&&scrollY)window.scrollTo(0,0);
    const page = document.body.dataset.page;
    $('list').hidden = page === 'login' || (page !== 'list' && innerWidth < 900 && document.body.dataset.navigation!=='open'&&!document.body.dataset.navigationDrag);
    const keyboard=viewport.height < document.documentElement.clientHeight - 100 || viewport.offsetTop > 0;
    document.body.classList.toggle('keyboard-open',keyboard);
    const tight=terminalVisible && keyboard && viewport.height<140;
    document.body.classList.toggle('keyboard-tight',tight);
    document.body.classList.remove('viewport-compact','terminal-tools-folded','chat-status-folded');
    const returnMode=tight && viewport.height<44 && matchMedia('(orientation:landscape)').matches;
    document.body.classList.toggle('keyboard-return',returnMode);
    layoutKeys();
    $('text').enterKeyHint=returnMode ? 'send' : 'enter';
    terminalNote($('note').textContent);
    style.setProperty('--viewport-height', viewport.height + 'px');
    style.setProperty('--session-top',viewport.offsetTop+'px');
    style.setProperty('--viewport-top',(viewport.offsetTop+4)+'px');
    style.setProperty('--viewport-bottom', Math.max(0, document.documentElement.clientHeight - viewport.height - viewport.offsetTop) + 'px');
    style.setProperty('--viewport-left', (viewport.offsetLeft + 16) + 'px');
    style.setProperty('--viewport-right', Math.max(16, innerWidth - viewport.offsetLeft - viewport.width + 16) + 'px');
    const text=$('text'), minimum=returnMode ? 36 : 44;
    text.style.height=minimum+'px';
    text.style.height=Math.max(minimum,Math.min(text.scrollHeight,144,viewport.height*.3))+'px';
    const contentPane=$('screen').hidden?$('conversation'):$('screen');
    const available=viewport.offsetTop+viewport.height-contentPane.getBoundingClientRect().top-44-8-4;
    const statusBefore=$('chat-status').getBoundingClientRect().height;
    const composerBefore=$('composer').getBoundingClientRect().height;
    if(terminalVisible&&composerBefore+(statusBefore?statusBefore+6:0)>available)document.body.classList.add('chat-status-folded');
    if(terminalVisible&&!tight&&composerBefore>available) {
      document.body.classList.add('viewport-compact');layoutKeys();
    }
    const height=$('composer').getBoundingClientRect().height;
    document.body.classList.toggle('terminal-tools-folded',terminalVisible&&!tight&&!$('screen').hidden&&height>available);
    const statusHeight=$('chat-status').getBoundingClientRect().height;
    const statusSpace=statusHeight?$('composer').getBoundingClientRect().top-$('chat-status').getBoundingClientRect().top:0;
    $('view').style.setProperty('--composer-height',(height+statusSpace)+'px');
    if (terminalVisible && latest) fitTerminal($('screen'));
    let top=tight ? viewport.offsetTop : Math.max(viewport.offsetTop,viewport.offsetTop+viewport.height-height-4);
    style.setProperty('--composer-top',top+'px');
    if(tight) {
      const delta=viewport.offsetTop-$('composer').getBoundingClientRect().top;
      if(Math.abs(delta)>1){top+=delta;style.setProperty('--composer-top',top+'px');}
    }
    for(const pane of [$('screen'),$('conversation')]) {
      if(terminalVisible&&!pane.hidden&&!tight) {
        pane.style.height=Math.max(44,$('composer').getBoundingClientRect().top-statusSpace-pane.getBoundingClientRect().top-8)+'px';
        pane.style.maxHeight='none';
        if(pane.id==='screen'&&following&&!screenSelected())pane.scrollTop=pane.scrollHeight;
      } else {pane.style.height='';pane.style.maxHeight='';}
    }
    layoutTerminalDrawerEdge();
    $('viewport-debug').hidden=!viewportReadout;
    if(viewportReadout) {
      const rect=$('composer').getBoundingClientRect(), n=value=>Math.round(value*10)/10;
      $('viewport-debug').textContent=`vv h=${n(viewport.height)} top=${n(viewport.offsetTop)} | inner=${n(innerHeight)} client=${n(document.documentElement.clientHeight)}
composer t=${n(rect.top)} b=${n(rect.bottom)} h=${n(rect.height)} l=${n(rect.left)} r=${n(rect.right)} w=${n(rect.width)}`;
    }
  });
}
if (viewport) {
  viewport.addEventListener('resize', layoutComposer);
  viewport.addEventListener('scroll', layoutComposer);
  window.addEventListener('resize', layoutComposer);
  window.addEventListener('scroll', layoutComposer);
  window.addEventListener('orientationchange', layoutComposer);
  document.addEventListener('focusin',layoutComposer);
  document.addEventListener('focusout',layoutComposer);
  new ResizeObserver(layoutComposer).observe($('composer'));
  new ResizeObserver(layoutComposer).observe($('chat-status'));
  layoutComposer();
}
function terminalNote(text) {
  $('note').textContent=text;
  $('terminal-feedback').textContent=current && (text || document.body.classList.contains('keyboard-return')) ? current+' · '+(text || 'Return sends') : '';
}
let composing=false;
$('text').oncompositionstart=()=>composing=true;
$('text').oncompositionend=()=>composing=false;
$('text').onkeydown=event=>{
  if(event.key!=='Enter' || event.shiftKey || event.isComposing || composing || event.keyCode===229 || !document.body.classList.contains('keyboard-return'))return;
  event.preventDefault();
  if(event.repeat)return;
  if(blocked){terminalNote(BLOCKED);return;}
  return sendInput();
};
$('text').oninput = saveDraft;
for (const button of keyButtons) button.onclick = event => sendInput(button.dataset.key,event);
const BLOCKED = 'Waiting for a human decision. Answer with the keys below.';
const CUT_OFF = 'This dialog may be cut off. Read the full text at the computer before answering.';
const CHAT_BLOCKED = 'Waiting for a human decision. Open terminal keys to answer.';
const COMPUTER_ONLY = 'Answer this at the computer.';
const HELD_INPUT = 'Message held; not sent yet.';
const SCREEN_TIMEOUT = 'Screen refresh timed out.';
const SEND_ERRORS = {
  send_record_expired:'This send record has expired. This press sent nothing new. Check the session, then clear the draft to start a new message.',
  send_receipt_limit:'This session has too many recent send records. This press sent nothing new. Check the session and try again later. Your draft is kept.',
};

const expectedSession=row=>({agent_id:row.agent_id,harness:row.harness||'',conversation:row.conversation||null,...(!row.conversation?{run:row.run_id}:{})});
async function api(path, body, token, signal) {
  const version = viewing;
  if(body?.name && !body.expected){
    const row=body.name===current&&(body.machine||'')===currentMachine?currentSession:sessionRows.find(s=>s.name===body.name&&s.machine===(body.machine||''));
    if(!row?.agent_id)throw Error('This session is unavailable. Refresh to retry. Your draft is preserved.');
    body={...body,expected:expectedSession(row)};
  }
  const r = await fetch(path, {
    method: 'POST',
    credentials: 'same-origin',
    ...(signal ? {signal} : {}),
    headers: { 'Content-Type': 'application/json', 'X-PCTL': '1', ...(CATALOG_KINDS.some(kind=>path==='/api/'+kind)?{'X-PCTL-Catalog-Read':'1'}:{}), ...(token ? { 'Authorization': 'Bearer ' + token } : {}) },
    body: JSON.stringify(body || {}),
  });
  // Only a token sent with this request can be refused; without one the page has not signed in yet.
  if (r.status === 401) { if (version === viewing) showLogin(token ? 'Token refused' : 'Sign in to PCTL'); throw new Error(path==='/api/login'?'Access token refused. Check the token and try again.':'unauthorized'); }
  if (r.status === 503) throw new Error('PCTL is busy; try Refresh.');
  let v;
  try {v=await r.json();}catch {throw new Error('PCTL returned an unreadable response (HTTP '+r.status+'). Check the server address and try again.');}
  if (!r.ok) throw Object.assign(new Error(SEND_ERRORS[v.error_code] || v.error || 'PCTL request failed (HTTP '+r.status+').'),{code:typeof v.error_code==='string'?v.error_code:v.result==='outcome_unknown'?v.result:undefined,status:r.status,openUrl:v.open_url});
  const catalogVersion=r.headers?.get?.('X-PCTL-Catalog-Version');
  if(catalogVersion&&v&&typeof v==='object')Object.defineProperty(v,CATALOG_VERSION,{value:catalogVersion});
  return v;
}

function stopTimer() {
  const active = screenPoll; screenPoll = null; screenAgain = null; active?.abort();
}
function show(id) {
  navigationDrawer(false,false);
  if(id!=='gallery')rememberGallery();
  if(id!=='view'){parkConversation();$('artifact-filters').hidden=true;}
  for (const s of ['login', 'list', 'view', 'document', 'gallery', 'memory']) $(s).hidden = s !== id;
  document.body.dataset.page = id;
  if(id!=='view')$('to-pane').hidden=true;
  $('session-artifacts').hidden = id !== 'view';
  $('nav-toggle').hidden=id==='login';
  const artifact=id==='document'&&history.state?.artifact;document.body.dataset.artifact=artifact?'true':'false';
  $('artifact-document-title').hidden=!artifact;$('artifact-document-close').hidden=id!=='document';
  $('artifact-document-close').setAttribute('aria-label',/\/(?:s)\//.test(history.state?.documentReturn?.url||'')?'Close document and return to conversation':'Close document');
  for(const control of ['artifact-heading','artifact-filters-toggle','artifact-close'])$(control).hidden=id!=='gallery';
  if (id !== 'document') PCTLReader.leave();
  if (id !== 'gallery') { galleryRead?.abort(); galleryRead=null;for(const request of previewRequests)request.abort();previewRequests.clear();previewObserver.disconnect(); }
  if (id !== 'login' && innerWidth >= 900) $('list').hidden = false;
  $('back').hidden = id === 'login' || id === 'document' || (location.pathname === '/' && id !== 'gallery');
  if (id !== 'memory') {memoryRead?.abort();memoryRead=null;}
  if (id !== 'view') stopTimer();
  if(authenticated)startUpdates();
  layoutComposer();
}
function loginMessage(value) {
  const text=value?.message||value||'',message=$('login-error');
  $('where').textContent='Sign in to PCTL';
  message.textContent=text;message.hidden=!text||text==='Sign in to PCTL';
  if(value?.code==='origin_refused'&&typeof value.openUrl==='string') {
    try {
      const url=new URL(value.openUrl),link=document.createElement('a');
      if(!['http:','https:'].includes(url.protocol)||url.username||url.password)return;
      link.href=url.href;link.textContent='Open '+url.host;
      message.append(link);
    }catch {}
  }
}
function showLogin(msg) { authenticated=false; stopUpdates(); dataLoading++; saveDraft(); current = null; viewing++; show('login'); controls(); loginMessage(msg); }

let activeDocument = null, galleryRead = null, memoryRead = null;
let galleryContext=null;const galleryStates=new Map();
function rememberGallery(){if(document.body.dataset.page==='gallery'&&galleryContext)galleryStates.set(galleryContext,{search:$('artifact-search').value,owner:$('artifact-owner').value,kind:$('gallery-kind').value,scroll:$('gallery-items').scrollTop});}
let catalog = [], sessionRows = [], documentRows = [], selectedProject = null, machine = '', isolated = '', navigation = 0, dataLoading = 0;
let computers = [], localName = '', navigationOwner = '*';
let navigationOpen;
try { navigationOpen = new Map(JSON.parse(localStorage.getItem('pctl.navigation.v1') || '[]')); } catch { navigationOpen = new Map(); }
function saveNavigationOpen(){try{localStorage.setItem('pctl.navigation.v1',JSON.stringify([...navigationOpen]));}catch{}}
let drawerOpener=null,drawerSwipe=null;
function resetDrawerSwipe() {
  if(!drawerSwipe)return;
  drawerSwipe.animation?.cancel();drawerSwipe=null;
  delete document.body.dataset.navigationDrag;
  document.body.style.removeProperty('--drawer-offset');document.body.style.removeProperty('--drawer-progress');
  const open=document.body.dataset.navigation==='open';
  $('nav-scrim').hidden=!open;$('list').hidden=!open&&innerWidth<900&&document.body.dataset.page!=='list';
}
function navigationDrawer(open, record=true) {
  open=!!open&&innerWidth<900&&authenticated;
  if(open){drawerOpener=document.activeElement;if(record&&document.body.dataset.navigation!=='open')history.pushState({...history.state,drawer:true,entry:newHistoryEntry(),previous:history.state?.entry},'',location.href);}
  const wasOpen=document.body.dataset.navigation==='open';
  if(wasOpen&&!open&&record&&history.state?.drawer){history.back();return;}
  resetDrawerSwipe();
  document.body.dataset.navigation=open?'open':'closed';
  $('nav-toggle').setAttribute('aria-expanded',String(open));$('nav-scrim').hidden=!open;
  $('content').inert=open;document.querySelector('.bar').inert=open;
  if(open){$('list').hidden=false;$('nav-close').focus();}
  else if(wasOpen){$('list').hidden=innerWidth<900&&document.body.dataset.page!=='list';drawerOpener?.focus({preventScroll:true});}
}
$('nav-toggle').onclick=()=>navigationDrawer(true);
$('nav-close').onclick=$('nav-scrim').onclick=()=>navigationDrawer(false);
document.addEventListener('keydown',e=>{
  if(document.body.dataset.navigation!=='open')return;
  if(e.key==='Escape'){e.preventDefault();navigationDrawer(false);}
  if(e.key==='Tab'){
    const controls=[...$('list').querySelectorAll('button,a,summary,input,select')].filter(e=>e.checkVisibility()&&!e.disabled);
    const first=controls[0],last=controls.at(-1);
    if(e.shiftKey&&document.activeElement===first){e.preventDefault();last?.focus();}
    else if(!e.shiftKey&&document.activeElement===last){e.preventDefault();first?.focus();}
  }
});
function drawerSwipeExcluded(target, terminalEdge=false) {
  if(target.closest('input,textarea,select,[contenteditable],#composer,#answer,#answer-scrim,[data-drawer-swipe="off"],[draggable="true"],[onpointerdown],[ontouchstart]')||!terminalEdge&&target.closest('#screen'))return true;
  for(let node=target;node&&node!==document.body;node=node.parentElement) {
    const style=getComputedStyle(node);
    if(/^(none|pan-x)$/.test(style.touchAction)||node.onpointerdown||node.ontouchstart)return true;
    if(!(terminalEdge&&node.id==='screen')&&node.scrollWidth>node.clientWidth+1&&/auto|scroll/.test(style.overflowX))return true;
  }
  return false;
}
let drawerSwipeClick=null;
document.addEventListener('pointerdown',e=>{
  drawerSwipeClick=null;
  if(e.pointerType!=='touch')return;
  resetDrawerSwipe();
  const open=document.body.dataset.navigation==='open';
  const terminal=!open&&document.body.dataset.page==='view'&&!$('screen').hidden,terminalEdge=terminal&&e.clientX>=20&&e.clientX<=36;
  if(e.defaultPrevented||!e.isPrimary||innerWidth>=900||!authenticated||e.clientX<20||window.getSelection()?.toString()||terminal&&!terminalEdge||drawerSwipeExcluded(e.target,terminalEdge))return;
  if(open&&!e.target.closest('#list,#nav-scrim'))return;
  drawerSwipe={id:e.pointerId,x:e.clientX,y:e.clientY,open,locked:false,samples:[{x:e.clientX,t:e.timeStamp}]};
},{passive:true});
document.addEventListener('pointermove',e=>{
  const swipe=drawerSwipe;if(!swipe||swipe.animation||e.pointerId!==swipe.id)return;
  if(e.defaultPrevented||innerWidth>=900||window.getSelection()?.toString()){resetDrawerSwipe();return;}
  const dx=e.clientX-swipe.x,dy=e.clientY-swipe.y;
  if(!swipe.locked) {
    if(Math.abs(dx)<10&&Math.abs(dy)<10)return;
    if(Math.abs(dx)<2*Math.abs(dy)||(swipe.open?dx>=0:dx<=0)){resetDrawerSwipe();return;}
    swipe.locked=true;swipe.reduced=matchMedia('(prefers-reduced-motion: reduce)').matches;
    if(!swipe.reduced){document.body.dataset.navigationDrag='true';$('list').hidden=false;$('nav-scrim').hidden=false;}
    swipe.width=swipe.reduced?Math.min(innerWidth*.86,330):$('list').getBoundingClientRect().width;
  }
  swipe.progress=Math.max(0,Math.min(swipe.width,(swipe.open?swipe.width:0)+dx));
  swipe.samples.push({x:e.clientX,t:e.timeStamp});swipe.samples=swipe.samples.filter(sample=>sample.t>=e.timeStamp-100);
  if(!swipe.reduced){document.body.style.setProperty('--drawer-offset',(swipe.progress-swipe.width)+'px');document.body.style.setProperty('--drawer-progress',swipe.progress/swipe.width);}
},{passive:true});
document.addEventListener('pointerup',e=>{
  const swipe=drawerSwipe;if(!swipe||e.pointerId!==swipe.id)return;
  if(!swipe.locked){resetDrawerSwipe();return;}
  drawerSwipeClick={id:e.pointerId,until:e.timeStamp+400};
  const first=swipe.samples.find(sample=>sample.t>=e.timeStamp-100),last=swipe.samples.at(-1);
  const velocity=first&&last.t>first.t?(last.x-first.x)/(e.timeStamp-first.t):0;
  const open=Math.abs(velocity)>.5?velocity>0:swipe.progress>swipe.width*(swipe.open?2/3:1/3);
  const finish=()=>navigationDrawer(open);
  if(swipe.reduced){finish();return;}
  const offset=(open?0:-swipe.width),duration=160;
  swipe.animation=$('list').animate([{transform:`translateX(${swipe.progress-swipe.width}px)`},{transform:`translateX(${offset}px)`}],{duration,easing:'ease-out',fill:'forwards'});
  swipe.animation.onfinish=finish;
},{passive:true});
document.addEventListener('pointercancel',resetDrawerSwipe,{passive:true});
document.addEventListener('click',e=>{
  if(!drawerSwipeClick||!e.isTrusted||e.detail===0||e.timeStamp>drawerSwipeClick.until)return;
  if(e instanceof PointerEvent&&e.pointerId!==drawerSwipeClick.id)return;
  drawerSwipeClick=null;e.preventDefault();e.stopImmediatePropagation();
},{capture:true});
window.addEventListener('blur',resetDrawerSwipe);
window.addEventListener('resize',()=>{resetDrawerSwipe();if(innerWidth>=900)navigationDrawer(false);});
function navigationGroup(label, key, cls, open=true, reveal=false) {
  const group=document.createElement('details'), title=document.createElement('summary');
  group.className=cls;group.dataset.navigationKey=key;group.open=reveal||(navigationOpen.get(key)??open);title.textContent=label;group.append(title);
  group.ontoggle=e=>{const group=e.currentTarget;if(!group.isConnected||reveal)return;navigationOpen.set(key,group.open);saveNavigationOpen();};
  return group;
}
function reconcileNavigation(parent, children) {
  const previous=[...parent.childNodes],key=node=>node.nodeType===1?node.dataset.navigationKey:undefined;
  const keyed=new Map(previous.filter(key).map(node=>[key(node),node])),kept=new Set();
  let before=parent.firstChild;
  for(const [index,fresh] of [...children].entries()) {
    let node=key(fresh)?keyed.get(key(fresh)):previous[index];
    if(!node||kept.has(node)||node.nodeType!==fresh.nodeType||node.nodeName!==fresh.nodeName||key(node)!==key(fresh))node=fresh;
    if(node!==fresh) {
      if(node.nodeType===1) {
        for(const attr of [...node.attributes])if(!fresh.hasAttribute(attr.name))node.removeAttribute(attr.name);
        for(const attr of fresh.attributes)if(node.getAttribute(attr.name)!==attr.value)node.setAttribute(attr.name,attr.value);
        node.onclick=fresh.onclick;node.ontoggle=fresh.ontoggle;
        reconcileNavigation(node,fresh.childNodes);
      } else if(node.nodeValue!==fresh.nodeValue)node.nodeValue=fresh.nodeValue;
    }
    if(node!==before)parent.insertBefore(node,before);
    kept.add(node);before=node.nextSibling;
  }
  for(const node of previous)if(!kept.has(node))node.remove();
}
const belongsTo = (row, project) => row.machine===project.machine && (row.project===project.name || String(row.project)===String(project.id));
function sessionList(rows, reveal=false) {
  const list=document.createElement('ul');list.className='sessions';const live=rows.filter(s=>!s.viewer&&(s.project_main||!stateOf(s.status).ended));
  list.append(...live.sort((a,b)=>Number(!!b.project_main)-Number(!!a.project_main)).map(s=>sessionRow(s,false)));
  const ended=rows.filter(s=>!s.viewer&&!s.project_main&&stateOf(s.status).ended);
  if(ended.length){const fold=navigationGroup('Stopped · '+ended.length,JSON.stringify(['stopped',rows[0]?.machine,rows[0]?.project]),'stopped-sessions',false,reveal);const stopped=document.createElement('ul');stopped.append(...ended.map(s=>sessionRow(s,false)));fold.append(stopped);const li=document.createElement('li');li.dataset.navigationKey=fold.dataset.navigationKey;li.append(fold);list.append(li);}
  return list;
}
const hostStatus = new Map();
const button = (text, action) => { const b = document.createElement('button'); b.textContent = text; b.onclick = action; return b; };
const span = (cls, text) => { const e = document.createElement('span'); e.className = cls; e.textContent = text; return e; };
// State words are shared by the list and header; ended sessions go under STOPPED.
const STATES = {blocked: ['needs you'], working: ['working'], idle: ['idle'], stopped: ['stopped',true], exited: ['exited',true]};
function stateOf(status) {
  const [word,ended] = STATES[status] || [status || 'unknown'];
  return {word,ended:!!ended,cls:STATES[status]?status:'unknown'};
}
const projectPath = (id,computer=machine) => (computer ? '/m/'+encodeURIComponent(computer) : '')+'/p/' + encodeURIComponent(id);
const documentBase = d => (d.machine ? '/m/' + encodeURIComponent(d.machine) : '') + '/d/' + encodeURIComponent(d.id);
function message(error) { const text=error.message || error; $('where').textContent=text; PCTLReader.notice(text); }
let returnEntry=0;
const returnEpoch=Math.random().toString(36).slice(2),newHistoryEntry=()=>returnEpoch+':'+(++returnEntry);
function returnState(state) {
  return {session:state?.session};
}
function returnTarget(url=location.pathname+location.search,state=history.state){return {url,entry:state?.entry,state:returnState(state)};}
function change(url, options = {}) {
  if(document.body.dataset.navigation==='open'){navigationDrawer(false,false);history.replaceState({...history.state,drawer:false},'',location.href);}
  if(!history.state?.entry)history.replaceState({...history.state,entry:newHistoryEntry()},'',location.href);
  if(document.body.dataset.page==='view'){
    rememberConversation();
    if(options.state?.conversationReturn)options.state={...options.state,conversationReturn:returnTarget(options.state.conversationReturn.url)};
  }
  if(/^(?:\/m\/[^/]+)?\/d\//.test(url)&&document.body.dataset.page!=='document'){
    const {conversationReturn,...state}=options.state||{};
    options.state={...state,documentReturn:conversationReturn||returnTarget()};
  }
  const target=/^(?:\/m\/([^/]+))?\/s\/([^/?#]+)/.exec(url);
  if(target){const owner=target[1]?decodeURIComponent(target[1]):'',name=decodeURIComponent(target[2]),row=sessionRows.find(s=>s.name===name&&s.machine===owner);if(row)options.state={...options.state,session:{owner,...expectedSession(row)}};}

  if (document.body.dataset.page === 'document') PCTL.rememberReading(PCTLReader.anchor());
  if (options.push !== false) history.pushState({...options.state,entry:newHistoryEntry(),previous:history.state.entry}, '', url);
  const task=route(options.pop ? 'pop' : undefined),generation=navigation;
  return task.catch(e=>{if(generation===navigation)message(e);});
}
function openDocument(d) {
  const inArtifacts=document.body.dataset.page==='gallery',backTo=inArtifacts?location.pathname+location.search:history.state?.backTo;
  if(inArtifacts)history.replaceState({...history.state,artifactFocus:{id:d.id,machine:d.machine}},'',location.href);
  const origin=inArtifacts?new URLSearchParams(location.search).get('agent'):null;
  change(documentBase(d),{state:{backTo,conversationReturn:inArtifacts?history.state?.conversationReturn:null,artifact:inArtifacts,artifactRecipient:origin||((d.agents||[]).length===1?d.agents[0]:null),browse:!inArtifacts}});
  api('/api/document-read',{id:d.id,machine:d.machine}).then(()=>{
    d.new=false;if(activeDocument?.id===d.id && activeDocument.machine===d.machine)activeDocument.new=false;
    const row=documentRows.find(row=>row.id===d.id&&row.machine===d.machine);if(row)row.new=false;
    renderNavigation();
  }).catch(message);
}
function renderNavigation() {
  if(document.body.dataset.navigationFilter!=='true'){
    let changed=false;
    for(const group of $('list').querySelectorAll('details[data-navigation-key]')){
      const key=group.dataset.navigationKey;
      if(group.firstElementChild.checkVisibility()&&navigationOpen.get(key)!==group.open){navigationOpen.set(key,group.open);changed=true;}
    }
    if(changed)saveNavigationOpen();
  }
  $('host-status').hidden = !hostStatus.size;
  document.body.dataset.project=selectedProject?'selected':'all';
  $('project-title').textContent = selectedProject?.name || 'Projects';
  const search=$('session-search').value.trim().toLocaleLowerCase(),needsOnly=$('needs-you').getAttribute('aria-pressed')==='true',filtered=!!search||needsOnly;
  document.body.dataset.navigationFilter=String(filtered);
  const matches=s=>!s.viewer&&(!needsOnly||s.status==='blocked')&&[s.name,s.project].join(' ').toLocaleLowerCase().includes(search);
  $('navigation-owner').value=navigationOwner;
  reconcileNavigation($('projects'),(navigationOwner==='*'?['',...computers]:[navigationOwner]).map(owner=>{
    const projects=catalog.filter(p=>p.machine===owner).map(p=>({p,rows:sessionRows.filter(s=>belongsTo(s,p)&&matches(s))})).filter(({p,rows})=>rows.length||(!filtered&&p.gone));
    if(!projects.length&&!hostStatus.has(owner))return null;
    const group=navigationGroup(owner || localName,JSON.stringify([owner]),'owner',true,filtered);group.dataset.owner=owner;
    if(hostStatus.has(owner))group.append(span('owner-error',hostStatus.get(owner)));
    for(const {p,rows} of projects){
      const project=navigationGroup(p.name+(p.gone?' (gone)':''),JSON.stringify([owner,p.id]),'project',true,filtered);project.dataset.project=p.id;
      const title=project.firstElementChild;
      const waiting=sessionRows.filter(row=>!row.viewer&&belongsTo(row,p)&&row.status==='blocked').length;
      if(waiting)title.append(span('badge','needs you '+waiting));
      title.onclick=e=>{if(innerWidth<900&&document.body.dataset.navigation!=='open'){e.preventDefault();change(projectPath(p.id,owner));}};
      title.classList.toggle('on',owner===selectedProject?.machine&&String(p.id)===String(selectedProject?.id));
      project.append(sessionList(rows,filtered));
      if(p.gone){const remove=button('Remove…',async()=>{if(!confirm(`Remove project ${p.name}? Documents taken off the lists: ${p.document_count}. Its folder and files stay.`))return;const generation=navigation;try{await api('/api/project-remove',{project:p.id,machine:owner});await loadData();}catch(e){if(generation===navigation)message(e);}});remove.setAttribute('aria-label','Remove project '+p.name);project.append(remove);}
      group.append(project);
    }
    return group;
  }).filter(Boolean));
  $('navigation-empty').hidden=!!$('projects').children.length;
  $('navigation-empty').textContent=filtered?'No matching sessions':'No sessions';
  const belongs = row => selectedProject ? belongsTo(row,selectedProject) : !machine || row.machine===machine;
  reconcileNavigation($('sessions'),selectedProject?sessionList(sessionRows.filter(s=>belongs(s)&&matches(s)),filtered).childNodes:[]);
  const needs = sessionRows.filter(s => !s.viewer && s.status === 'blocked'), working = sessionRows.filter(s => !s.viewer && s.status === 'working').length;
  $('status-counts').textContent = [needs.length && 'Needs you ' + needs.length, working && working + ' working'].filter(Boolean).join(' · ') || 'nothing needs you';
  $('jump-blocked').hidden = !needs.length;
  if (needs.length) { const target=needs[0],context=[target.machine||localName,target.project].filter(Boolean).join(' / ');$('jump-blocked').replaceChildren(span('destination',target.name+' ›'),span('context',context));$('jump-blocked').title='Open '+target.name+' in '+context; $('jump-blocked').onclick = () => change(sessionAddress(needs[0].name,needs[0].machine)); }
  $('documents').replaceChildren(...documentRows.filter(d=>!d.done&&belongs(d)).sort((a,b) => Number(b.new)-Number(a.new) || b.shown-a.shown).map(d => {
    const li = document.createElement('li');
    const b = button((d.new ? 'new · ' : '') + (d.title || d.path.split('/').pop()), () => openDocument(d));
    const done = button('Done', async () => { try {await api('/api/document-done',{id:d.id,machine:d.machine}); documentRows=documentRows.filter(x=>x!==d);renderNavigation();} catch(e){message(e);} });
    const meta = document.createElement('small'); meta.textContent = [d.project,d.machine].filter(Boolean).join(' · ');
    li.append(b,done,meta); return li;
  }));
  document.dispatchEvent(new Event('pctl:catalog'));
}
$('session-search').oninput=renderNavigation;
$('needs-you').onclick=()=>{$('needs-you').setAttribute('aria-pressed',String($('needs-you').getAttribute('aria-pressed')!=='true'));renderNavigation();};
$('navigation-owner').onchange=()=>{navigationOwner=$('navigation-owner').value;renderNavigation();};
function sessionRow(s, withProject) {
  const st = stateOf(s.status), li = document.createElement('li');
  li.dataset.name = s.name; li.dataset.owner=s.machine;li.dataset.navigationKey=JSON.stringify(['session',s.machine,s.agent_id||s.name]);li.className = 'session ' + st.cls;
  const open = button('', () => change(sessionAddress(s.name,s.machine))), line = span('line', '');
  line.append(span('state', st.word), [withProject ? s.project : '', s.branch].filter(Boolean).map(t => ' · ' + t).join(''));
  open.className = 'open';if(current===s.name&&currentMachine===s.machine){open.classList.add('on');open.setAttribute('aria-current','page');}open.append(span('name', s.name), span('tag', s.project_main?'main':s.harness || ''), line);
  // Messages held with nobody typing: the box needs a look.
  if (s.delivery_error) line.append(span('held', ' · ' + s.delivery_error));
  if(s.stalled)open.append(span('held',s.queue+' messages held'));
  li.append(open);
  if (st.ended) { const start = button('Start', e => startFromList(s.name, e.currentTarget, s.machine)); start.className = 'start'; start.setAttribute('aria-label', 'Start ' + s.name); li.append(start); }
  return li;
}
// Start resumes the saved conversation, as the session's own card does.
async function startFromList(name, start, computer='') {
  start.disabled = true;
  try { const v = await api(OPS.start, {name,machine:computer}); message(v.say || 'Started ' + name); await loadData(); } catch (e) { message(e); start.disabled = false; }
}
const ownerReads=new Map(),ownerApplied=new Map();
function beginOwnerRead(owner){const version=(ownerReads.get(owner)||0)+1;ownerReads.set(owner,version);return version;}
async function readOwner(owner,kinds=CATALOG_KINDS) {
  const version=beginOwnerRead(owner);
  // One request per owner leaves listener handlers free when another host is unavailable.
  const sessions=kinds.includes('sessions')?await api('/api/sessions',{machine:owner}):null;
  const projects=kinds.includes('projects')?await api('/api/projects',{machine:owner}):null;
  const docs=kinds.includes('documents')?await api('/api/documents',{machine:owner,all:true}):null;
  return [sessions,projects,docs,version];
}
function receivedOwner(owner,sessions,projects,docs,version) {
  if(document.hidden){updatePending.add('catalog');return;}
  const applied=ownerApplied.get(owner)||{};
  const fresh=(kind,value)=>{
    if(value===null)return false;
    const revision=value[CATALOG_VERSION],parts=typeof revision==='string'?revision.split(':'):[];
    if(parts.length===2&&parts[0]===catalogEpoch&&/^\d+$/.test(parts[1])){
      const next=BigInt(parts[1]);if(next<=(catalogVersions.get(kind)??-1n))return false;
      catalogVersions.set(kind,next);return true;
    }
    return version>(applied[kind]||0);
  };
  const newSessions=fresh('sessions',sessions),newProjects=fresh('projects',projects),newDocs=fresh('documents',docs);
  if(!newSessions&&!newProjects&&!newDocs)return;
  if(newProjects){catalog=catalog.filter(p=>p.machine!==owner).concat(projects.projects.map(p=>({...p,machine:owner})));applied.projects=Math.max(applied.projects||0,version);}
  if(newSessions){sessionRows=sessionRows.filter(s=>s.machine!==owner).concat(sessions.map(s=>({...s,machine:owner})));applied.sessions=Math.max(applied.sessions||0,version);}
  if(newDocs){documentRows=documentRows.filter(d=>d.machine!==owner).concat(docs.documents.map(d=>({...d,machine:owner})));applied.documents=Math.max(applied.documents||0,version);}
  ownerApplied.set(owner,applied);
  if(newSessions)settleCodeFolds();
  if(newSessions&&owner===currentMachine&&current&&currentSession){
    const row=sessionRows.find(s=>s.machine===owner&&s.agent_id===currentSession.agent_id);
    if(row&&(row.name!==current||row.run_id!==currentSession.run_id||row.harness!==currentSession.harness||row.conversation!==currentSession.conversation)){
      const sourceChanged=row.harness!==currentSession.harness||row.conversation!==currentSession.conversation;
      if(row.run_id!==currentSession.run_id){
        const receipt=navigationReceipt(currentSession.run_id);
        navigationReceipt(currentSession.run_id,false);
        if(receipt&&$('note').textContent===(receipt.warning||partialReceipt))terminalNote('');
      }
      if(sourceChanged){saveDraft();parkConversation();}
      current=row.name;currentSession=row;convo.name=row.name;stopTimer();screenRequest++;viewing++;latest=null;
      if(/^\/(?:m\/[^/]+\/)?s\//.test(location.pathname))history.replaceState({...history.state,session:{owner,...expectedSession(row)}},'',sessionAddress(current,currentMachine));
      viewTitle(current,row.status);$('send-target').textContent='Input for '+current;$('send').setAttribute('aria-label','Send to '+current);
      if(sourceChanged)openConversation(current,owner);startUpdates();requestUpdates(['screen']);
    }
  }
  hostStatus.delete(owner);renderNavigation();
  if(document.body.dataset.page==='gallery')paintArtifacts();
}
const ownerRefreshes=new Map();
function refreshOwner(owner,generation,kinds=CATALOG_KINDS) {
  const pending=ownerRefreshes.get(owner);
  if(pending?.generation===generation)return pending.read.then(()=>refreshOwner(owner,generation,kinds));
  const refresh={generation};
  refresh.read=(async()=>{
    try {
      const data=await readOwner(owner,kinds);
      if(generation===dataLoading&&authenticated)receivedOwner(owner,...data);
    }catch(e){if(generation===dataLoading&&authenticated){if(document.hidden){updatePending.add('catalog');return;}hostStatus.set(owner,e.message);renderNavigation();if(document.body.dataset.page==='gallery')paintArtifacts();}}
    finally{if(ownerRefreshes.get(owner)===refresh)ownerRefreshes.delete(owner);}
  })();
  ownerRefreshes.set(owner,refresh);return refresh.read;
}
async function reloadSessions(owners=innerWidth>=900||!machine?['',...computers]:[machine],kinds=CATALOG_KINDS) {
  await Promise.all(owners.map(owner=>refreshOwner(owner,dataLoading,kinds)));
}
function viewTitle(name, status) {
  const st = stateOf(status);
  const heading=span('heading','');heading.title=[currentMachine||localName,selectedProject?.name].filter(Boolean).join(' / ');heading.append(span('name',name),span('context',[currentMachine||localName,selectedProject?.name].filter(Boolean).join(' / ')));
  $('view-title').replaceChildren(heading,span('state',st.word));$('session-status').textContent=st.word;
}
async function loadData() {
  const generation=++dataLoading, sourceMachine=machine, version=viewing, ownerVersion=beginOwnerRead('');
  const sessions = await api('/api/sessions');
  if(version!==viewing)return; const first=!authenticated; authenticated=true; if(first)document.dispatchEvent(new Event('pctl:signed-in'));
  const [projects,docs,owners,configuration,themes] = await Promise.all([
    api('/api/projects'),api('/api/documents',{all:true}),api('/api/document-machines'),api('/api/mobile-config'),api('/api/themes')
  ]);
  if(generation!==dataLoading || machine!==sourceMachine || version!==viewing)return;
  computers=owners;localName=configuration.hostname || location.hostname; isolated=configuration.isolated || ''; hostStatus.clear();
  if(navigationOwner&&navigationOwner!=='*'&&!computers.includes(navigationOwner))navigationOwner='*';
  $('navigation-owner').replaceChildren(new Option('All computers','*'),new Option(localName,''),...computers.map(m=>new Option(m,m)));$('navigation-owner').value=navigationOwner;
  catalog=catalog.filter(p=>!p.machine||computers.includes(p.machine));sessionRows=sessionRows.filter(s=>!s.machine||computers.includes(s.machine));documentRows=documentRows.filter(d=>!d.machine||computers.includes(d.machine));
  receivedOwner('',sessions,projects,docs,ownerVersion);
  startUpdates();
  $('machine').replaceChildren(new Option(localName,''),...computers.map(m=>new Option(m,m))); $('machine').value=machine;
  themeCatalog=themes; $('theme').replaceChildren(...themes.themes.map(t=>new Option(t.label,t.name)));
  wearTheme();
  renderNavigation();
  const reads=computers.map(owner=>{
    hostStatus.set(owner,'Loading…');return refreshOwner(owner,generation);
  });
  renderNavigation();
  if(sourceMachine) {
    const index=computers.indexOf(sourceMachine);
    if(index<0)throw Error('This owner is unavailable.');
    await reads[index];
    if(generation===dataLoading && hostStatus.has(sourceMachine))throw Error(sourceMachine+': '+hostStatus.get(sourceMachine));
  }
}
// Appearance is applied by the blocking head script before any page paints.
let themeCatalog=null;
function wearTheme() {
  if(!themeCatalog)return;
  $('theme').value=PCTLAppearance.apply();
}
async function list() {
  let generation=navigation;
  try {
    await loadData();if(generation!==navigation)return;
    const task=route();generation=navigation;await task;
  } catch(e) {if(generation===navigation)throw e;}
}
async function route(mode) {
  if(!authenticated){showLogin('Sign in to PCTL');return;}
  const generation=++navigation;
  const path=location.pathname, remote=/^\/m\/([^/]+)(?=\/|$)/.exec(path), local=remote ? path.slice(remote[0].length) || '/' : path;
  if(local==='/'&&new URLSearchParams(location.search).get('gallery')!=='1')navigationOwner=remote?decodeURIComponent(remote[1]):'*';
  const project=/^\/p\/([^/]+)$/.exec(local), session=/^\/s\/([^/]+)$/.exec(local), doc=/^(?:\/m\/([^/]+))?\/d\/([a-zA-Z0-9-]+)\/?$/.exec(path);
  if (project || session || doc || local==='/') {
    const query=new URLSearchParams(location.search), source=remote ? decodeURIComponent(remote[1]) : query.get('gallery')==='1' ? query.get('machine') || '' : '';
    if(machine!==source){saveDraft();machine=source;await loadData();if(generation!==navigation)return;}
  }
  selectedProject=project ? catalog.find(p=>p.machine===machine && String(p.id)===decodeURIComponent(project[1])) : null;
  if(project && !selectedProject)throw Error('This project is unavailable.');
  if (project || local === '/') { saveDraft(); current=null; viewing++; show(new URLSearchParams(location.search).get('gallery')==='1' ? 'gallery' : 'list'); controls(); renderNavigation(); reloadSessions(); $('where').textContent=''; if(document.body.dataset.page==='gallery') {
    const query=new URLSearchParams(location.search);
    $('artifact-owner').replaceChildren(...['*','',...computers].map(owner=>{const o=document.createElement('option');o.value=owner;o.textContent=owner==='*'?'All devices':owner||localName;return o;}));
    galleryContext=location.pathname+location.search;const saved=galleryStates.get(galleryContext);
    $('artifact-owner').value=saved?.owner||'*';$('artifact-search').value=saved?.search||'';
    $('gallery-kind').value=saved?.kind||query.get('kind') || ''; $('gallery-done').checked=query.get('done')==='1';
    const source=query.get('machine') || ''; if(machine!==source){machine=source;await loadData();}
    if(generation===navigation){await loadGallery();if(generation!==navigation)return;if(saved)$('gallery-items').scrollTop=saved.scroll;const focus=history.state?.artifactFocus;if(focus)[...$('gallery-items').children].find(e=>e.dataset.id===focus.id&&e.dataset.machine===focus.machine)?.querySelector('button')?.focus({preventScroll:true});else $('back').focus({preventScroll:true});}
  } }
  else if (/^(?:\/m\/[^/]+)?\/memory$/.test(path)) {
    saveDraft();current=null;viewing++;show('memory');controls();
    const label=path.startsWith('/m/') ? decodeURIComponent(path.split('/')[2]) : '';
    await loadMemory(label,new URLSearchParams(location.search).get('p'));
  }
  else if (session) { $('where').textContent=''; let name=decodeURIComponent(session[1]);const expected=history.state?.session;
    const row=expected?sessionRows.find(s=>s.machine===machine&&s.agent_id===expected.agent_id):sessionRows.find(s=>s.machine===machine&&s.name===name);
    if(!row||expected&&(expected.owner!==machine||row.harness!==expected.harness||(row.conversation||null)!==expected.conversation||expected.run&&row.run_id!==expected.run))throw Error('This conversation changed or is unavailable. Choose the session again. Your draft is preserved.');
    name=row.name;history.replaceState({...history.state,session:{owner:machine,...expectedSession(row)}},'',sessionAddress(name,machine));
    selectedProject=catalog.find(p=>p.machine===machine && (p.name===row?.project || String(p.id)===String(row?.project))) || null; await view(name,machine);if(generation===navigation&&mode==='pop')$('session-artifacts').focus({preventScroll:true}); }
  else if (doc) {
    saveDraft(); stopTimer(); current=null; viewing++; show('document'); controls();
    const label=doc[1] ? decodeURIComponent(doc[1]) : '', id=doc[2];
    let entry=documentRows.find(d=>d.id===id && d.machine===label);
    if (!entry) { const v=await api('/api/documents',{machine:label,all:true}); entry=v.documents.find(d=>d.id===id); }
    if (generation!==navigation) return;
    if (!entry) throw Error('This document is unavailable.');
    selectedProject=catalog.find(p=>p.machine===label && (p.name===entry.project || String(p.id)===String(entry.project))) || null;
    activeDocument={...entry,machine:label};$('artifact-document-title').textContent=entry.title;$('r-shown').textContent='Shown '+new Date(entry.shown*1000).toLocaleString();
    const base=(label ? '/m/'+encodeURIComponent(label) : '')+'/d/'+id;
    const p=new URLSearchParams(location.search).get('p') || history.state?.p || entry.path;
    const artifact=history.state?.artifact===true;
    const select=$('artifact-recipient');$('artifact-recipient-label').hidden=!artifact;
    const origins=(entry.agents||[]).map(id=>sessionRows.find(s=>s.agent_id===id&&s.machine===label)).filter(Boolean);
    select.replaceChildren(new Option('Choose a showing session',''),...origins.map(s=>new Option(s.name,s.agent_id)));
    select.value=history.state?.artifactRecipient||'';
    let recipient=origins.find(s=>s.agent_id===select.value)||null;
    const config={base,home:'',isolated,machine:label,registeredPath:entry.path,registeredKind:entry.kind,artifact,recipient};
    select.onchange=async()=>{const generation=++navigation,version=viewing;await refreshOwner(label,dataLoading);if(generation!==navigation||version!==viewing)return;recipient=hostStatus.has(label)?null:sessionRows.find(s=>s.agent_id===select.value&&s.machine===label)||null;history.replaceState({...history.state,artifactRecipient:recipient?.agent_id},'',location.href);PCTLReader.open({...config,recipient},p,{history:'pop',locator:location.hash});};
    await PCTLReader.open(config,p,{history:mode,locator:location.hash,browse:history.state?.browse});
  } else throw Error('This PCTL address is not available.');
  if (generation===navigation) renderNavigation();
}
const artifactCards=new Map(), previewRequests=new Set();
const previewObserver=new IntersectionObserver(entries=>{
  for(const entry of entries){if(!entry.isIntersecting)continue;previewObserver.unobserve(entry.target);entry.target.loadPreview?.();}
});
function artifactCard(item) {
  const key=JSON.stringify([item.machine,item.id]),signature=JSON.stringify([item,new URLSearchParams(location.search).get('agent'),hostStatus.get(item.machine),(item.agents||[]).map(id=>sessionRows.find(s=>s.agent_id===id&&s.machine===item.machine)?.name)]);
  const cached=artifactCards.get(key);if(cached?.signature===signature){previewObserver.observe(cached.li);return cached.li;}
  const li=document.createElement('li');li.className='gallery-card';li.dataset.machine=item.machine;li.dataset.id=item.id;
  const open=button('',()=>openDocument(item));open.className='artifact-open';
  const preview=span('artifact-preview',item.kind==='document'?'≡':item.kind==='image'?'▧':item.kind==='pdf'?'PDF':'〈 〉');preview.setAttribute('aria-hidden','true');
  const info=span('artifact-info','');info.append(span('artifact-title',item.title||item.id));
  const origins=(item.agents||[]).map(id=>sessionRows.find(s=>s.agent_id===id&&s.machine===item.machine)?.name||'Unavailable session');
  info.append(span('artifact-origin',(new URLSearchParams(location.search).has('agent')?[]:[item.machine||localName,item.project,...origins]).filter(Boolean).join(' · ')),span('artifact-time',item.kind+' · '+new Date(item.shown*1000).toLocaleDateString(undefined,{month:'short',day:'numeric'})));
  open.append(preview,info);li.append(open);
  if(hostStatus.has(item.machine))info.append(span('artifact-time','Device unavailable · retained entry'));
  const loadPreview=async()=>{
    if(hostStatus.has(item.machine))return;
    li.loadPreview=null;
    const base=documentBase(item),params=new URLSearchParams({p:item.path});
    if(item.kind==='image'&&/\.(png|jpe?g|gif|webp)$/i.test(item.path)){
      const img=document.createElement('img');img.alt='';img.loading='lazy';img.src=base+'/api/raw?'+params;preview.replaceChildren(img);return;
    }
    const controller=new AbortController();previewRequests.add(controller);const deadline=setTimeout(()=>controller.abort(),12000);
    try {const response=await fetch(base+'/api/preview?'+params,{credentials:'same-origin',signal:controller.signal});if(!response.ok)throw Error('Source unavailable');const value=await response.json();if(!li.isConnected)return;if(value.excerpt){preview.textContent=value.excerpt;preview.classList.add('text-preview');}if(value.retained)info.append(span('artifact-time','Retained copy'));}
    catch(e) {if(e.name==='AbortError')li.loadPreview=loadPreview;else if(li.isConnected)info.append(span('artifact-time','Source unavailable'));}
    finally {clearTimeout(deadline);previewRequests.delete(controller);}
  };
  li.loadPreview=loadPreview;artifactCards.set(key,{signature,li});previewObserver.observe(li);return li;
}
function paintArtifacts() {
  const query=new URLSearchParams(location.search),agent=query.get('agent'),owner=query.get('machine')||'';
  const search=$('artifact-search').value.toLocaleLowerCase(),filter=$('artifact-owner').value;
  $('artifact-heading').replaceChildren(span('artifact-heading-title','Artifacts'),...(agent?[span('artifact-heading-session',sessionRows.find(s=>s.agent_id===agent&&s.machine===owner)?.name||'Unavailable session')]:[]));
  $('artifact-owner').hidden=!!agent;
  const rows=documentRows.filter(d=>(!agent||(d.machine===owner&&(d.agents||[]).includes(agent)))&&(filter==='*'||d.machine===filter)&&(!$('gallery-kind').value||d.kind===$('gallery-kind').value)&&[d.title,d.project,d.kind].join(' ').toLocaleLowerCase().includes(search)).sort((a,b)=>b.shown-a.shown);
  previewObserver.disconnect();const nodes=rows.map(artifactCard),focused=document.activeElement;
  for(const [index,node] of nodes.entries())if($('gallery-items').children[index]!==node)$('gallery-items').insertBefore(node,$('gallery-items').children[index]||null);
  for(const node of [...$('gallery-items').children])if(!nodes.includes(node))node.remove();
  if(focused?.isConnected&&focused!==document.activeElement)focused.focus({preventScroll:true});
  const session=agent&&sessionRows.find(s=>s.agent_id===agent&&s.machine===owner),project=session&&catalog.find(p=>belongsTo(session,p));
  const narrowed=!!search||!!$('gallery-kind').value||filter!=='*';
  const empty=agent?(narrowed?'No matching artifacts from this session':'No artifacts from this session'):(narrowed?'No matching artifacts':'No artifacts');
  $('gallery-status-text').textContent=hostStatus.size?'Some devices are unavailable. Retained entries may be stale.':rows.length?'':empty;
  const browse=$('gallery-project');browse.hidden=!!rows.length||!agent||narrowed||!!hostStatus.size;
  browse.textContent=project?'Project documents':'Browse all artifacts';browse.onclick=()=>change(project?projectPath(project.id,owner):'/?gallery=1');
  $('gallery-status').hidden=!hostStatus.size&&!!rows.length;
}
async function loadGallery() {
  paintArtifacts();await reloadSessions();
  if(document.body.dataset.page==='gallery')paintArtifacts();
}
$('artifact-search').oninput=$('artifact-owner').onchange=paintArtifacts;
$('session-artifacts').onclick=()=>{
  const s=sessionRows.find(s=>s.name===current&&s.machine===currentMachine);
  if(!s?.agent_id){message('This session is unavailable. Refresh to retry.');return;}
  change('/?'+new URLSearchParams({gallery:'1',agent:s.agent_id,machine:currentMachine}),{state:{backTo:sessionAddress(current,currentMachine),conversationReturn:returnTarget(sessionAddress(current,currentMachine))}});
};
function galleryAddress() {
  const query=new URLSearchParams(document.body.dataset.page==='gallery'?location.search:'gallery=1');query.set('gallery','1');
  if($('gallery-kind').value)query.set('kind',$('gallery-kind').value);else query.delete('kind');
  if($('gallery-done').checked)query.set('done','1');if(machine)query.set('machine',machine);
  return (selectedProject?projectPath(selectedProject.id):'/')+'?'+query;
}
$('open-gallery').textContent='Artifacts';
$('open-gallery').onclick=$('nav-artifacts').onclick=()=>change('/?gallery=1',{state:{backTo:location.pathname+location.search,conversationReturn:current?returnTarget(sessionAddress(current,currentMachine)):null}});
$('artifact-filters-toggle').onclick=()=>{const open=$('artifact-filters').hidden;$('artifact-filters').hidden=!open;$('artifact-filters-toggle').setAttribute('aria-expanded',String(open));};
function closeDocument(){
  const origin=history.state?.documentReturn;
  if(origin?.entry&&history.state.previous===origin.entry){PCTL.rememberReading(PCTLReader.anchor());history.back();return;}
  if(origin)return change(origin.url,{state:returnState(origin.state)});
  return change(selectedProject?projectPath(selectedProject.id,selectedProject.machine):'/');
}
$('artifact-document-close').onclick=closeDocument;
$('artifact-close').onclick=()=>history.state?.backTo?history.back():change('/');
$('gallery-kind').onchange=$('gallery-done').onchange=()=>{history.replaceState(history.state,'',galleryAddress());return loadGallery();};
window.PCTL = {
  unauthorized: () => showLogin('Sign in again'),
  async compose(target, files=[]) {
    await change(sessionAddress(target.name,target.machine));
    if (current!==target.name || currentMachine!==(target.machine||'')) return;
    if (target.run && target.run!==latest?.run) { terminalNote('This session restarted. Attach the files again.'); return; }
    await attachments.add(files); $('text').focus({preventScroll:true});
  },
  rememberReading(reading) { history.replaceState({...history.state,reading},'',location.href); },
  documentHistory(p,options,locator) {
    $('artifact-document-title').textContent=p===activeDocument?.path?activeDocument.title:p.split('/').pop();
    const base=location.pathname.replace(/\/$/,'');
    const url=base+'?p='+encodeURIComponent(p)+locator;
    const {reading,...state}=history.state||{};
    delete state.browse;
    history[options.history==='push' ? 'pushState':'replaceState']({...state,...(options.history==='push'?{entry:newHistoryEntry(),previous:history.state?.entry}:{}),...(history.state?.p===p&&options.history!=='push'?{reading}:{}),p},'',url);
  },
};
window.addEventListener('popstate',()=>{if(document.body.dataset.navigation==='open'){navigationDrawer(false,false);return;}const task=route('pop'),generation=navigation;task.catch(e=>{if(generation===navigation)message(e);});});
async function readFromInteraction(event) {
  if (!event.isTrusted || !activeDocument || document.body.dataset.page!=='document' || !activeDocument.new) return;
  const d=activeDocument; d.new=false;
  try { await api('/api/document-read',{id:d.id,machine:d.machine}); const row=documentRows.find(x=>x.id===d.id&&x.machine===d.machine);if(row)row.new=false;renderNavigation(); }
  catch(e) {d.new=true;message(e);}
}
for(const name of ['pointerdown','wheel','keydown']) $('document').addEventListener(name,readFromInteraction,{passive:true});
$('home').onclick=$('nav-home').onclick=e=>{e.preventDefault();change('/');};
$('machine').onchange=async()=>{
  const target=$('machine').value, generation=navigation;machine=target;
  try {await loadData();if(machine!==target||navigation!==generation)return;
    if(document.body.dataset.page==='gallery'){history.replaceState(history.state,'',galleryAddress());await loadGallery();}
    else if(document.body.dataset.page==='memory'){await change((target?'/m/'+encodeURIComponent(target):'')+'/memory');}
    else if(['list','view'].includes(document.body.dataset.page)){await change(target?'/m/'+encodeURIComponent(target):'/');}
  }catch(e){if(machine===target&&navigation===generation)message(e);}
};
$('theme').onchange=()=>PCTLAppearance.apply($('theme').value);

// What the page lets through of rendered Markdown (memory, conversation): no media, forms or styles.
const CLEAN={RETURN_DOM_FRAGMENT:true,FORBID_TAGS:['img','svg','math','style','form','input','button','textarea','select','iframe','object','embed'],FORBID_ATTR:['style','id','name','src','srcset']};
function scrollRegions(content){
  content.querySelectorAll('table').forEach(table=>{const wrap=document.createElement('div');wrap.className='tbl';wrap.tabIndex=0;wrap.setAttribute('role','region');wrap.setAttribute('aria-label','Table — scroll horizontally');table.replaceWith(wrap);wrap.append(table);});
  content.querySelectorAll('pre').forEach(pre=>{pre.tabIndex=0;pre.setAttribute('role','region');pre.setAttribute('aria-label',CODE_LABEL);});
}
// In the conversation, up to 899 px (the phone rules in mobile.css), code wraps and is not a sideways scroller, so it does not say it is one.
const phoneCode=matchMedia('(max-width: 899px)'), CODE_LABEL='Code — scroll horizontally';
function conversationCodeLabel(){return phoneCode.matches?'Code':CODE_LABEL;}
phoneCode.addEventListener('change',()=>document.querySelectorAll('#conversation .md pre[role="region"]').forEach(pre=>pre.setAttribute('aria-label',conversationCodeLabel())));
// The session's conversation, turns by index and a long turn by its parts: the newest first, older
// ones as the person scrolls up, the last turn again from the part it may not have whole plus new
// ones on each poll. The reader owns the scroll. `start` and `first`: the turn and part the page begins at.
const convo={name:null,machine:'',source:null,generation:null,forward:false,start:0,first:0,total:0,loading:false,pane:false,version:0,follow:true,key:null,pending:null,unread:false,clamped:false,direction:null,retry:null,previous:null,noPrevious:false,requestSpace:false};
const parkedConversations=new Map(), conversationReads=new Set(), conversationWindowReads=new Set();
const CONVERSATION_PARTS=600, CONVERSATION_PAGE=200, CONVERSATION_LOAD=300, CONVERSATION_BUFFER=900;
let conversationRetryTimer=null, conversationLastTop=0;
function cancelConversationRetry(){clearTimeout(conversationRetryTimer);conversationRetryTimer=null;}
function setConversationTop(top){const c=conversationEl();c.scrollTop=top;conversationLastTop=c.scrollTop;}
function boundedConversationReply(v,forward){
  if(v.forward!==true||!v.turns)return v;
  const selected=[];let remaining=CONVERSATION_PAGE;
  for(const t of forward?v.turns:[...v.turns].reverse()){
    const count=Math.min(remaining,t.blocks.length),skip=forward?0:t.blocks.length-count;
    selected.push({...t,first:(t.first||0)+skip,blocks:t.blocks.slice(skip,skip+count)});
    remaining-=count;if(!remaining)break;
  }
  if(!forward)selected.reverse();
  return {...v,turns:selected,start:selected[0]?.index??v.start,first:selected[0]?.first??v.first};
}
async function conversationRead(body){
  const controller=new AbortController();conversationReads.add(controller);
  if(!body.tool&&!body.detail)conversationWindowReads.add(controller);
  const version=convo.version;
  try{
    const reply=boundedConversationReply(await api('/api/conversation',{...body,attachment_descriptors:true},undefined,controller.signal),body.after!=null||body.request!=null);
    if(version===convo.version&&body.name===convo.name&&!body.tool&&!body.detail){convo.telemetry=reply.telemetry??null;renderChatStatus();}
    return reply;
  }
  finally{conversationReads.delete(controller);conversationWindowReads.delete(controller);}
}
function parkConversation(){
  cancelConversationRetry();chatImages.clear();
  for(const request of conversationReads)request.abort();conversationReads.clear();conversationWindowReads.clear();
  convo.previous=null;
  if(!convo.key)return;
  rememberConversation();
  const nodes=document.createDocumentFragment();nodes.append(...conversationEl().childNodes);conversationLastTop=conversationEl().scrollTop;
  parkedConversations.set(convo.key,{nodes,state:{...convo},anchor:conversationAnchor});
  convo.key=null;convo.source=null;convo.version++;
}
const conversationEl=()=>$('conversation');
const atBottom=()=>{const c=conversationEl();return c.scrollTop+c.clientHeight>=c.scrollHeight-4;};
function conversationEnd() {
  const turn=conversationEl().querySelector(':scope>.turn:last-child'),part=turn&&[...turn.querySelectorAll(':scope>[data-part]')].at(-1);
  if(!turn)return {after:convo.total,part:0};
  const next=part?+part.dataset.part+1:0;
  return next<+turn.dataset.parts?{after:+turn.dataset.index,part:next}:{after:+turn.dataset.index+1,part:0};
}
const latestConversationWindow=()=>conversationEnd().after>=convo.total;
function conversationNavigation() {
  const c=conversationEl(),visible=!$('view').hidden&&!c.hidden;
  c.style.setProperty('--request-space',convo.requestSpace?c.clientHeight+'px':'0px');
  const nav=$('conversation-nav'),host=$('answer').hidden?$('composer').querySelector('.input-actions'):$('waiting-controls');
  if(nav.parentElement!==host)host=== $('waiting-controls')?host.append(nav):host.insertBefore(nav,$('send'));
  const previous=$('conversation-previous');previous.hidden=!visible;
  previous.disabled=!!convo.previous||!earlierRequest()&&(!convo.forward||convo.noPrevious||convo.start===0&&convo.first===0);
  previous.title=convo.previous?'Loading earlier requests…':previous.disabled?'No earlier requests':'Previous request';
  $('conversation-new').hidden=!visible||convo.follow&&latestConversationWindow()&&!convo.unread&&!convo.pending;
  $('conversation-new').textContent=convo.unread?'↓ New':'↓ Latest';
  $('conversation-new').disabled=false;
  const retry=$('conversation-retry');retry.hidden=!visible||!convo.retry;
  retry.textContent=convo.retry?.request?'↑ Retry':(convo.retry?.direction==='older'?'↑ ':'↓ ')+(convo.retry?.replace?'Continue':'Retry');
  retry.setAttribute('aria-label',convo.retry?.request?'Retry previous request':(convo.retry?.replace?'Continue reading ':'Retry loading ')+(convo.retry?.direction==='older'?'earlier history':'newer history'));
}
function conversationRoom(extra,from){
  if(!convo.forward)return true;
  const c=conversationEl(),parts=[...c.querySelectorAll(':scope>.turn>[data-part]')];
  const needed=parts.length+extra-CONVERSATION_PARTS;
  if(needed<=0)return true;
  if(c.hidden||conversationSelection())return false;
  if(from==='bottom')parts.reverse();
  const edge=c.getBoundingClientRect(),remove=[];
  for(const part of parts){
    const box=part.getBoundingClientRect();
    if(from==='top'?box.bottom>=edge.top-CONVERSATION_BUFFER:box.top<=edge.bottom+CONVERSATION_BUFFER)break;
    remove.push(part);if(remove.length===needed)break;
  }
  if(remove.length<needed)return false;
  const height=c.scrollHeight,top=c.scrollTop;
  for(const part of remove){const turn=part.parentElement;part.remove();if(!turn.querySelector(':scope>[data-part]'))turn.remove();}
  if(from==='top')setConversationTop(top+c.scrollHeight-height);
  const first=c.querySelector(':scope>.turn');
  if(first)Object.assign(convo,{start:+first.dataset.index,first:+(first.querySelector(':scope>[data-part]')?.dataset.part||0)});
  return true;
}
function trimConversation(from){return conversationRoom(0,from);}
function conversationAdded(turns){
  const present=new Set([...conversationEl().querySelectorAll(':scope>.turn>[data-part]')].map(e=>e.parentElement.dataset.index+':'+e.dataset.part));
  return turns.reduce((n,t)=>n+t.blocks.filter((_,i)=>!present.has(t.index+':'+((t.first||0)+i))).length,0);
}
function driveConversation(){
  if(convo.direction==='older')loadOlder();
  else if(convo.direction==='newer')loadNewer();
}
function conversationReadDone(version){
  if(version!==convo.version)return;
  convo.loading=false;conversationNavigation();
  driveConversation();
  if(!convo.loading&&conversationAgain){conversationAgain=false;pollConversation();}
}
const conversationParts=new WeakMap();
const chatImages=setupConversationImages();
function setupConversationImages(){
  const cards=new WeakMap(),active=new Set();
  let epoch=0,queue=[],used=0;
  const dialog=$('attachment-preview'),large=$('attachment-image');
  $('attachment-close').onclick=()=>dialog.close();
  dialog.addEventListener('close',()=>large.removeAttribute('src'));
  function clear(){
    epoch++;queue=[];used=0;for(const controller of active)controller.abort();active.clear();
    if(dialog.open)dialog.close();large.removeAttribute('src');
    for(const root of [conversationEl(),...[...parkedConversations.values()].map(s=>s.nodes)])for(const card of root.querySelectorAll('.chat-attachment')){
      card.querySelector('img')?.removeAttribute('src');delete card.dataset.loaded;if(card.tagName==='BUTTON')card.disabled=true;
    }
  }
  function apply(card,generation,fn){
    if(generation!==epoch||!card.isConnected||!conversationEl().contains(card))return;
    const part=card.closest('[data-part]');
    if(readingPointer||conversationSelection()){const state=conversationParts.get(part);(state.images??=[]).push(()=>apply(card,generation,fn));return;}
    const height=card.offsetHeight;rememberConversation();fn();
    if(card.offsetHeight!==height)restoreConversation();
  }
  async function load(card,context,generation,controller){
    const state=cards.get(card),body={name:context.name,machine:context.machine,expected:context.expected,turn:state.turn,part:state.part,reference:state.descriptor.reference};
    const ask=action=>api('/api/upload',{...body,...action},undefined,controller.signal);
    const checked=()=>{if(generation!==epoch||context.key!==convo.key||controller.signal.aborted)throw Error('Preview cancelled');};
    try{
      const descriptor=await ask({action:'inspect'});checked();
      if(!/^image\/(png|jpeg|gif|webp|avif|heic|heif)$/.test(descriptor.mime)||!Number.isSafeInteger(descriptor.bytes)||descriptor.bytes<=0||descriptor.bytes>20*1024*1024||used+descriptor.bytes>24*1024*1024)throw Error('Preview unavailable');
      used+=descriptor.bytes;
      const pieces=[];let offset=0;
      while(offset<descriptor.bytes){
        const piece=await ask({action:'read',revision:descriptor.revision,offset});checked();
        if(piece.revision!==descriptor.revision||piece.offset!==offset||piece.bytes!==descriptor.bytes||typeof piece.data!=='string'||piece.data.length>Math.ceil(512*1024/3)*4)throw Error('Preview changed');
        const bytes=Uint8Array.from(atob(piece.data),c=>c.charCodeAt(0));
        if(!bytes.length||bytes.length>512*1024||offset+bytes.length>descriptor.bytes)throw Error('Preview changed');
        pieces.push(bytes);offset+=bytes.length;
      }
      const url=await new Promise((resolve,reject)=>{const reader=new FileReader();reader.onload=()=>resolve(reader.result);reader.onerror=()=>reject(Error('Preview unavailable'));reader.readAsDataURL(new Blob(pieces,{type:descriptor.mime}));});checked();
      const image=new Image();image.src=url;await image.decode();checked();
      apply(card,generation,()=>{card.querySelector('img').src=url;delete card.dataset.unavailable;card.dataset.loaded='';card.disabled=false;card.setAttribute('aria-label','Enlarge '+descriptor.filename);state.status.textContent=descriptor.mime.replace('image/','').toUpperCase()+' · '+descriptor.bytes.toLocaleString()+' bytes';});
    }catch(error){if(generation===epoch&&!controller.signal.aborted)apply(card,generation,()=>{card.dataset.unavailable='';card.setAttribute('aria-label',state.descriptor.filename+' · Preview unavailable');state.status.textContent='Preview unavailable · '+state.descriptor.bytes.toLocaleString()+' bytes';});}
  }
  function pump(){
    while(active.size<2&&queue.length){
      const {card,context,generation}=queue.shift();if(generation!==epoch||!card.isConnected)continue;
      const controller=new AbortController();active.add(controller);
      load(card,context,generation,controller).finally(()=>{active.delete(controller);pump();});
    }
  }
  function refresh(){
    if(!convo.key||!currentSession?.conversation)return;
    const context={key:convo.key,name:convo.name,machine:convo.machine,expected:expectedSession(currentSession)};
    for(const card of conversationEl().querySelectorAll('.chat-attachment')){
      const state=cards.get(card);if(!state?.descriptor.mime||state.epoch===epoch)continue;
      state.epoch=epoch;queue.push({card,context,generation:epoch});
    }
    pump();
  }
  function card(descriptor,turn,part){
    const image=Boolean(descriptor.mime),el=document.createElement(image?'button':'div');el.className='chat-attachment';
    if(image){el.type='button';el.disabled=true;el.setAttribute('aria-label','Enlarge '+descriptor.filename);const img=document.createElement('img');img.alt=descriptor.filename;el.append(img);el.onclick=()=>{if(!el.hasAttribute('data-loaded'))return;large.src=img.src;large.alt=descriptor.filename;dialog.showModal();};}
    const status=document.createElement('small');status.textContent=(image?'Loading preview':'File')+' · '+descriptor.bytes.toLocaleString()+' bytes';status.setAttribute('role','status');
    el.append(span('filename',descriptor.filename),status);cards.set(el,{descriptor,turn,part,status});return el;
  }
  return {card,refresh,clear};
}
function conversationSelection(){
  const s=getSelection(),c=conversationEl();
  return s&&!s.isCollapsed&&(c.contains(s.anchorNode)||c.contains(s.focusNode))?s.getRangeAt(0):null;
}
function heldPart(part){return readingPointer&&(readingPointer.part===part||conversationParts.get(part)?.replacement)||conversationSelection()?.intersectsNode(part);}
function flushConversationParts(){
  const c=conversationEl();if(c.hidden||readingPointer)return;
  for(const part of conversationEl().querySelectorAll(':scope>.turn>[data-part],:scope>.turn>.turn-time')){
    const replacement=conversationParts.get(part)?.replacement;
    if(replacement&&!heldPart(part))part.replaceWith(replacement);
    else if(!heldPart(part)){const state=conversationParts.get(part),images=state.images;delete state.images;for(const apply of images||[])apply();}
  }
  trimConversation('top');trimConversation('bottom');settleCodeFolds();chatImages.refresh();startUpdates();
}
document.addEventListener('selectionchange',()=>requestAnimationFrame(flushConversationParts));
// CODE-FLOW-1: on a phone a code block longer than CODE_FOLD_LINES shows its first lines and a button for the rest.
// The text stays whole in the page (the fold is CSS only), so selecting and copying always take the whole block.
// A block of the reply still being written is not folded until the reply ends, so nothing moves under the reader.
const CODE_FOLD_LINES=60, codeOpen=new Set(), codeFolded=new Set(), codeSetState=new WeakMap();
// The ONE place that decides 'fold now'. Every path that makes a code block (first render, stream end, a replaced transcript tail, a re-render of
// the conversation) asks codeStartState, and settleCodeFolds asks codeFoldHeld, so no path folds a block under a finger, a pointer or a selection.
// A block that was already folded stays folded when it is replaced (the reader sees no change); one that was not waits as 'live' until settleCodeFolds
// folds it once the last touch has ended.
function codeFoldHeld(){return !!(readingPointer||touching||conversationSelection());}
function codeStartState(key,live){
  if(codeOpen.has(key))return 'open';
  if(live)return 'live';
  return codeFoldHeld()&&!codeFolded.has(key)?'live':'folded';
}
function codeReplyLive(turn){
  const row=sessionRows.find(s=>s.name===current&&(s.machine||'')===currentMachine);
  if(row?.status!=='working')return false;
  const last=conversationEl().querySelector(':scope>.turn:last-child');
  return !last||turn>=+last.dataset.index;
}
function foldCode(root,turn,part,live){
  root.querySelectorAll('pre').forEach((pre,n)=>{
    const lines=pre.textContent.replace(/\n$/,'').split('\n').length;
    if(lines<=CODE_FOLD_LINES)return;
    const key=[convo.key,turn,part,n].join('|'),c=conversationEl(),button=document.createElement('button');
    button.type='button';button.className='code-fold';
    const set=state=>{
      pre.dataset.fold=button.dataset.fold=state;
      if(state==='folded')codeFolded.add(key);else codeFolded.delete(key);
      button.textContent=state==='open'?'Fold '+lines+' lines':'Show all '+lines+' lines';
      button.setAttribute('aria-expanded',String(state==='open'));
    };
    codeSetState.set(pre,set);set(codeStartState(key,live));
    button.onclick=()=>{
      const open=pre.dataset.fold==='folded',top=button.getBoundingClientRect().top;
      if(open)codeOpen.add(key);else codeOpen.delete(key);
      set(open?'open':'folded');
      // Folding back keeps the button where the finger found it; opening grows the block below it. The page cannot scroll above its
      // top, so when the block is near the start the button ends at the nearest place scrollTop 0 allows (always in view, higher than the finger).
      if(!open)setConversationTop(Math.max(0,c.scrollTop+button.getBoundingClientRect().top-top));
      c.dispatchEvent(new Event('scroll'));
    };
    pre.after(button);
  });
}
// The reply that held its long blocks open has ended (or a later turn began): fold them, keeping the reader's place.
function settleCodeFolds(){
  const c=conversationEl();if(c.hidden||codeFoldHeld())return;
  const done=[...c.querySelectorAll('pre[data-fold="live"]')].filter(pre=>!codeReplyLive(+pre.closest('.turn').dataset.index));
  if(!done.length)return;
  rememberConversation();
  for(const pre of done)codeSetState.get(pre)('folded');
  restoreConversation();
}
// A turn's blocks, each marked with its part; a tool still waiting for its result is pending.
function blockElements(t) {
  const source={owner:convo.machine,name:convo.name,key:convo.key,cwd:currentSession?.cwd,agent:currentSession?.agent_id,project:currentSession?.project};
  return t.blocks.map((b,i)=>{
    let d;
    if(b.kind==='text'){
      d=document.createElement('div');d.className='md';d.append(DOMPurify.sanitize(b.html,CLEAN));scrollRegions(d);d.querySelectorAll('pre').forEach(pre=>pre.setAttribute('aria-label',conversationCodeLabel()));foldCode(d,t.index,(t.first||0)+i,t.role==='agent'&&codeReplyLive(t.index));
      d.addEventListener('click',event=>{
        const a=event.target.closest('a[href]');if(!a)return;
        const href=a.getAttribute('href');if(href.startsWith('#'))return;
        if(/^(?:[a-z][a-z0-9+.-]*:|\/\/)/i.test(href)&&!/^file:/i.test(href))return;
        event.preventDefault();
        const generation=navigation;
        conversationDocument(href,source).catch(error=>{if(navigation===generation&&convo.key===source.key)terminalNote(error.message);});
      });
      if(t.role==='person'&&b.attachments?.length){
        const group=document.createElement('div');group.className='chat-attachments';group.classList.toggle('multiple-images',b.attachments.filter(a=>a.mime).length>1);
        group.append(...b.attachments.map(attachment=>chatImages.card(attachment,t.index,(t.first||0)+i)));d.prepend(group);
      }
    }
    else if(b.kind==='detail'){
      const titles={reasoning:'Reasoning',plan:'Plan',diff:'Change preview',question:'Recorded question'};
      d=document.createElement('details');d.className='conversation-detail';d.dataset.detail=b.detail;
      d.open=b.detail==='plan'||b.detail==='question';
      const summary=document.createElement('summary');summary.textContent=titles[b.detail]||'Recorded detail';d.append(summary);
      if(b.at!=null){const date=new Date(b.at*1000);if(Number.isFinite(date.getTime())){const time=document.createElement('time');time.dateTime=date.toISOString();time.textContent=date.toLocaleString();d.append(time);}}
      const text=document.createElement(b.detail==='diff'?'pre':'div');text.className='detail-text';
      if(b.detail==='diff'){
        for(const line of b.text.replace(/\n$/,'').split('\n')){const row=span('',line+'\n');if(line.startsWith('+'))row.className='diff-add';else if(line.startsWith('-'))row.className='diff-remove';text.append(row);}
      }else text.textContent=b.text;
      d.append(text);
      if(b.detail==='diff')foldCode(d,t.index,(t.first||0)+i,t.role==='agent'&&codeReplyLive(t.index));
      if(b.more){
        let loading=false;
        d.addEventListener('toggle',async()=>{
          if(!d.open||loading||d.hasAttribute('data-loaded'))return;
          loading=true;summary.textContent='Loading reasoning…';
          try{
            const v=await conversationRead({name:source.name,machine:source.owner,detail:{turn:t.index,part:(t.first||0)+i,revision:b.revision}});
            if(convo.key!==source.key||!d.isConnected)return;
            text.textContent=v.text??'This reasoning changed. Reload the conversation to read it again.';if(typeof v.text==='string')d.dataset.loaded='';
          }catch(error){if(convo.key===source.key&&d.isConnected)terminalNote(error.message);}
          finally{loading=false;summary.textContent=titles[b.detail]||'Recorded detail';}
        });
      }
    }
    else {
      d=document.createElement('details');d.className='tool'+(b.failed?' failed':'');
      const s=document.createElement('summary');s.append(span('mark','⏺'),span('name',b.name),span('args',b.summary));d.append(s);
      if(b.input){
        const input=document.createElement('details');input.className='tool-input';
        const title=document.createElement('summary');title.textContent='Input';input.append(title);
        let loading=false;
        input.addEventListener('toggle',async()=>{
          if(!input.open||loading||input.querySelector('pre'))return;
          loading=true;title.textContent='Loading input…';
          try{
            const v=await conversationRead({name:source.name,machine:source.owner,tool:{turn:t.index,id:b.id,part:(t.first||0)+i,input:true}});
            if(convo.key!==source.key||!input.isConnected)return;
            const pre=document.createElement('pre');pre.textContent=v.input??'Input unavailable';input.append(pre);
          }catch(error){if(convo.key===source.key&&input.isConnected)terminalNote(error.message);}
          finally{loading=false;title.textContent='Input';}
        });d.append(input);
      }
      if(b.result!=null){
        d.append(span('tool-output','Output'));
        const pre=document.createElement('pre');pre.textContent=b.result;d.append(pre);
        if(b.more)d.append(button('more',async()=>{try{const v=await conversationRead({name:convo.name,machine:convo.machine,tool:{turn:t.index,id:b.id}});pre.textContent=v.result||'';}catch(e){terminalNote(e.message);}}));
      } else d.dataset.pending='';
    }
    d.dataset.part=(t.first||0)+i;
    conversationParts.set(d,{source:JSON.stringify(b)});
    return d;
  });
}
async function conversationDocument(href,source) {
  const version=viewing,generation=navigation;
  const unavailable=()=>Error('Document unavailable on this conversation’s computer. Choose a registered document in Artifacts.');
  const route=/^(?:\/m\/([^/]+))?\/d\/([a-zA-Z0-9-]+)\/?(?:[?#]|$)/.exec(href);
  if(route){
    const dest=new URL(href,location.origin),owner=route[1]?decodeURIComponent(route[1]):source.owner;
    const value=await api('/api/documents',{machine:owner,all:true});
    const chosen=value.documents.find(d=>d.id===route[2]);if(!chosen)throw unavailable();
    if(navigation!==generation||viewing!==version||convo.key!==source.key)return;
    rememberConversation();saveDraft();
    return change(documentBase({...chosen,machine:owner})+dest.search+dest.hash,{state:{artifact:true,conversationReturn:returnTarget(sessionAddress(source.name,source.owner)),artifactRecipient:(chosen.agents||[]).includes(source.agent)?source.agent:null}});
  }
  if((!source.cwd&&!href.startsWith('/')&&!/^file:/i.test(href))||/[\\\u0000-\u001f]/.test(href))throw unavailable();
  let url;
  try {
    url=new URL(href,'file://'+(source.cwd||'/').replace(/\/$/,'')+'/');
    if(url.protocol!=='file:'||url.host&&url.host!=='localhost'||url.search)throw unavailable();
  }catch{throw unavailable();}
  let path;
  try{path=decodeURIComponent(url.pathname);}catch{throw unavailable();}
  const line=/:(\d+)(?::\d+)?$/.exec(path);
  if(line){path=path.slice(0,line.index);if(!url.hash)url.hash='L'+line[1];}
  const value=await api('/api/documents',{machine:source.owner,all:true});
  const docs=value.documents.map(d=>({...d,machine:source.owner})).sort((a,b)=>Number((b.agents||[]).includes(source.agent))-Number((a.agents||[]).includes(source.agent))||Number(b.project===source.project)-Number(a.project===source.project)||a.id.localeCompare(b.id));
  let chosen=docs.find(d=>d.path===path);
  if(!chosen){
    const parent=path.slice(0,path.lastIndexOf('/'))||'/';
    for(const d of docs){
      const r=await fetch(documentBase(d)+'/api/ls?p='+encodeURIComponent(parent),{credentials:'same-origin',signal:AbortSignal.timeout(15000)});
      if(!r.ok)continue;
      const listing=await r.json();
      const name=path.slice(path.lastIndexOf('/')+1);
      if(listing.entries.some(e=>!e.dir&&e.name===name)){path=(listing.path==='/'?'':listing.path)+'/'+name;chosen=d;break;}
    }
  }
  if(!chosen)throw unavailable();
  if(navigation!==generation||viewing!==version||convo.key!==source.key)return;
  rememberConversation();saveDraft();
  await change(documentBase(chosen)+'?p='+encodeURIComponent(path)+url.hash,{state:{artifact:true,conversationReturn:returnTarget(sessionAddress(source.name,source.owner)),artifactRecipient:(chosen.agents||[]).includes(source.agent)?source.agent:null}});
}
function replyTime(t) {
  const at=t.at??t.status?.at;
  if(t.role!=='agent'||at==null)return null;
  const date=new Date(at*1000);if(!Number.isFinite(date.getTime()))return null;
  const clock=date.toLocaleTimeString('en-US',{hour:'2-digit',minute:'2-digit',hourCycle:'h23'});
  const text=(date.toDateString()===new Date().toDateString()?'':date.toLocaleDateString('en-US',{month:'short',day:'numeric'})+' ')+clock;
  const model=t.status?.reply?.model,effort=t.status?.reply?.effort;
  const metadata=model?' · '+model+(effort?' '+effort:''):'';
  const el=document.createElement('time');el.className='turn-time';el.dateTime=date.toISOString();el.textContent=text+metadata;el.title=date.toLocaleString();
  conversationParts.set(el,{source:JSON.stringify([at,text,metadata])});return el;
}
let chatStatusExpiry;
function renderChatStatus(){
  clearTimeout(chatStatusExpiry);
  const el=$('chat-status'),value=convo.telemetry||{},now=Date.now()/1000;
  const fresh=at=>Number.isFinite(at)&&at<=now&&now-at<=300;
  const harness={claude:'Claude Code',codex:'Codex',opencode:'OpenCode',hermes:'Hermes'}[currentSession?.harness];
  const parts=harness?[harness]:[];
  const session=value.session_context,context=session&&fresh(session.observed_at)?session:value.context;
  const used=context?.used_tokens,window=context?.window_tokens;
  if(Number.isFinite(used)&&used>=0){
    const amount=Number.isFinite(context.percent_used)?context.percent_used+'%':Number.isFinite(window)&&window>0?Math.round(used/window*100)+'%':used>=1000?new Intl.NumberFormat('en-US',{maximumFractionDigits:1}).format(used/1000)+'k':String(used);
    parts.push('context '+amount);
  }
  const limits=(value.limits||[]).filter(limit=>fresh(limit.observed_at)&&Number.isFinite(limit.remaining_percent)&&limit.remaining_percent>=0&&limit.remaining_percent<=100);
  for(const limit of limits)parts.push(limit.label+' '+Math.round(limit.remaining_percent)+'% left');
  el.replaceChildren(...parts.map((part,index)=>span('chat-status-item',(index?' · ':'')+part)));el.hidden=!parts.length;
  const expires=[...(session&&fresh(session.observed_at)?[session.observed_at]:[]),...limits.map(limit=>limit.observed_at)];
  if(expires.length)chatStatusExpiry=setTimeout(renderChatStatus,Math.max(1,(Math.min(...expires)+300-now)*1000+50));
  layoutComposer();
}
// The owner decides what a request is and says so on each person turn (`request`). An owner that
// predates the flag is read by the rule it used to leave to the page.
function personRequest(t){
  if(t.role!=='person'||(t.first||0))return false;
  if(typeof t.request==='boolean')return t.request;
  const block=t.blocks.find(b=>b.kind==='text');
  return !!block&&!DOMPurify.sanitize(block.html,CLEAN).textContent.trimStart().startsWith('[from ');
}
function earlierRequest(){
  const c=conversationEl(),top=c.getBoundingClientRect().top;
  return [...c.querySelectorAll(':scope>.turn[data-request="true"]')].reverse().find(e=>e.querySelector(':scope>[data-part="0"]')&&e.getBoundingClientRect().top<top-2);
}
function focusRequest(target){
  const c=conversationEl();anchorRestore++;resizingConversation=false;convo.follow=false;convo.clamped=false;convo.direction=null;convo.retry=null;convo.requestSpace=true;conversationNavigation();
  setConversationTop(c.scrollTop+target.getBoundingClientRect().top-c.getBoundingClientRect().top);rememberConversation();conversationNavigation();
}
function turnElement(t) {
  const el=document.createElement('div');el.className='turn '+t.role;el.dataset.index=t.index;el.dataset.parts=t.parts;
  el.dataset.request=String(personRequest(t));
  if(t.role==='person'){
    const label=span('who','You'),at=t.at??t.status?.at,date=at==null?null:new Date(at*1000);
    if(date&&Number.isFinite(date.getTime())){const time=document.createElement('time');time.className='person-time';time.dateTime=date.toISOString();time.textContent=(date.toDateString()===new Date().toDateString()?'':date.toLocaleDateString('en-US',{month:'short',day:'numeric'})+' ')+date.toLocaleTimeString('en-US',{hour:'2-digit',minute:'2-digit',hourCycle:'h23'});label.append(time);}
    el.append(label);
  }
  if(t.role==='agent')el.append(span('who',convo.name));
  el.append(...blockElements(t));
  const status=replyTime(t);if(status)el.append(status);
  return el;
}
// Keep native range endpoints in unchanged parts; a selected changed part catches up on release.
function placeTurns(turns) {
  const c=conversationEl();
  if(turns.length)c.querySelector(':scope>.empty')?.remove();
  for(const t of turns) {
    const old=c.querySelector(`.turn[data-index="${t.index}"]`);
    if(!old){c.append(turnElement(t));continue;}
    old.dataset.parts=t.parts;if(!(t.first||0))old.dataset.request=String(personRequest(t));
    const parts=blockElements(t);
    for(const next of parts){
      const previous=old.querySelector(`:scope>[data-part="${next.dataset.part}"]`);
      if(!previous){old.insertBefore(next,old.querySelector(':scope>.turn-time'));continue;}
      const state=conversationParts.get(previous);
      if(state.source===conversationParts.get(next).source){delete state.replacement;continue;}
      if(previous instanceof HTMLDetailsElement&&next instanceof HTMLDetailsElement){
        next.open=previous.open;const input=previous.querySelector('.tool-input'),replacement=next.querySelector('.tool-input');
        if(input&&replacement){const pre=input.querySelector('pre');if(pre)replacement.append(pre.cloneNode(true));replacement.open=input.open;}
      }
      if(heldPart(previous))state.replacement=next;
      else previous.replaceWith(next);
    }
    for(const part of old.querySelectorAll(':scope>[data-part]'))if(+part.dataset.part>=(t.first||0)+parts.length)part.remove();
    const footer=old.querySelector(':scope>.turn-time'),next=replyTime(t);
    if(footer&&!next){
      if(heldPart(footer))(conversationParts.get(footer).images??=[]).push(()=>footer.remove());
      else footer.remove();
    }
    if(next&&(!footer||conversationParts.get(footer).source!==conversationParts.get(next).source)){
      if(!footer)old.append(next);
      else if(heldPart(footer))conversationParts.get(footer).replacement=next;
      else footer.replaceWith(next);
    }
  }
  if(!c.children.length)c.append(span('empty','No messages yet.'));
  settleCodeFolds();chatImages.refresh();startUpdates();
}
// The part a poll asks from: the last turn's first tool still waiting, else its last part.
function pollPart() {
  const last=conversationEl().lastElementChild;
  const b=last&&(last.querySelector(':scope>[data-pending]')||[...last.querySelectorAll(':scope>[data-part]')].at(-1));
  return b?+b.dataset.part:0;
}
// Migrate the retired Terminal look to this browser's single chat presentation.
try { localStorage.removeItem('pctl.look.v1'); } catch {}
document.body.dataset.look='B';
conversationEl().dataset.look='B';
// B's permission sheet folds to a bar when the person taps beside it, and opens again from the bar.
$('answer-scrim').onclick=()=>{$('answer').dataset.folded='true';armAnswer();controls();};
$('answer').addEventListener('click',e=>{if($('answer').dataset.folded==='true'&&!e.target.closest('button[data-key]')){delete $('answer').dataset.folded;armAnswer();controls();}});
function showConversation() {
  const transcript=convo.source==='transcript';
  document.body.dataset.preview=transcript&&convo.pane?'true':'false';
  conversationEl().hidden=!transcript||convo.pane;
  $('screen').hidden=transcript&&!convo.pane;
  $('to-pane').hidden=!transcript;
  $('to-pane').textContent=convo.pane?'Chat':'Terminal';$('to-pane').setAttribute('aria-label',convo.pane?'Return to conversation':'Open terminal preview');
  conversationNavigation();
  if(!$('screen').hidden&&latest)fitTerminal($('screen'));
  layoutComposer();
  sheetMoved();
  chatImages.refresh();startUpdates();controls();
  if(!conversationEl().hidden&&convo.follow&&convo.pending)jumpConversation(false);
}
async function openConversation(name,computer) {
  const version=++convo.version;conversationAnchor=null;cancelConversationRetry();
  const identity=currentSession;
  if(!identity?.agent_id){terminalNote('This session is unavailable. Refresh to retry.');return;}
  const key=JSON.stringify([computer,identity.agent_id,identity.harness,identity.conversation||identity.run_id]);
  const saved=parkedConversations.get(key);
  if(saved){
    parkedConversations.delete(key);Object.assign(convo,saved.state,{version,name,machine:computer,key,loading:false});
    renderChatStatus();
    conversationAnchor=saved.anchor?{...saved.anchor,version}:null;
    conversationEl().replaceChildren(saved.nodes);conversationLastTop=conversationEl().scrollTop;
    if(!anchoredElement(conversationAnchor)){conversationAnchor=null;convo.follow=true;convo.clamped=false;}
    $('conversation-new').hidden=!convo.pending;showConversation();
    if(conversationAnchor)restoreConversation();else {const c=conversationEl();setConversationTop(c.scrollHeight);rememberConversation();}
    return;
  }
  Object.assign(convo,{name,machine:computer,source:null,generation:null,forward:false,start:0,first:0,total:0,loading:false,pane:false,follow:true,key,pending:null,unread:false,clamped:false,direction:null,retry:null,previous:null,noPrevious:false,requestSpace:false});
  convo.telemetry=null;renderChatStatus();
  conversationEl().replaceChildren();$('conversation-new').hidden=true;
  sheetMoved();
  try {
    const v=await conversationRead({name,machine:computer,part_windows:true});
    if(version!==convo.version)return;
    Object.assign(convo,{source:v.source,generation:v.generation??null,forward:v.forward===true,start:v.start||0,first:v.first||0,total:v.total||0});
    if(v.source==='transcript')placeTurns(v.turns);
  } catch(e) {if(version===convo.version)convo.source='pane';}
  if(version!==convo.version)return;
  showConversation();
  if(version===convo.version&&convo.source==='transcript'){const c=conversationEl();setConversationTop(c.scrollHeight);trimConversation('top');rememberConversation();conversationNavigation();}
}
async function reloadConversationWindow(version,start=false) {
  cancelConversationRetry();
  const v=await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,...(start?{after:0}:{})});
  if(version!==convo.version)return;
  chatImages.clear();conversationAnchor=null;anchorRestore++;resizingConversation=false;restoredConversationTop=null;
  if($('note').textContent===PREVIOUS_FAILED)terminalNote('');
  Object.assign(convo,{source:v.source,generation:v.generation??null,forward:v.forward===true,start:v.start||0,first:v.first||0,total:v.total||0,follow:!start,pending:null,unread:false,clamped:false,direction:null,retry:null,previous:null,noPrevious:false,requestSpace:false});
  const c=conversationEl();c.replaceChildren();$('conversation-new').hidden=true;
  if(v.source!=='transcript'){showConversation();return;}
  placeTurns(v.turns);
  setConversationTop(start?0:c.scrollHeight);trimConversation(start?'bottom':'top');rememberConversation();conversationNavigation();
}
function conversationInvalidated(v){
  return v.source!=='transcript'||convo.forward&&v.forward!==true||v.total<convo.total||v.generation!=null&&v.generation!==convo.generation;
}
async function pollConversation() {
  if(document.hidden||conversationEl().hidden||convo.source!=='transcript')return;
  if(convo.loading){conversationAgain=true;return;}
  const version=convo.version;
  convo.loading=true;
  try {
    const part=latestConversationWindow()?pollPart():1e9;
    const v=await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,since:convo.total,part});
    if(document.hidden){updatePending.add('conversation');return;}
    if(version!==convo.version)return;
    if(conversationInvalidated(v)){await reloadConversationWindow(version);return;}
    if(conversationEl().hidden)return;
    if(!latestConversationWindow()){
      if(v.total>convo.total)convo.unread=true;
      convo.total=v.total;return;
    }
    // Whether to stay at the bottom is decided now, not when the ask left: the person may have
    // scrolled up to read while it was on its way.
    if(conversationSelection()||readingPointer)convo.follow=false;
    const follow=convo.follow;
    const grew=v.total>convo.total;
    // Turns or parts were left out between what the page has and the window it was sent: start again from it.
    if(v.start>convo.total-1||v.start===convo.total-1&&v.first>part){
      if(!follow){convo.pending=v;convo.unread=true;$('conversation-new').hidden=false;return;}
      conversationEl().replaceChildren();Object.assign(convo,{start:v.start,first:v.first||0});
    }
    if(!follow)rememberConversation();
    const c=conversationEl();
    if(!conversationRoom(conversationAdded(v.turns),'top')){convo.pending=v;convo.unread=true;return;}
    convo.total=v.total;placeTurns(v.turns);
    if(follow)setConversationTop(c.scrollHeight);
    flushConversationParts();
    if(follow){convo.pending=null;convo.unread=false;setConversationTop(c.scrollHeight);trimConversation('top');}else {restoreConversation();if(grew){convo.unread=true;$('conversation-new').hidden=false;}}
  } catch {} finally {conversationReadDone(version);}
}
async function loadOlder(attempt=0,trigger='automatic'){return loadConversationPage('older',attempt,trigger);}
async function loadNewer(){return loadConversationPage('newer');}
async function previousRequest(){
  if(convo.previous)return;
  const target=earlierRequest();
  if(target){focusRequest(target);return;}
  if(convo.forward&&!convo.noPrevious)await loadOlder(0,'request');
}
// The owner finds the request before the cursor and answers with the window that starts at it:
// one round trip however many parts lie between. An owner that predates `request` sends none; its
// reply is the ordinary page before the cursor, and the window-by-window search goes on from it.
// A reply from a rewritten transcript is returned as it is, for the caller to reload from.
const PREVIOUS_FAILED='Could not load the previous request. Try again.';
const REQUEST_STALL_MS=15000, REQUEST_LIMIT_MS=60000;
// A search ends in Retry when no read of it finishes within the stall time, or all of it takes more than the limit.
function searchDeadline(search){
  const expire=()=>{search.timedOut=true;search.cancelled=true;for(const read of conversationWindowReads)read.abort();};
  let stall=setTimeout(expire,REQUEST_STALL_MS);const whole=setTimeout(expire,REQUEST_LIMIT_MS);
  search.progress=()=>{clearTimeout(stall);stall=setTimeout(expire,REQUEST_STALL_MS);};
  search.stop=()=>{clearTimeout(stall);clearTimeout(whole);};
}
async function requestWindow(version,cursor,search){
  const v=await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,request:'previous',before:cursor.before,part:cursor.part});
  search.progress?.();
  if(version!==convo.version||search.cancelled)return null;
  if(!('request' in v)&&!conversationInvalidated(v))return searchRequestWindow(version,cursor,search,v);
  if(conversationInvalidated(v))return v;
  if(v.request==null)return null;
  if(v.turns.some(t=>t.index===v.request&&personRequest(t)))return v;
  throw Error('Conversation changed');
}
async function searchRequestWindow(version,cursor,search,first){
  let v=first;
  while(true){
    if(!v){
      v=await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,...cursor});
      search.progress?.();
      if(version!==convo.version||search.cancelled)return null;
    }
    if(conversationInvalidated(v))return v;
    const next={before:v.start,part:v.first||0};
    if(!v.turns.some(t=>t.blocks.length)||next.before>cursor.before||next.before===cursor.before&&next.part>=cursor.part)throw Error('Earlier history did not advance');
    const target=[...v.turns].reverse().find(personRequest);
    if(target){
      // Read forward from the found request so even one on a page boundary has room below it.
      const window=await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,after:target.index,part:0});
      search.progress?.();
      if(version!==convo.version||search.cancelled)return null;
      if(conversationInvalidated(window))return window;
      if(!window.turns.some(t=>t.index===target.index&&personRequest(t)))throw Error('Conversation changed');
      return {...window,request:target.index};
    }
    if(next.before===0&&next.part===0)return null;
    cursor=next;v=null;
  }
}
function previousFailed(direction){convo.retry={direction,replace:false,request:true};terminalNote(PREVIOUS_FAILED);}
async function loadConversationPage(direction,attempt=0,trigger='automatic'){
  const c=conversationEl(),older=direction==='older',request=trigger==='request',manual=trigger==='person'||request;
  if($('view').hidden||c.hidden||convo.source!=='transcript')return;
  if((resizingConversation||convo.loading)&&!manual)return;
  if(trigger==='automatic'&&(convo.direction!==direction||convo.retry?.direction===direction))return;
  if(older?convo.start===0&&convo.first===0:latestConversationWindow()){
    if(manual){convo.retry=null;conversationNavigation();}return;
  }
  if(!manual&&(older?c.scrollTop>CONVERSATION_LOAD:c.scrollTop+c.clientHeight<c.scrollHeight-CONVERSATION_LOAD))return;
  if(manual){
    const previous=convo.version++;
    if(conversationAnchor?.version===previous)conversationAnchor={...conversationAnchor,version:convo.version};
    anchorRestore++;resizingConversation=false;restoredConversationTop=null;conversationLastTop=c.scrollTop;
    cancelConversationRetry();
    for(const request of conversationWindowReads)request.abort();conversationWindowReads.clear();
    convo.loading=false;conversationAgain=true;convo.direction=direction;
  }
  const version=convo.version,cursor=older?{before:convo.start,part:convo.first}:conversationEnd();
  const replace=request||manual&&convo.retry?.replace;
  const search=request?{cancelled:false,timedOut:false}:null;if(request){convo.previous=search;searchDeadline(search);}
  cancelConversationRetry();convo.retry=null;convo.loading=true;conversationNavigation();
  try{
    const v=request?await requestWindow(version,cursor,search):await conversationRead({name:convo.name,machine:convo.machine,part_windows:true,...cursor});
    if(request&&!v){
      if(search.timedOut&&version===convo.version){previousFailed(direction);return;}
      if(version===convo.version&&!search.cancelled)convo.noPrevious=true;
      return;
    }
    if(version!==convo.version||convo.direction!==direction)return;
    if(conversationInvalidated(v)){await reloadConversationWindow(version);return;}
    const end=older?{before:convo.start,part:convo.first}:conversationEnd();
    if(JSON.stringify(end)!==JSON.stringify(cursor))return;
    const last=v.turns.at(-1),part=last?(last.first||0)+last.blocks.length:0;
    const next=older?{before:v.start,part:v.first||0}:last?(part<last.parts?{after:last.index,part}:{after:last.index+1,part:0}):cursor;
    const order=(older?next.before-cursor.before:next.after-cursor.after)||next.part-cursor.part;
    if(!v.turns.some(t=>t.blocks.length)||(older?order>=0:order<=0)){convo.retry={direction,replace:false};return;}
    rememberConversation();
    if(!replace&&!conversationRoom(conversationAdded(v.turns),older?'bottom':'top')){convo.retry={direction,replace:!!conversationSelection()};return;}
    if(replace){
      c.replaceChildren();placeTurns(v.turns);Object.assign(convo,{start:v.start,first:v.first||0});
      if(request){terminalNote('');focusRequest(c.querySelector(`.turn[data-index="${v.request}"]`));}
      else {setConversationTop(older?c.scrollHeight:0);rememberConversation();}
    }else if(older){
      const top=c.scrollTop,height=c.scrollHeight,first=c.firstElementChild;
      for(const t of v.turns){
        if(t.index===convo.start&&t.first<convo.first&&first){if(!(t.first||0))first.dataset.request=String(personRequest(t));first.querySelector(':scope>[data-part]').before(...blockElements(t));continue;}
        c.insertBefore(turnElement(t),first);
      }
      Object.assign(convo,{start:v.start,first:v.first||0});setConversationTop(top+c.scrollHeight-height);
    }else {placeTurns(v.turns);restoreConversation();}
    if(!older)convo.total=v.total;chatImages.refresh();
  }catch{
    if(search?.timedOut&&version===convo.version){previousFailed(direction);return;}
    if(version!==convo.version||search?.cancelled||convo.direction!==direction)return;
    convo.retry={direction,replace:false,...(request?{request:true}:{})};
    if(request){terminalNote(PREVIOUS_FAILED);return;}
    if(attempt===0)conversationRetryTimer=setTimeout(()=>{
      conversationRetryTimer=null;
      if(version===convo.version&&convo.direction===direction)loadConversationPage(direction,1,'retry');
    },1500);
  }finally{search?.stop?.();if(version===convo.version&&convo.previous===search)convo.previous=null;conversationReadDone(version);}
}
$('conversation-retry').onclick=()=>{
  if(!convo.retry)return;
  if(convo.retry.request)previousRequest();else loadConversationPage(convo.retry.direction,0,'person');
};
window.addEventListener('online',()=>{if(convo.retry&&!convo.retry.replace&&!convo.retry.request)loadConversationPage(convo.retry.direction,0,'retry');});
document.addEventListener('visibilitychange',()=>{if(document.hidden)cancelConversationRetry();});
let conversationAnchor=null, resizingConversation=false;
const readingSelector='p,li,pre,table,h1,h2,h3,h4,blockquote,.tool,.chat-attachment';
const readingElements=block=>[...(block.matches(readingSelector)?[block]:[]),...block.querySelectorAll(readingSelector)];
function anchoredElement(anchor) {
  if(!anchor||anchor.version!==convo.version)return null;
  const block=conversationEl().querySelector(`.turn[data-index="${anchor.turn}"]>[data-part="${anchor.part}"]`);
  return block?readingElements(block)[anchor.leaf]:null;
}
function rememberConversation() {
  const c=conversationEl();if(c.hidden||resizingConversation||convo.clamped||!convo.follow&&c.scrollHeight<=c.clientHeight+4)return;
  const r=c.getBoundingClientRect();
  const element=[...c.querySelectorAll(readingSelector)].find(e=>{const box=e.getBoundingClientRect();return box.height>0&&box.bottom>r.top+1;});
  if(!element){conversationAnchor=null;return;}
  const block=element.closest('[data-part]'),box=element.getBoundingClientRect();
  conversationAnchor={version:convo.version,turn:element.closest('.turn').dataset.index,part:block.dataset.part,leaf:readingElements(block).indexOf(element),offset:(r.top-box.top)/box.height,bottom:convo.follow};
}
let anchorRestore=0, restoredConversationTop=null;
function restoreConversation() {
  const c=conversationEl(),anchor=conversationAnchor;
  if(c.hidden||conversationSelection()||readingPointer||!anchoredElement(anchor))return;
  const restoring=++anchorRestore;resizingConversation=true;restoredConversationTop=c.scrollTop;
  requestAnimationFrame(()=>{
    if(restoring!==anchorRestore)return;
    if(conversationSelection()||readingPointer){resizingConversation=false;return;}
    const element=anchoredElement(anchor);
    if(element){
      const box=element.getBoundingClientRect(),wanted=convo.follow?c.scrollHeight:c.scrollTop+box.top+anchor.offset*box.height-c.getBoundingClientRect().top;
      setConversationTop(wanted);restoredConversationTop=c.scrollTop;convo.clamped=!convo.follow&&Math.abs(c.scrollTop-wanted)>1;
    }
    requestAnimationFrame(()=>{if(restoring===anchorRestore){resizingConversation=false;driveConversation();}});
  });
}
function scrollingIntent(direction){
  if(convo.previous){convo.previous.cancelled=true;for(const read of conversationWindowReads)read.abort();}
  if(direction&&direction!==convo.direction){cancelConversationRetry();convo.retry=null;convo.direction=direction;}
  convo.clamped=false;resizingConversation=false;anchorRestore++;
}
conversationEl().addEventListener('wheel',e=>{if(e.deltaY)scrollingIntent(e.deltaY>0?'newer':'older');},{passive:true});
let readingPointer=null;
conversationEl().addEventListener('pointerdown',e=>{readingPointer={id:e.pointerId,y:e.clientY,part:e.target.closest('[data-part]')};},{passive:true});
conversationEl().addEventListener('pointermove',e=>{if(readingPointer?.id===e.pointerId&&Math.abs(e.clientY-readingPointer.y)>4)scrollingIntent(e.clientY>readingPointer.y?'older':'newer');},{passive:true});
for(const event of ['pointerup','pointercancel'])document.addEventListener(event,()=>{readingPointer=null;requestAnimationFrame(flushConversationParts);},{passive:true});
// The browser ends a pointer (pointercancel) when it takes over a native pan, but the finger is still down: only the touch list says when it lifts.
// The listeners for the rest of a gesture are added at its touchstart and removed when no finger is left. A touch that ends on a node the page
// has since replaced never reaches the document, so the touchstart target is listened to as well.
let touching=0;
const touchRest=['touchmove','touchend','touchcancel'], touchTargets=new Set();
function touchChanged(e){
  touching=e.touches.length;
  if(touching)return;
  for(const type of touchRest){document.removeEventListener(type,touchChanged,{capture:true});for(const node of touchTargets)node.removeEventListener(type,touchChanged);}
  touchTargets.clear();requestAnimationFrame(flushConversationParts);
}
document.addEventListener('touchstart',e=>{
  touching=e.touches.length;touchTargets.add(e.target);
  for(const type of touchRest){document.addEventListener(type,touchChanged,{capture:true,passive:true});e.target.addEventListener(type,touchChanged,{passive:true});}
},{capture:true,passive:true});
document.addEventListener('keydown',e=>{if(!e.target.closest('input,textarea,select,[contenteditable]')&&['PageUp','PageDown','Home','End','ArrowUp','ArrowDown',' '].includes(e.key))scrollingIntent(['PageUp','Home','ArrowUp'].includes(e.key)?'older':'newer');});
window.addEventListener('resize',restoreConversation);
new ResizeObserver(restoreConversation).observe(conversationEl());
$('conversation').addEventListener('scroll',()=>{
  const c=conversationEl();
  const moved=c.scrollTop-conversationLastTop;conversationLastTop=c.scrollTop;
  if(!c.hidden&&!$('view').hidden&&convo.source==='transcript'&&!resizingConversation&&Math.abs(moved)>1)scrollingIntent(moved>0?'newer':'older');
  if(!resizingConversation&&!convo.clamped&&c.scrollHeight>c.clientHeight+4){convo.follow=atBottom()&&latestConversationWindow();rememberConversation();}
  if(convo.follow){convo.requestSpace=false;if(!convo.pending)convo.unread=false;}
  conversationNavigation();driveConversation();
},{passive:true});
async function jumpConversation(start) {
  const version=++convo.version;cancelConversationRetry();convo.retry=null;convo.direction=null;
  for(const request of conversationReads)request.abort();conversationReads.clear();conversationWindowReads.clear();
  convo.loading=true;conversationAgain=false;conversationNavigation();
  try{await reloadConversationWindow(version,start);}
  catch(error){if(version===convo.version)terminalNote(error.message);}
  finally{conversationReadDone(version);}
}
$('conversation-previous').onclick=previousRequest;
$('conversation-new').onclick=()=>jumpConversation(false);
$('to-pane').onclick=()=>{$('more-ops').open=false;convo.pane=!convo.pane;showConversation();if(convo.pane){follow(true);drawLatest();}else if(!convo.follow||!convo.pending)pollConversation();};
async function refresh() {
  if (document.hidden || !current || $('view').hidden) return;
  if(screenPoll){
    if(!screenAgain){
      const pending=screenDone.then(()=>{
        if(screenAgain!==pending)return;
        screenAgain=null;
        return refresh();
      });
      screenAgain=pending;
    }
    return screenAgain;
  }
  let finished;screenDone=new Promise(resolve=>{finished=resolve;});
  const controller = new AbortController(); screenPoll = controller;
  const deadline = setTimeout(() => controller.abort(), 15000);
  const target = current, computer=currentMachine, version = viewing, request = ++screenRequest, frameVersion=streamFrameVersion;
  try {
    const v = await api('/api/screen', { name: target, machine:computer, lines: 60 }, undefined, controller.signal);
    if(document.hidden){updatePending.add('screen');return;}
    if (version !== viewing || request !== screenRequest || screenPoll !== controller || $('view').hidden) return;
    const previousRun=latest?.run,previousWarning=navigationReceipt(previousRun)?.warning,previousInputNotice=latest?.input_notice;
    latest = v;
    if(frameVersion!==streamFrameVersion&&streamFrame?.run===v.run&&streamFrame.agent_id===currentSession?.agent_id)latest={...v,text:streamFrame.text};
    if (following) drawLatest();
    viewTitle(target, v.status);
    pollConversation();
    // The sidebar beside the view (iPad) shows this session's state as the view does.
    const shown = sessionRows.find(s => s.name === target && (s.machine || '') === computer);
    if (shown && shown.status !== v.status) { shown.status = v.status; renderNavigation(); }
    $('session-ops').dataset.stopped = ['stopped', 'exited'].includes(v.status);
    $('session-ops').querySelector('[data-op=start]').textContent = 'Restart ' + target;
    blocked = v.status === 'blocked'; stopped = ['stopped', 'exited'].includes(v.status); $('composer').dataset.blocked = blocked;
    renderAnswer(blocked && v.dialog && !v.dialog_cut_off ? {...v.dialog, run: v.run} : null); controls();
    const receipt=navigationReceipt(v.run);
    const sameDialog=receipt && (receipt.warning?v.status===receipt.status:blocked) && (v.dialog ? v.dialog.text===receipt.dialog : receipt.warning&&!receipt.dialog || receipt.frame!==null && receiptFrame(v.text,receipt.question)===receipt.frame);
    if (receipt && !sameDialog) navigationReceipt(v.run,false);
    if(previousWarning&&previousRun!==v.run)navigationReceipt(previousRun,false);
    if(!sameDialog&&[receipt?.warning,previousWarning].includes($('note').textContent))terminalNote('');
    if (sameDialog) terminalNote(receipt.warning||partialReceipt);
    else if (v.harness==='hermes'&&v.queued>0) terminalNote((v.stalled?'Stalled: ':'')+v.queued+' message(s) held; not sent yet. '+(v.input_notice||(v.hold==='typing'?"Waiting for the computer draft.":'Waiting for input to become ready.')));
    else if (v.input_notice) terminalNote(v.input_notice);
    else if (blocked && v.dialog_cut_off) terminalNote(CUT_OFF);
    else if (Object.values(staleDialogNotes).includes($('note').textContent)) terminalNote(blocked?(v.dialog?staleDialogNotes.dialog:staleDialogNotes.keys):staleDialogNotes.gone);
    else if (blocked && !v.dialog) terminalNote(conversationEl().hidden?BLOCKED:CHAT_BLOCKED);
    else if (([BLOCKED, CHAT_BLOCKED, COMPUTER_ONLY, HELD_INPUT, SCREEN_TIMEOUT, partialReceipt,CUT_OFF,previousInputNotice].includes($('note').textContent)||/^(Stalled: )?\d+ message\(s\) held;/.test($('note').textContent))) terminalNote('');
    pendingSendNote();
  } catch (e) {
    if (version === viewing && request === screenRequest && screenPoll === controller) terminalNote(controller.signal.aborted ? SCREEN_TIMEOUT : e.message);
  } finally {
    finished();
    clearTimeout(deadline);
    if (screenPoll === controller) screenPoll = null;
  }
}

// Only the person switches sessions; drafts and in-flight results stay with their recipient.
function view(name, computer=machine) {
  saveDraft(); parkConversation(); stopTimer(); viewing++;
  terminalHistory?.abort();terminalHistory=null;terminalLines=60;
  currentSession = sessionRows.find(s=>s.name===name&&s.machine===computer);
  current = name; currentMachine = computer; latest = null; blocked = true;
  show('view');
  const recipient = name;
  $('text').value = drafts.get(recipientKey())?.text || '';
  $('send-target').textContent = 'Input for ' + recipient;
  $('send').setAttribute('aria-label', 'Send to ' + recipient);
  viewTitle(name, sessionRows.find(s => s.name === name && (s.machine || '') === computer)?.status);
  $('screen').textContent = ''; terminalNote(''); renderAnswer(null);
  stopped=['stopped','exited'].includes(sessionRows.find(s=>s.name===name&&s.machine===computer)?.status);
  $('session-ops').dataset.stopped=stopped;
  attachments.render();
  follow(true); controls(); layoutComposer(); startUpdates();openConversation(name, computer); const ready=refresh();
  const key=recipientKey(),version=viewing;pendingSendNote();
  void ready.then(()=>recoverSend(key,name,computer,version));
  return ready;
}

// The dialog's own choices as buttons. A tap names the dialog it showed, so a dialog answered
// elsewhere meanwhile gets nothing; the page then shows the one on screen.
let shownDialog = null;
function renderAnswer(dialog) {
  $('answer').hidden = !dialog;
  $('answer').style.maxHeight = '60dvh'; $('answer').style.overflowY = 'auto';
  if (!dialog) { shownDialog = null; $('answer').replaceChildren();if([earlyConfirmation,earlyAnswer,selectionHint].includes($('note').textContent))terminalNote('');return; }
  const same = shownDialog?.text === dialog.text && shownDialog?.run===dialog.run;
  shownDialog = dialog;
  if (same) return;
  if([earlyConfirmation,earlyAnswer,selectionHint].includes($('note').textContent))terminalNote('');
  delete $('answer').dataset.folded;
  armAnswer();
  const choices = new Set(dialog.choices.map(c => c.key + '. ' + c.label)), ask = document.createElement('pre');
  ask.className = 'ask'; ask.textContent = dialog.prompt ?? dialog.text.split('\n').filter(l => !choices.has(l)).join('\n');
  const ordered=dialog.confirm_key?[...dialog.choices.filter(c=>c.key===dialog.confirm_key),...dialog.choices.filter(c=>c.key!==dialog.confirm_key)]:dialog.choices;
  $('answer').replaceChildren(ask, ...ordered.map(c => {
    const b = button('', event => answer(c.key,event)); b.dataset.key = c.key; b.title = c.key; const words=c.label.split('\n'),label=span('label',words.shift()); label.style.minWidth='0';
    if(c.key===dialog.confirm_key){b.dataset.confirm='true';b.style.marginBottom='16px';}
    if(words.length){const detail=document.createElement('small');detail.textContent=words.join('\n');detail.style.display='block';detail.style.whiteSpace='pre-wrap';detail.style.marginTop='4px';label.append(document.createTextNode('\n'),detail);}
    b.append(span('key', ({BTab:'⇧⇥',Tab:'⇥',Enter:'↵',Up:'↑',Down:'↓',Left:'←',Right:'→'})[c.key] || c.key), label); return b;
  }));
}
async function answer(key,event) {
  if (sending || !current || !shownDialog || !pressAllowed(key,event)) return;
  const target = current, computer = currentMachine, version = viewing, recipient=recipientKey(), seen = {run: shownDialog.run, inputs: shownDialog.inputs, text: shownDialog.text};
  const context=inputContext();
  let receipt='',review=false;
  navigationReceipt(seen.run,false,recipient);
  sending = true; controls(); terminalNote('Sending ' + key + ' to ' + target + '…');
  try {
    const result=await api('/api/keys', {name: target, machine: computer, key, seen});
    review=result.review===true;
    if (version === viewing) terminalNote('');
  } catch (e) {
    if (/navigation (?:keys sent|may have moved the cursor).*Enter not sent/.test(e.message)) receipt=partialReceipt;
    if (receipt) navigationReceipt(seen.run,context,recipient);
    const message=receipt||(/stale_dialog/.test(e.message)?staleDialogNotes.checking:uncertainInput(e,context,seen.run,recipient));
    if (version === viewing) terminalNote(message);
  }
  if (version === viewing) {
    await refresh();
    for (let attempt=0;review&&attempt<10&&version===viewing&&latest?.run===seen.run&&latest?.status==='blocked'&&latest?.dialog?.text===seen.text;attempt++) {
      await new Promise(resolve=>setTimeout(resolve,100));await refresh();
    }
    if (receipt && version === viewing && latest?.run === seen.run && navigationReceipt(seen.run,undefined,recipient)) terminalNote(receipt);
    if(review&&version===viewing&&latest?.run===seen.run&&shownDialog&&!$('note').textContent)terminalNote(shownDialog.confirm_key?earlyConfirmation:selectionHint);
  }
  sending = false; controls();
}

async function answerScreen(key,event) {
  if (sending || !current || !latest?.seen || !pressAllowed(key,event,true)) return;
  const target = current, computer = currentMachine, version = viewing, recipient=recipientKey(), seen = latest.seen;
  const context=inputContext();
  navigationReceipt(seen.run,false,recipient);
  sending = true; controls();
  try {
    await api('/api/keys', {name:target, machine:computer, key, seen});
    if (version === viewing) terminalNote('');
  } catch (e) {
    const message=/stale_dialog/.test(e.message)?'That screen changed; check the keys below again.':uncertainInput(e,context,seen.run,recipient);
    if (version === viewing) terminalNote(message);
  }
  sending = false; controls();
  if (version === viewing) await refresh();
}

// Uploading stages files only. Paths enter the recipient's prompt at the person's Send.
function setupAttachments() {
  const drafts = new Map(), composer = $('composer');
  let uploadQueue = Promise.resolve();
  const tools = document.createElement('div'); tools.className = 'attachment-tools';
  const button = document.createElement('button'); button.type = 'button'; button.textContent = '＋';button.title='Attach images or files';
  button.id = 'attach'; shellElements.set('attach',button); button.setAttribute('aria-label', 'Attach images or files');
  const input = document.createElement('input'); input.type = 'file'; input.multiple = true; input.hidden = true; input.id = 'attach-files';
  const chips = document.createElement('div'); chips.id = 'attachments'; chips.setAttribute('aria-label', 'Attachments');
  tools.append(chips); composer.querySelector('.input-row').before(tools);
  composer.querySelector('.input-actions').prepend(button, input);
  const items = () => drafts.get(recipientKey()) || [];
  function updateControls(disabled = $('send').disabled) {
    button.disabled = disabled || !latest?.run;
    for (const remove of chips.querySelectorAll('button')) remove.disabled = sending;
  }
  async function discard(a) {
    if (!a.upload) return;
    try { await api('/api/upload', {action:'remove',name:sessionRows.find(s=>s.agent_id===a.expected?.agent_id&&s.machine===a.machine)?.name||a.target,run:a.run,expected:a.expected,upload:a.upload,machine:a.machine}); }
    catch (e) { if (recipientKey() === a.key) terminalNote('File removed from message. '+e.message); }
  }
  function render() {
    const rows = items();
    for (const node of [...chips.children]) if (!rows.some(a=>a.chip===node)) node.remove();
    for (const a of rows) {
      if (!a.chip) {
        a.chip = document.createElement('span'); a.chip.className = 'attachment-chip';
        a.label = document.createElement('span'); a.label.textContent = a.file.name || 'Image';
        a.status = document.createElement('small'); a.status.setAttribute('role','status');
        a.progressBar = document.createElement('progress'); a.progressBar.max = 100; a.progressBar.setAttribute('aria-label','Upload '+a.file.name);
        const remove = document.createElement('button'); remove.type = 'button'; remove.textContent = '×'; remove.setAttribute('aria-label','Remove '+a.file.name);
        remove.onclick = () => { a.removed = true; drafts.set(a.key,(drafts.get(a.key)||[]).filter(x=>x!==a)); render(); controls(); discard(a); };
        a.chip.append(a.label,a.status,a.progressBar,remove);
      }
      if (a.preview && !a.thumbnail) { a.thumbnail = document.createElement('img');a.thumbnail.onerror=()=>{a.thumbnail?.remove();a.thumbnail=null;a.preview=null;a.previewFailed=true;if(recipientKey()===a.key)render();}; a.thumbnail.src = a.preview; a.thumbnail.alt = ''; a.chip.prepend(a.thumbnail); }
      a.status.textContent = a.error || (a.path ? 'Ready'+(a.previewFailed?' · preview unavailable':'') : !a.started ? 'Waiting…' : a.progress === 100 ? 'Saving…' : 'Uploading '+a.progress+'%');
      a.progressBar.value = a.progress; a.progressBar.hidden = Boolean(!a.started || a.path || a.error);
      if (!a.chip.isConnected) chips.append(a.chip);
    }
    updateControls(); layoutComposer();
  }
  function read(file) {
    return new Promise((resolve,reject) => { const r = new FileReader(); r.onload = () => resolve(r.result); r.onerror = () => reject(Error('Could not read '+file.name)); r.readAsDataURL(file); });
  }
  function upload(a, data) {
    return new Promise((resolve,reject) => {
      const xhr = new XMLHttpRequest(); xhr.open('POST','/api/upload'); xhr.setRequestHeader('Content-Type','application/json'); xhr.setRequestHeader('X-PCTL','1'); xhr.timeout = 15*60*1000;
      xhr.upload.onprogress = e => { if (e.lengthComputable) { a.progress = Math.round(100*e.loaded/e.total); if (recipientKey()===a.key && !a.removed) render(); } };
      xhr.onload = () => { let v; try { v = JSON.parse(xhr.responseText); } catch { return reject(Error('Upload failed ('+xhr.status+')')); }
        if (xhr.status===401) window.PCTL.unauthorized();
        xhr.status===200 ? resolve(v) : reject(Error(v.error || 'Upload failed ('+xhr.status+')'));
      };
      xhr.onerror = () => reject(Error('Upload failed; check the connection'));
      xhr.ontimeout = () => reject(Error('Upload timed out'));
      xhr.send(JSON.stringify({action:'upload',name:sessionRows.find(s=>s.agent_id===a.expected?.agent_id&&s.machine===a.machine)?.name||a.target,run:a.run,expected:a.expected,machine:a.machine,filename:a.file.name || 'image.png',data}));
    });
  }
  async function add(files) {
    if (button.disabled) return;
    for (const file of files) {
      if (items().length>=10) { terminalNote('Attach at most 10 files per message'); break; }
      if (file.size>20*1024*1024) { terminalNote(file.name+': Files must be 20 MiB or smaller'); continue; }
      const a = {file,key:recipientKey(),target:current,machine:currentMachine,run:latest.run,expected:expectedSession(currentSession),progress:0};
      drafts.set(a.key,[...items(),a]); render(); controls();
      uploadQueue = uploadQueue.then(async () => {
        if (a.removed) return;
        a.started = true; if (recipientKey()===a.key) render();
        try {
          const url = await read(file);
          if (a.removed) return;
          if (/^image\/(png|jpeg|gif|webp|avif|heic|heif)$/.test(file.type)||/\.hei[cf]$/i.test(file.name)) { a.preview = url.replace(/^data:[^;]*;/, 'data:'+(file.type||'image/heic')+';'); if (recipientKey()===a.key) render(); }
          const result = await upload(a,url.slice(url.indexOf(',')+1));
          a.upload = result.upload; a.path = result.path;
          if (a.removed) await discard(a);
        } catch (e) { a.error = e.message; }
        if (recipientKey()===a.key && !a.removed) { render(); controls(); }
      }).catch(message);
    }
  }
  button.onclick = () => input.click();
  input.onchange = () => { add([...input.files]); input.value = ''; };
  composer.addEventListener('paste',e => { const files = [...(e.clipboardData?.files || [])]; if (files.length) { e.preventDefault(); add(files); } });
  composer.addEventListener('dragover',e => { if (e.dataTransfer?.types.includes('Files')) { e.preventDefault(); composer.classList.add('file-over'); } });
  composer.addEventListener('dragleave',e => { if (!composer.contains(e.relatedTarget)) composer.classList.remove('file-over'); });
  composer.addEventListener('drop',e => { const files = [...(e.dataTransfer?.files || [])]; if (files.length) { e.preventDefault(); composer.classList.remove('file-over'); add(files); } });
  return {items,add,controls:updateControls,render, sent(target, files, computer) { const key=files[0]?.key||recipientKey(target,computer); drafts.set(key,(drafts.get(key)||[]).filter(a=>!files.includes(a))); if(recipientKey()===key) render(); }};
}
const attachments = setupAttachments();

const sendRecoveries = new Map();
function savedSend(key) {
  const a=drafts.get(key)?.attempt;
  if(!a)return null;
  if(!/^[a-f0-9]{32}$/.test(a.id)||typeof a.run!=='string'||typeof a.text!=='string'||typeof a.draft!=='string'||!Array.isArray(a.uploads)||!a.uploads.every(id=>typeof id==='string'))throw Error('This saved send cannot be checked. Keep your draft and check the session before starting a new message.');
  return a;
}
function sendMessage(result,target,recovered=false) {
  if(result.result?.startsWith('delivered'))return (recovered?'This message already reached ':'Text reached ')+target+"'s terminal. "+(recovered?'Nothing was sent again. ':'')+'Check the session for a reply.';
  if(result.result==='not_sent')return 'Not delivered to '+target+': Enter was not sent. Check for unsubmitted text in the terminal; clear or send it at the computer. Your draft is kept.';
  if(result.result?.startsWith('queued'))return 'Your message was queued for '+target+'. Check the session for a reply.';
  if(result.result==='mixed_draft')return 'Not delivered to '+target+': text is left unsubmitted in the terminal. Clear or send it at the computer; do not resend while text remains.';
  return 'Delivery outcome unknown for '+target+'. Check the session before starting another send. Your draft is kept.';
}
function pendingSendNote() {
  if(sending||!current)return;
  const a=drafts.get(recipientKey())?.attempt,receipt=navigationReceipt(latest?.run);
  if(!a||receipt)return;
  const notice=a.state==='queued'&&typeof a.message==='string'?a.message:'The earlier send is still unconfirmed. Check the session before starting a new message. Your draft is kept.';
  const replaceable=['',BLOCKED,CHAT_BLOCKED,notice,BLOCKED+' '+notice,CHAT_BLOCKED+' '+notice];
  if(replaceable.includes($('note').textContent))terminalNote((blocked&&!shownDialog?(conversationEl().hidden?BLOCKED:CHAT_BLOCKED)+' ':'')+notice);
}
function unknownSend(error,context,attempt,key) {
  const message=error.message,receipt=navigationReceipt(attempt.run,undefined,key);
  if(!receipt||receipt.warning){
    uncertainInput(Object.assign(new Error(message),{code:'outcome_unknown'}),context,attempt.run,key);
    navigationReceipt(attempt.run,{...navigationReceipt(attempt.run,undefined,key),request_id:attempt.id},key);
  }
  if(drafts.get(key)?.attempt?.id===attempt.id)storeDraft(key,{attempt:{...drafts.get(key).attempt,state:'unknown',message}});
  return message;
}
function completeSend(result,attempt,key,target,computer,recovered=false) {
  const message=sendMessage(result,target,recovered);
  if(drafts.get(key)?.attempt?.id!==attempt.id)return message;
  const accepted=result.result?.startsWith('delivered')||result.result?.startsWith('queued'),finished=accepted||['not_sent','mixed_draft'].includes(result.result);
  if(accepted){
    const files=recipientKey()===key?attachments.items().filter(a=>attempt.uploads.includes(a.upload)):[];
    attachments.sent(target,files,computer);
  }
  const record=drafts.get(key),patch={attempt:finished?null:{...record.attempt,state:result.result?.startsWith('queued')?'queued':'unknown',message}};
  if(accepted&&record.text===attempt.draft){patch.text='';if(recipientKey()===key&&$('text').value===attempt.draft)$('text').value='';}
  if(accepted&&record.attachments)patch.attachments=record.attachments.filter(a=>!attempt.uploads.includes(a.upload));
  storeDraft(key,patch);
  const receipt=navigationReceipt(attempt.run,undefined,key);
  if(finished&&receipt?.request_id===attempt.id)navigationReceipt(attempt.run,false,key);
  return message;
}
async function recoverSend(key,target,computer,version) {
  let attempt;
  try {attempt=savedSend(key);}catch(error){if(version===viewing)terminalNote(error.message);return;}
  if(!attempt||sendRecoveries.get(key)===attempt.id)return;
  sendRecoveries.set(key,attempt.id);
  const context=recipientKey()===key?inputContext():{dialog:'',question:'',frame:null,status:'unknown'};
  const controller=new AbortController(),deadline=setTimeout(()=>controller.abort(),8000);
  try {
    const status=await api('/api/prompt-status',{name:target,machine:computer,run:attempt.run,request_id:attempt.id},undefined,controller.signal);
    if(drafts.get(key)?.attempt?.id!==attempt.id)return;
    if(status.request_id!==attempt.id||status.run!==attempt.run)throw Error('The send receipt did not match this message.');
    let message;
    if(status.state==='complete')message=completeSend(status.response,attempt,key,target,computer,true);
    else if(status.state!=='not_found')message=unknownSend(new Error(attempt.message||'The earlier send has no confirmed outcome. Check the session; retrying this send will not type it again.'),context,attempt,key);
    if(message&&version===viewing&&recipientKey()===key&&(!navigationReceipt(latest?.run)||navigationReceipt(latest?.run)?.warning))terminalNote(message);
  }catch(error){
    if(drafts.get(key)?.attempt?.id===attempt.id){
      const message=SEND_ERRORS[error.code]||unknownSend(new Error('The earlier send could not be checked. Check the session before starting another send. Your draft is kept.'),context,attempt,key);
      if(version===viewing&&recipientKey()===key&&(!navigationReceipt(latest?.run)||navigationReceipt(latest?.run)?.warning))terminalNote(message);
    }
  }finally{clearTimeout(deadline);if(sendRecoveries.get(key)===attempt.id)sendRecoveries.delete(key);}
}
async function sendInput(key,event) {
  if(sending||!current||$('view').hidden)return;
  if(blocked){if(key&&latest?.seen&&conversationEl().hidden)return answerScreen(key,event);terminalNote(conversationEl().hidden?BLOCKED:CHAT_BLOCKED);return;}
  const target=current,computer=currentMachine,draftKey=recipientKey(),version=viewing,typed=$('text').value,files=attachments.items().slice();
  const context=inputContext(),run=latest?.run;
  let attempt;
  if(!key){
    try {attempt=savedSend(draftKey);}catch(error){terminalNote(error.message);return;}
    const uploads=files.map(a=>a.upload);
    const same=attempt&&attempt.draft===typed&&(!files.length||JSON.stringify(attempt.uploads)===JSON.stringify(uploads));
    if(!same){
      if(files.some(a=>!a.path||a.error))return;
      if(files.some(a=>a.run!==run)){terminalNote('This session restarted. Remove and attach the files again.');return;}
      const text=typed+(files.length?'\n\nAttached files:\n'+files.map(a=>JSON.stringify(a.path)).join('\n'):'');
      if(!text.trim())return;
      if(!Number.isSafeInteger(latest?.prompt_epoch)||latest.prompt_epoch<=0){terminalNote('This device needs send-receipt support before sending this message. Your draft is kept.');return;}
      const id=latest.prompt_epoch.toString(16).padStart(8,'0')+Array.from(crypto.getRandomValues(new Uint8Array(12)),n=>n.toString(16).padStart(2,'0')).join('');
      attempt={id,run,text,draft:typed,uploads,state:'pending'};
    }
    if(!storeDraft(draftKey,{text:typed,attempt})){terminalNote('This browser could not keep a record of this send. This press sent nothing. Keep your draft and check the session.');return;}
  }
  const previous=!key&&navigationReceipt(run,undefined,draftKey),risk='An earlier message may also have arrived.';
  const prior=previous?.warning?{...previous,warning:risk}:null;
  navigationReceipt(run,prior||false,draftKey);
  const stillPrior=()=>prior&&navigationReceipt(run,undefined,draftKey)===prior;
  const withPrior=(message,keep)=>{if(!keep)return message;const receipt=message+' '+risk;navigationReceipt(run,{...prior,warning:receipt},draftKey);return receipt;};
  sending=true;controls();terminalNote('Sending to '+target+'…'+(prior?' '+risk:''));
  const controller=key?null:new AbortController(),deadline=controller?setTimeout(()=>controller.abort(),9000):null;
  let responded=false,posted=false;
  try {
    let result;
    if(key)result=await api('/api/keys',{name:target,machine:computer,key});
    else {
      const status=await api('/api/prompt-status',{name:target,machine:computer,run:attempt.run,request_id:attempt.id},undefined,controller.signal);
      if(status.request_id!==attempt.id||status.run!==attempt.run)throw Error('The send receipt did not match this message. Nothing new was sent.');
      if(status.state==='complete')result={...status.response,deduplicated:true};
      else if(status.state==='not_found'){
        posted=true;
        result=await api('/api/prompt',{name:target,machine:computer,run:attempt.run,request_id:attempt.id,text:attempt.text,...(attempt.uploads.length?{uploads:attempt.uploads}:{})},undefined,controller.signal);
      }else throw Object.assign(new Error('The earlier send has no confirmed outcome. Check the session; retrying this send will not type it again.'),{code:'outcome_unknown'});
    }
    responded=true;
    const keep=stillPrior()&&(!result.deduplicated||prior.request_id!==attempt?.id);
    let message=key?'Sent to '+target+'.':completeSend(result,attempt,draftKey,target,computer,result.deduplicated===true);
    if(!key&&!result.result?.startsWith('delivered')&&!['not_sent','mixed_draft'].includes(result.result)&&!result.result?.startsWith('queued'))message=unknownSend(new Error(message),context,attempt,draftKey);
    message=withPrior(message,keep);
    if(version===viewing)terminalNote(message);
  }catch(error){
    const keep=stillPrior();
    const unknown=!key&&(error.code==='outcome_unknown'||!responded&&(!error.code&&posted||controller?.signal.aborted||['TypeError','SyntaxError'].includes(error.name)));
    const detail=error.status>=400&&error.status<500&&error.code!=='outcome_unknown'?error.message+' ':'';
    const message=unknown?unknownSend(new Error(error.code==='outcome_unknown'?error.message:'Delivery outcome unknown for '+target+'. '+detail+'Check the session before starting another send. Your draft is kept.'),context,attempt,draftKey):uncertainInput(error,context,run,draftKey);
    if(version===viewing)terminalNote(withPrior(message,keep));
  }finally{clearTimeout(deadline);}
  sending=false;controls();layoutComposer();
  if(version===viewing)await refresh();
  if(!key&&posted&&drafts.get(draftKey)?.attempt)void recoverSend(draftKey,target,computer,version);
}
$('send').onclick = () => sendInput();
const OPS = {start:'/api/session-start', shell:'/api/session-shell', stop:'/api/session-stop', restart:'/api/session-restart', end:'/api/session-end', remove:'/api/session-remove', main:'/api/project-main'};
const ASK = {stop: n => 'Stop ' + n + '? Work in progress may be lost. Its conversation is kept.', restart: n => 'Restart ' + n + '? It stops the current run and starts again. Work in progress may be lost.', end: n => 'End ' + n + '? It stops and leaves the list. Its conversation is kept.', remove: n => 'Remove ' + n + ' from the list? Its conversation is not deleted.'};
async function sessionOp(op) {
  if (sending || !current || $('view').hidden) return;
  const target = current, computer=currentMachine, run = latest?.run || undefined;let version=viewing;
  const context=inputContext(),recipient=recipientKey();
  if (ASK[op] && !confirm(ASK[op](target))) return;
  $('more-ops').open = false;
  navigationReceipt(run,false);
  sending = true; controls(); terminalNote('Asking ' + target + '…');
  try {
    const v = await api(OPS[op], {name: target, machine:computer, run});
    if(v.session?.agent_id){
      const row={...v.session,machine:computer};sessionRows=sessionRows.map(s=>s.machine===computer&&s.agent_id===row.agent_id?row:s);
      if(version===viewing&&currentSession?.agent_id===row.agent_id){
        const changed=currentSession.harness!==row.harness||currentSession.conversation!==row.conversation||!row.conversation&&currentSession.run_id!==row.run_id;
        if(changed){saveDraft();parkConversation();}
        currentSession=row;stopTimer();for(const request of conversationReads)request.abort();conversationReads.clear();convo.loading=false;version=++viewing;convo.version++;if(conversationAnchor)conversationAnchor.version=convo.version;
        latest=null;history.replaceState({...history.state,session:{owner:computer,...expectedSession(row)}},'',location.href);
        if(changed)openConversation(target,computer);startUpdates();renderNavigation();
      }
    }
    if (version === viewing) terminalNote(v.say || 'Done.');
    if (op === 'end' || op === 'remove') { await loadData(); if (version === viewing) $('back').click(); }
    // Exit to shell: the shell it made is what the person looks at now, unless they moved on meanwhile.
    if (op === 'shell' && v.name) { await loadData(); if (version === viewing) { sending = false; return view(v.name,computer); } }
  } catch (e) {
    const message=uncertainInput(e,context,run,recipient);
    if (version === viewing) terminalNote(message);
  }
  sending = false; controls();
  if (version === viewing) await refresh();
}
for (const button of opButtons) button.onclick = () => sessionOp(button.dataset.op);
$('save').onclick = async () => {
  const token = $('token').value.trim();
  $('token').value = '';
  try { await api('/api/login', {}, token); $('where').textContent = ''; await list(); }
  catch (e) { loginMessage(e); }
};
$('forget').onclick = async () => {
  try { await api('/api/logout'); current=null; drafts.clear();try{sessionStorage.removeItem(draftStorage);}catch{} $('text').value=''; showLogin(''); }
  catch (e) { $('where').textContent = e.message; }
};
$('back').onclick = () => {
  if(document.body.dataset.page==='document')return closeDocument();
  if(document.body.dataset.page==='memory'&&history.state?.memoryFrom||history.state?.backTo)return history.back();
  return change(document.body.dataset.page!=='list'&&selectedProject?projectPath(selectedProject.id,selectedProject.machine):'/');
};
$('reload').onclick = $('host-retry').onclick = async () => {const generation=navigation;try{await loadData();if(generation!==navigation)return;if(document.body.dataset.page==='gallery')await loadGallery();else if(document.body.dataset.page==='memory')await route();}catch(e){if(generation===navigation)message(e);}};
document.addEventListener('visibilitychange', () => {
  armAnswer();controls();
  clearTimeout(hiddenUpdateTimer);hiddenUpdateTimer=null;hiddenSuspended=false;
  if(document.hidden){stopTimer();clearTimeout(updateWork);updateWork=null;hiddenUpdateTimer=setTimeout(()=>{hiddenSuspended=true;stopUpdates();},30000);return;}
  const connected=!!updateStream;
  if(updateEvictedUntil&&Date.now()>=updateEvictedUntil)updateEvictedUntil=0;
  startUpdates();if(connected)requestUpdates([]);
  if(computers.length){for(const owner of computers)refreshOwner(owner,dataLoading);if(currentMachine)refresh();}
  applyStreamFrame();
});
window.addEventListener('pagehide',stopUpdates);
window.addEventListener('pageshow',()=>{if(!authenticated)return;hiddenSuspended=false;if(updateEvictedUntil&&Date.now()>=updateEvictedUntil)updateEvictedUntil=0;startUpdates();if(!updateStream&&!updateFallback)updateFallback=setInterval(fallbackUpdates,15000);});
window.addEventListener('focus',()=>{if(updateEvictedUntil&&Date.now()>=updateEvictedUntil){updateEvictedUntil=0;startUpdates();}});

list().catch(e=>{if(e.message==='unauthorized')return;if(authenticated){show('list');message(e);}else showLogin(e);});

$('open-memory').onclick=()=>change((machine?'/m/'+encodeURIComponent(machine):'')+'/memory');
async function loadMemory(label,path) {
  memoryRead?.abort();const controller=new AbortController();memoryRead=controller;
  const deadline=setTimeout(()=>controller.abort(),15000);
  $('memory-title').textContent='Memory'+(label?' · '+label:'');$('memory-status').textContent='Loading…';
  $('memory-body').replaceChildren();$('memory-files').replaceChildren();$('memory-changes').replaceChildren();
  const base=(label?'/m/'+encodeURIComponent(label):'')+'/memory';
  const open=path=>change(base+'?p='+encodeURIComponent(path),{state:{memoryFrom:location.pathname+location.search}});
  try {
    const value=await api('/api/memory',{machine:label,path},undefined,controller.signal);
    if(memoryRead!==controller||document.body.dataset.page!=='memory')return;
    $('memory-status').textContent=value.path+(value.truncated?' · Some files omitted by size, count or depth limits':'');
    const fragment=DOMPurify.sanitize(value.html,CLEAN);
    for(const a of fragment.querySelectorAll('a[href]')) {
      try {const url=new URL(a.getAttribute('href'),location.href);if(!/^https?:$/.test(url.protocol)||!/^https?:\/\//i.test(a.getAttribute('href'))){a.removeAttribute('href');continue;}a.target='_blank';a.rel='noopener noreferrer';}catch{a.removeAttribute('href');}
    }
    const walker=document.createTreeWalker(fragment,NodeFilter.SHOW_TEXT),nodes=[];while(walker.nextNode())nodes.push(walker.currentNode);
    for(const node of nodes) {
      if(node.parentElement?.closest('a,code,pre'))continue;
      const pattern=/\[\[([^\]\n]+)\]\]/g,parts=[];let start=0,match;
      while((match=pattern.exec(node.textContent))) {
        const link=value.links.find(l=>l.name===match[1]);if(!link)continue;
        parts.push(document.createTextNode(node.textContent.slice(start,match.index)));
        const a=document.createElement('a');a.textContent=match[1];a.href=base+'?p='+encodeURIComponent(link.path);a.onclick=e=>{e.preventDefault();open(link.path);};parts.push(a);start=pattern.lastIndex;
      }
      if(parts.length){parts.push(document.createTextNode(node.textContent.slice(start)));node.replaceWith(...parts);}
    }
    scrollRegions(fragment);
    $('memory-body').replaceChildren(fragment);
    $('memory-files').replaceChildren(...value.files.map(file=>{const li=document.createElement('li');li.style.setProperty('--depth',Math.min(8,file.depth));li.append(button(file.path,()=>open(file.path)));return li;}));
    $('memory-recent').hidden=value.recent===null;
    $('memory-changes').replaceChildren(...(value.recent||[]).map(change=>{const li=document.createElement('li');li.textContent=[new Date(change.time).toLocaleString(),change.subject,change.files.join(', ')].join(' · ');return li;}));
  } catch(e){if(memoryRead===controller)$('memory-status').textContent=controller.signal.aborted?'Memory request timed out; try again.':e.message;}
  finally{clearTimeout(deadline);if(memoryRead===controller)memoryRead=null;}
}
