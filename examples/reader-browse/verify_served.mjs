import fs from 'node:fs';
import path from 'node:path';
import {execFileSync} from 'node:child_process';
import crypto from 'node:crypto';
import os from 'node:os';
import {suiteCleanup} from '../../tests/suite_harness.mjs';
import {pathToFileURL} from 'node:url';
import assert from 'node:assert/strict';
const root=path.resolve('test-results/reader-browse/served'),out=root;fs.mkdirSync(root,{recursive:true});
const fixture=fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()),'pctl-browse-delivery-'));
const bin=path.resolve(process.argv[2]),tmux=path.resolve(process.argv[3]);
const cleanup=suiteCleanup(fixture,tmux);
const scratch=fixture,profile=path.join(fixture,'chrome'),home=path.join(fixture,'home'),project=path.join(home,'project'),state=path.join(fixture,'s');fs.mkdirSync(project,{recursive:true});
const env=Object.fromEntries(Object.entries(process.env).filter(([k])=>!/^(PCTL_|TMUX|MDV_|XDG_|CODEX_|CLAUDE_|OPENCODE_)/.test(k)));
Object.assign(env,{HOME:home,XDG_CONFIG_HOME:path.join(fixture,'cfg'),XDG_CACHE_HOME:path.join(fixture,'cache'),XDG_DATA_HOME:path.join(fixture,'data'),XDG_STATE_HOME:path.join(fixture,'state'),PCTL_STANDALONE:'1',TESTING_PCTL:'1'});
for(const key of ['XDG_CONFIG_HOME','XDG_CACHE_HOME','XDG_DATA_HOME','XDG_STATE_HOME'])fs.mkdirSync(env[key],{recursive:true});
const cli=(...args)=>{const text=execFileSync(bin,['--state',state,'--tmux',tmux,...args],{env,encoding:'utf8',timeout:30000});try{return JSON.parse(text);}catch{return text;}};
let chrome,server,pageURL,info,cookie;
const pause=ms=>new Promise(r=>setTimeout(r,ms));
async function until(fn){for(let i=0;i<150;i++){try{if(await fn())return;}catch{}await pause(100);}throw Error('timeout');}
let socket;const checks=[];
function check(value,label){checks.push({label,pass:!!value});assert(value,label);}
try{
 fs.writeFileSync(path.join(fixture,'plain'),'#!/bin/sh\nprintf "> "\nwhile IFS= read -r line; do :; done\n',{mode:0o700});
 cli('session','add','--name','fixture-main','--cwd',project,'--project','fixture','--',path.join(fixture,'plain'));
 const tokenFile=path.join(fixture,'access');fs.writeFileSync(tokenFile,crypto.randomBytes(24).toString('hex'),{mode:0o600});
 const stdout=[];server=cleanup.spawn(bin,['--state',state,'--tmux',tmux,'web','--listen','127.0.0.1:0','--token-file',tokenFile,'--docs-listen','127.0.0.1:0'],{env,stdio:['ignore','pipe',fs.openSync(path.join(root,'server.log'),'w')]});server.stdout.on('data',b=>stdout.push(b.toString()));
 await until(()=>{try{info=Object.assign({},...stdout.join('').trim().split('\n').map(JSON.parse));return !!info.docs_listening;}catch{return false;}});
 const login=await fetch('http://'+info.listening+'/api/login',{method:'POST',headers:{Authorization:'Bearer '+fs.readFileSync(tokenFile,'utf8'),'Content-Type':'application/json'},body:'{}'});assert.equal(login.status,200);cookie=login.headers.get('set-cookie').split(';')[0];
 const artifact=path.join(project,'delivery.html');fs.copyFileSync('examples/reader-browse/delivery.html',artifact);const shown=cli('show',artifact,'--project','fixture');
 pageURL='http://'+info.docs_listening+'/d/'+shown.id+'/api/page?p='+encodeURIComponent(artifact);
 const response=await fetch(pageURL,{headers:{Cookie:cookie}}),csp=response.headers.get('content-security-policy')||'';const body=await response.text();
 check(response.status===200,'actual artifact route serves delivery');
 check(csp.includes("script-src 'unsafe-inline'")&&csp.includes("frame-src 'none'")&&csp.includes("connect-src 'none'")&&!csp.includes('allow-same-origin'),'actual sealed CSP retained');
 check(!/<script[^>]+src=|<link\b|<iframe\b/i.test(body),'served artifact has inline assets and no nested frames');
 fs.writeFileSync(path.join(root,'response.json'),JSON.stringify({url:pageURL,status:response.status,csp,kind:response.headers.get('x-mdv-kind'),bytes:Buffer.byteLength(body),artifactSha256:crypto.createHash('sha256').update(fs.readFileSync(artifact)).digest('hex'),binary:bin,binaryVersion:execFileSync(bin,['--version'],{env,encoding:'utf8'}).trim(),binarySha256:crypto.createHash('sha256').update(fs.readFileSync(bin)).digest('hex')},null,2));
 chrome=cleanup.spawn('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',['--headless=new','--disable-gpu','--no-first-run','--no-default-browser-check','--use-mock-keychain','--password-store=basic','--disable-background-networking','--disable-component-update','--remote-debugging-port=0','--user-data-dir='+profile,'about:blank'],{env,stdio:['ignore','ignore',fs.openSync(path.join(root,'chrome.log'),'w')]});
 await until(()=>fs.existsSync(path.join(profile,'DevToolsActivePort')));
 const port=fs.readFileSync(path.join(profile,'DevToolsActivePort'),'utf8').split('\n')[0];
 const targets=await(await fetch(`http://127.0.0.1:${port}/json`)).json();socket=new WebSocket(targets.find(t=>t.type==='page').webSocketDebuggerUrl);await new Promise(r=>socket.addEventListener('open',r,{once:true}));
 let id=0;const pending=new Map();socket.addEventListener('message',e=>{const m=JSON.parse(e.data);const p=pending.get(m.id);if(p){pending.delete(m.id);m.error?p.reject(Error(m.error.message)):p.resolve(m.result);}});
 const events=[];socket.addEventListener('message',e=>{const m=JSON.parse(e.data);if(!m.id)events.push(m);});
 const send=(method,params={})=>new Promise((resolve,reject)=>{const n=++id;pending.set(n,{resolve,reject});socket.send(JSON.stringify({id:n,method,params}));});
 const evaluate=async expression=>{const r=await send('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description);return r.result.value;};
 async function click(selector){const r=await evaluate(`(()=>{const r=document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2}})()`);await send('Input.dispatchMouseEvent',{type:'mousePressed',button:'left',clickCount:1,...r});await send('Input.dispatchMouseEvent',{type:'mouseReleased',button:'left',clickCount:1,...r});await pause(50);}
 async function viewport(w,h){await send('Emulation.setDeviceMetricsOverride',{width:w,height:h,deviceScaleFactor:1,mobile:false});await send('Emulation.setTouchEmulationEnabled',{enabled:w<1280,maxTouchPoints:1});}
 async function navigate(file){await send('Page.navigate',{url:pageURL+(file.includes('?')?'&entry=browse':'')});await until(()=>evaluate("!!document.querySelector('#app')&&document.querySelector('#browse').onclick!==null"));await evaluate('document.fonts.ready');}
 async function capture(file){await pause(70);const r=await send('Page.captureScreenshot',{format:'png'});fs.writeFileSync(file,Buffer.from(r.data,'base64'));}
 await send('Page.enable');await send('Network.enable');await send('Log.enable');
 const eq=cookie.indexOf('=');await send('Network.setCookie',{name:cookie.slice(0,eq),value:cookie.slice(eq+1),url:'http://'+info.docs_listening});
 for(const [w,h] of [[1440,900],[1024,1366],[393,852]]) for(const dark of [false,true]){
  const tag=`${w}-${dark?'dark':'light'}`;await viewport(w,h);await navigate('examples/reader-browse/index.html');
  if(dark)await click('#theme');
  check(await evaluate(`!document.querySelector('#app').classList.contains('browsing')`),tag+' content-only entry');
  await capture(path.join(out,tag+'-entry.png'));
  await evaluate(`document.querySelector('#draft').value='Keep this question';document.querySelector('#viewport').scrollTop=220;(()=>{const r=document.createRange();r.selectNodeContents(document.querySelector('#original blockquote'));getSelection().removeAllRanges();getSelection().addRange(r);})()`);
  const before=await evaluate(`({top:document.querySelector('#viewport').scrollTop,selection:getSelection().toString()})`);
  await click('#browse');
  check(await evaluate(`document.querySelector('#browse').getAttribute('aria-expanded')==='true'`),tag+' Browse immediate');
  await capture(path.join(out,tag+'-browse.png'));
  await click('#current [data-path="/Workspace/notes/meeting-notes.md"]');
  check(await evaluate(`document.querySelector('#filename').textContent==='meeting-notes.md'`),tag+' file click previews Markdown');
  await capture(path.join(out,tag+'-markdown.png'));
  await click('#return');
  check(await evaluate(`document.querySelector('#draft').value==='Keep this question'`),tag+' Return draft');
  const after=await evaluate(`({top:document.querySelector('#viewport').scrollTop,selection:getSelection().toString()})`);
  check(before.top===after.top&&before.selection===after.selection,tag+' Return scroll and selection');
  await capture(path.join(out,tag+'-return.png'));
  await click('#browse');await click('#browse');
  await click('#path button:nth-child(3)');
  check(await evaluate(`document.querySelector('#current [data-path="/Workspace/images"]')!==null`),tag+' clickable path navigates parent');
  await click('#current [data-path="/Workspace/images"]');
  await click('#current [data-path="/Workspace/images/field-study.svg"]');
  check(await evaluate(`!!document.querySelector('#viewport img')&&document.querySelector('#viewport img').complete&&document.querySelector('#viewport img').naturalWidth>0&&document.querySelector('#viewport img').src.startsWith('data:')`),tag+' folder and image preview');
  await capture(path.join(out,tag+'-image.png'));
  await click('#browse');await click('#browse');await click('#path button:nth-child(3)');await click('#current [data-path="/Workspace/pages"]');await click('#current [data-path="/Workspace/pages/reading-room.html"]');
  check(await evaluate(`!!document.querySelector('#viewport .html-sample')&&!document.querySelector('iframe')`),tag+' static HTML sample preview');
  await capture(path.join(out,tag+'-html.png'));
  check(await evaluate(`document.documentElement.scrollWidth<=innerWidth`),tag+' no horizontal page scrolling');
  await viewport(w===393?1024:393,w===393?1366:852);
  check(await evaluate(`document.querySelector('#filename').textContent==='reading-room.html'&&document.documentElement.scrollWidth<=innerWidth`),tag+' resize keeps preview and width');
  await click('#return');check(await evaluate(`document.querySelector('#draft').value==='Keep this question'`),tag+' Return after resize');
 }
 await viewport(1024,1366);await navigate('examples/reader-browse/index.html?entry=browse');check(await evaluate(`document.querySelector('#app').classList.contains('browsing')`),'explicit Documents/Browse entry opens navigation');
 const violations=events.filter(e=>e.method==='Log.entryAdded'&&e.params.entry.source==='security');check(violations.length===0,'no CSP violations during served interactions');
 const external=events.filter(e=>e.method==='Network.requestWillBeSent').map(e=>e.params.request.url).filter(u=>!u.startsWith(pageURL)&&!u.startsWith('data:')&&!u.endsWith('/favicon.ico'));check(external.length===0,'no external asset requests');
 fs.writeFileSync(path.join(root,'browser-events.json'),JSON.stringify({violations,external},null,2));
 fs.writeFileSync(path.join(root,'checks.json'),JSON.stringify({checks,passed:checks.length},null,2));
 console.log(JSON.stringify({passed:checks.length,screenshots:fs.readdirSync(out).filter(name=>name.endsWith('.png')).length}));
}finally{
 fs.writeFileSync(path.join(root,'checks.json'),JSON.stringify({checks,passed:checks.filter(c=>c.pass).length},null,2));
 if(socket)socket.close();await cleanup.finish();
 fs.writeFileSync(path.join(root,'cleanup.json'),JSON.stringify({fixture,privateState:state,privateHome:home,finished:true},null,2));
}
