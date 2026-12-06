import fs from 'node:fs';
import path from 'node:path';
import {spawn} from 'node:child_process';
import {pathToFileURL} from 'node:url';
const root=path.resolve(process.argv[2]||'test-results/reader-browse/native');fs.mkdirSync(root,{recursive:true});
const scratch=fs.mkdtempSync(path.join(root,'chrome-'));const profile=path.join(scratch,'profile'), home=path.join(scratch,'home');fs.mkdirSync(home);
const chrome=spawn('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',['--headless=new','--disable-gpu','--no-first-run','--no-default-browser-check','--use-mock-keychain','--password-store=basic','--disable-background-networking','--disable-component-update','--remote-debugging-port=0','--user-data-dir='+profile,'about:blank'],{env:{...process.env,HOME:home,XDG_CONFIG_HOME:home,XDG_CACHE_HOME:home},detached:true,stdio:['ignore','ignore',fs.openSync(path.join(scratch,'chrome.log'),'w')]});
const pause=ms=>new Promise(r=>setTimeout(r,ms));
async function until(fn){for(let i=0;i<150;i++){try{if(await fn())return;}catch{}await pause(100);}throw Error('timeout');}
let socket;
try{
 await until(()=>fs.existsSync(path.join(profile,'DevToolsActivePort')));
 const port=fs.readFileSync(path.join(profile,'DevToolsActivePort'),'utf8').split('\n')[0];
 const targets=await(await fetch(`http://127.0.0.1:${port}/json`)).json();socket=new WebSocket(targets.find(t=>t.type==='page').webSocketDebuggerUrl);await new Promise(r=>socket.addEventListener('open',r,{once:true}));
 let id=0;const pending=new Map();socket.addEventListener('message',e=>{const m=JSON.parse(e.data);const p=pending.get(m.id);if(p){pending.delete(m.id);m.error?p.reject(Error(m.error.message)):p.resolve(m.result);}});
 const send=(method,params={})=>new Promise((resolve,reject)=>{const n=++id;pending.set(n,{resolve,reject});socket.send(JSON.stringify({id:n,method,params}));});
 const evaluate=async expression=>{const r=await send('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description);return r.result.value;};
 async function viewport(w,h){await send('Emulation.setDeviceMetricsOverride',{width:w,height:h,deviceScaleFactor:1,mobile:false});await send('Emulation.setTouchEmulationEnabled',{enabled:w<1280,maxTouchPoints:1});}
 async function navigate(file){await send('Page.navigate',{url:pathToFileURL(path.resolve(file.split('?')[0])).href+(file.includes('?')?'?'+file.split('?')[1]:'')});await pause(250);await evaluate('document.fonts.ready');}
 async function capture(file){await pause(70);const r=await send('Page.captureScreenshot',{format:'png'});fs.writeFileSync(file,Buffer.from(r.data,'base64'));}
 await send('Page.enable');
 const files=fs.readdirSync(root).filter(name=>/^\d+x\d+-.*\.svg$/.test(name));
 for(const name of files){const [width,height]=name.split('-')[0].split('x').map(Number);await viewport(width*10,height*22);await navigate(path.join(root,name));await capture(path.join(root,name.replace('.svg','.png')));}
 fs.writeFileSync(path.join(root,'raster.json'),JSON.stringify({source:'actual mdv rows -> production ANSI parser -> ratatui TestBackend cells -> SVG -> headless PNG',pngs:files.length},null,2));
 console.log(JSON.stringify({pngs:files.length}));
}finally{
 if(socket)socket.close();try{process.kill(-chrome.pid,'SIGKILL');}catch{}
 await new Promise(r=>chrome.exitCode!==null?r():chrome.once('exit',r));
 fs.writeFileSync(path.join(root,'cleanup.json'),JSON.stringify({pid:chrome.pid,exited:true,profile:scratch},null,2));
}
