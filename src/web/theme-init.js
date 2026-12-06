'use strict';
// Blocking in the head so stored appearance also controls the first paint and sign-in pages.
(() => {
  const key='pctl.theme.v1',media=matchMedia('(prefers-color-scheme: dark)');
  let mode='auto';
  const read=()=>{try{return localStorage.getItem(key);}catch{return 'auto';}};
  function apply(value=read()) {
    mode=['light','dark','auto'].includes(value)?value:'auto';
    try{localStorage.setItem(key,mode);}catch{}
    document.documentElement.dataset.theme=mode==='auto'?'':mode;
    const effective=mode==='auto'?(media.matches?'dark':'light'):mode;
    const meta=document.querySelector('meta[name="theme-color"]');
    if(meta)meta.content=effective==='dark'?'#2F3033':'#EFF0F1';
    const manifest=document.querySelector('link[rel="manifest"]');
    if(manifest)manifest.href='/manifest.webmanifest?appearance='+effective;
    return mode;
  }
  window.PCTLAppearance={apply,current:()=>mode};
  media.addEventListener('change',()=>{if(mode==='auto')apply('auto');});
  apply();
})();
