// Package the existing fixture UI for the sealed artifact's inline-only CSP.
import fs from 'node:fs';
import assert from 'node:assert/strict';
const dir=new URL('./',import.meta.url), read=name=>fs.readFileSync(new URL(name,dir),'utf8');
const image='data:image/svg+xml;base64,'+Buffer.from(read('field-study.svg')).toString('base64');
let html=read('index.html').replace('<link rel="stylesheet" href="prototype.css">','<style>'+read('prototype.css')+'</style>')
 .replace('<span class="proposal-title">Reader browsing review</span>','<span>Reader browsing review</span>')
 .replace('<script src="prototype.js"></script>','<script>'+read('prototype.js').replace('src="field-study.svg"','src="'+image+'"').replaceAll('</script','<\\/script')+'</script>');
assert(!/<script[^>]+src=|<link\b|<iframe\b|<object\b/i.test(html),'sealed delivery must contain no external code or nested frame');
assert(html.includes('data:image/svg+xml;base64,')&&html.includes('class="html-sample"'));
fs.writeFileSync(new URL('delivery.html',dir),html);console.log(JSON.stringify({file:'delivery.html',bytes:Buffer.byteLength(html)}));
