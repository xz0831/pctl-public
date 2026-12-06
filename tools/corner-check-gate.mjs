// Real app assets and a private listener; native home-screen launches post their measured geometry.
import fs from 'node:fs';
import path from 'node:path';
import http from 'node:http';
import crypto from 'node:crypto';
import {execFileSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import {parseArgs} from 'node:util';
import assert from 'node:assert/strict';
import {suiteCleanup} from '../tests/suite_harness.mjs';
const {values}=parseArgs({options:{bin:{type:'string'},tmux:{type:'string',default:'tmux'},report:{type:'string'},port:{type:'string',default:'0'},check:{type:'string'},revision:{type:'string'}}});

export function findings(m) {
 const errors=[];
 if(m.page!=='view'||m.composer.width<=0)errors.push('session composer must be visible');
 // Stone's composer is a square reading boundary. Rounded controls are checked in the rendered suite.
 if([m.topLeft,m.topRight,...m.bottomLeft,...m.bottomRight].some(n=>n!==0))errors.push('Stone composer radii must be zero');
 for(const id of ['send','attach']) {
  const button=m.buttons?.[id];
  if(!button||button.width<=0||button.height<=0){errors.push(`${id} must be visible for the clearance check`);continue;}
  if(button.x<0||button.right>m.width||button.y<0||button.bottom>m.height)errors.push(`${id} must stay inside the visible viewport`);
 }

 return errors;
}
if(values.check){
 const rows=JSON.parse(fs.readFileSync(values.check));
 const results=rows.map(m=>({...m,findings:findings(m)}));
 const pass=results.some(r=>r.standalone)&&results.every(r=>!r.findings.length);
 console.log(JSON.stringify({pass,results},null,2));
 process.exit(pass?0:1);
}
assert(values.bin&&values.report,'--bin and --report required (or --check metrics.json)');
const out=path.resolve(values.report);fs.mkdirSync(out,{recursive:true});
const root=fs.mkdtempSync(path.join(fs.realpathSync('/tmp'),'pctl-corners-')),state=path.join(root,'s');
const bin=path.resolve(values.bin),tmux=execFileSync('which',[values.tmux],{encoding:'utf8'}).trim(),cleanup=suiteCleanup(root,tmux);
const env={...process.env,HOME:path.join(root,'home'),XDG_CONFIG_HOME:path.join(root,'cfg'),PCTL_STANDALONE:'1'};
for(const dir of [env.HOME,env.XDG_CONFIG_HOME])fs.mkdirSync(dir,{recursive:true});
const cli=args=>JSON.parse(execFileSync(bin,['--state',state,'--tmux',tmux,...args],{env,encoding:'utf8'}));
const token=crypto.randomBytes(24).toString('hex'),tokenFile=path.join(root,'access');fs.writeFileSync(tokenFile,token,{mode:0o600});
const fake=path.join(root,'fixture');fs.writeFileSync(fake,'#!/bin/sh\nprintf "> "\nwhile IFS= read -r line; do printf "> "; done\n',{mode:0o700});
cli(['session','add','--name','fixture-main','--cwd',env.HOME,'--project','fixture','--',fake]);
let upstream,proxy;const samples=[];
const probe=`(()=>{let last='';function sample(){if(document.hidden)return;if(document.body.dataset.page==='list'){[...document.querySelectorAll('.open')].find(e=>e.querySelector('.name')?.textContent==='fixture-main')?.click();return;}const e=document.querySelector('#composer');if(document.body.dataset.page!=='view'||!e)return;const r=e.getBoundingClientRect(),s=getComputedStyle(e);const radius=v=>{const a=v.split(' ').map(parseFloat);return a.length===1?[a[0],a[0]]:a;};const inset=document.createElement('div');inset.style.cssText='position:fixed;padding:env(safe-area-inset-top) env(safe-area-inset-right) env(safe-area-inset-bottom) env(safe-area-inset-left)';document.body.append(inset);const p=getComputedStyle(inset);const box=id=>{const r=document.getElementById(id).getBoundingClientRect();return {x:r.x,y:r.y,right:r.right,bottom:r.bottom,width:r.width,height:r.height};};const m={capturedAt:Date.now(),buttons:{send:box('send'),attach:box('attach')},borderWidth:parseFloat(s.borderBottomWidth),page:document.body.dataset.page,width:innerWidth,height:innerHeight,dpr:devicePixelRatio,standalone:matchMedia('(display-mode: standalone)').matches||navigator.standalone===true,keyboard:document.body.classList.contains('keyboard-open'),safeArea:[p.paddingTop,p.paddingRight,p.paddingBottom,p.paddingLeft].map(parseFloat),composer:{x:r.x,y:r.y,width:r.width,height:r.height,right:r.right,bottom:r.bottom},topLeft:parseFloat(s.borderTopLeftRadius),topRight:parseFloat(s.borderTopRightRadius),bottomLeft:radius(s.borderBottomLeftRadius),bottomRight:radius(s.borderBottomRightRadius),cornerShape:CSS.supports('corner-shape','squircle'),userAgent:navigator.userAgent};inset.remove();const key=JSON.stringify(m);if(key!==last){last=key;fetch('/corner-report',{method:'POST',headers:{'Content-Type':'application/json'},body:key});}}setInterval(sample,500);addEventListener('pageshow',sample);})();`;
async function finish(){if(proxy){proxy.closeAllConnections();await new Promise(r=>proxy.close(r));}await cleanup.finish();process.exit(0);}
process.on('SIGINT',()=>finish());process.on('SIGTERM',()=>finish());
try {
 const stdout=[];const child=cleanup.spawn(bin,['--state',state,'--tmux',tmux,'web','--listen','127.0.0.1:0','--token-file',tokenFile],{env,stdio:['ignore','pipe',fs.openSync(path.join(out,'server.log'),'w')]});child.stdout.on('data',b=>stdout.push(b.toString()));
 const end=Date.now()+15000;while(!upstream&&Date.now()<end){try{upstream='http://'+JSON.parse(stdout.join('').trim()).listening;if(upstream.endsWith('undefined'))upstream=null;}catch{}if(!upstream)await new Promise(r=>setTimeout(r,50));}assert(upstream,'private web listener ready');
 const assets=path.resolve(fileURLToPath(new URL('../src/web/',import.meta.url)));
 const servedHashes={};
 const asset=name=>values.revision?execFileSync('git',['show',values.revision+':src/web/'+name]):fs.readFileSync(path.join(assets,name));
 const saveHash=(name,data)=>{servedHashes[name]=crypto.createHash('sha256').update(data).digest('hex');fs.writeFileSync(path.join(out,'asset-hashes.json'),JSON.stringify(servedHashes,null,2));};
 proxy=http.createServer(async(req,res)=>{
  if(req.url==='/corner-probe.js'){res.writeHead(200,{'Content-Type':'text/javascript'});res.end(probe);return;}
  if(req.url==='/corner-report'){
   let body='';for await(const chunk of req)body+=chunk;
   const m=JSON.parse(body);samples.push(m);fs.writeFileSync(path.join(out,'metrics.json'),JSON.stringify(samples,null,2));
   res.writeHead(200,{'Content-Type':'application/json'});res.end(JSON.stringify({findings:findings(m)}));return;
  }
  if(req.url==='/corner-metrics'){res.writeHead(200,{'Content-Type':'application/json'});res.end(JSON.stringify(samples));return;}
  const name=req.url?.split('?')[0].slice(1);
  if(['mobile.css','app.css','app.js','index.html','manifest.webmanifest'].includes(name)){
   const data=asset(name);saveHash(name,data);
   res.writeHead(200,{'Content-Type':name.endsWith('.css')?'text/css':name.endsWith('.js')?'text/javascript':'application/manifest+json','Cache-Control':'no-store'});res.end(data);return;
  }
  if(req.url==='/'||/^\/s\/[^/]+(?:\?.*)?$/.test(req.url)){const data=asset('index.html');saveHash('index.html',data);res.writeHead(200,{'Content-Type':'text/html','Cache-Control':'no-store'});res.end(data.toString().replace('</body>','<script src="/corner-probe.js"></script></body>'));return;}
  const headers={...req.headers,host:new URL(upstream).host,authorization:'Bearer '+token};if(headers.origin)headers.origin=upstream;
  const request=http.request(upstream+req.url,{method:req.method,headers},reply=>{
   if(reply.headers['content-type']?.includes('text/html')){
    let html='';reply.on('data',b=>html+=b);reply.on('end',()=>{delete reply.headers['content-length'];res.writeHead(reply.statusCode,reply.headers);res.end(html.replace('</body>','<script src="/corner-probe.js"></script></body>'));});
   }else{res.writeHead(reply.statusCode,reply.headers);reply.pipe(res);}
  });request.on('error',e=>{if(res.headersSent){res.destroy();return;}res.writeHead(502);res.end(String(e));});req.pipe(request);res.on('close',()=>request.destroy());
 });
 await new Promise(r=>proxy.listen(Number(values.port),'127.0.0.1',r));
 const origin='http://127.0.0.1:'+proxy.address().port;
 fs.writeFileSync(path.join(out,'fixture.json'),JSON.stringify({root,origin,upstream,bin,version:execFileSync(bin,['--version'],{encoding:'utf8'}).trim(),revision:values.revision||'working-tree',source:execFileSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).trim()},null,2));
 console.log(JSON.stringify({origin,url:origin+'/s/fixture-main',report:out}));
} catch(e){console.error(e);await cleanup.finish();process.exitCode=1;}
