'use strict';
const form=document.getElementById('login');
form.hidden=true;
async function login(body, token, checking=false) {
  try {
    const reply = await fetch('/api/login', {method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json','X-PCTL':'1',...(token ? {Authorization:'Bearer '+token} : {})},body:JSON.stringify(body)});
    let value;
    try { value = await reply.json(); }
    catch { throw new Error('PCTL returned an unreadable response (HTTP '+reply.status+'). Check the server address and try again.'); }
    if (checking && reply.status===401) {
      document.getElementById('status').textContent=''; form.hidden=false; return;
    }
    if (!reply.ok) throw Object.assign(new Error(value.error || 'Login refused'),{code:value.error_code,openUrl:value.open_url});
    // Only a page of this listener: anything else lands on its home page.
    const landing = new URL(value.landing || value.documents || '/', location.href);
    if (body.code || location.pathname === '/login') location.assign(landing.origin === location.origin ? landing.pathname : '/');
    else location.reload();
  } catch (error) {
    const status=document.getElementById('status');status.textContent=error.message;form.hidden=false;
    if(error.code==='origin_refused'&&typeof error.openUrl==='string') {
      try {
        const url=new URL(error.openUrl),link=document.createElement('a');
        if(!['http:','https:'].includes(url.protocol)||url.username||url.password)return;
        link.href=url.href;link.textContent='Open '+url.host;status.append(link);
      }catch {}
    }
  }
}
const code = new URLSearchParams(location.hash.slice(1)).get('c');
const asked = new URLSearchParams(location.search).get('n');
const next = asked && /^\/(?![\/\\])[^\\]*$/.test(asked) ? asked : null;
if (location.hash) history.replaceState(null,'',location.pathname+location.search);
form.onsubmit = event => {
  event.preventDefault(); const input=document.getElementById('token');
  const token=input.value.trim(); input.value=''; login(next ? {next} : {},token);
};
if (code) login(next ? {code, next} : {code});
else login({},undefined,true);
