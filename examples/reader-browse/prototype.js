'use strict';
// Fixture navigation only. Production must reuse Reader/DocCell and PCTLReader state.
const $=id=>document.getElementById(id), app=$('app'), original=$('original');
const folders={
 '/':['Workspace/'],
 '/Workspace':['images/','notes/','pages/','summary.md'],
 '/Workspace/notes':['archive/','meeting-notes.md','reading-plan.md'],
 '/Workspace/notes/archive':['previous-plan.md'],
 '/Workspace/images':['field-study.svg'],
 '/Workspace/pages':['reading-room.html'],
};
const parent=p=>p.slice(0,p.lastIndexOf('/'))||'/', join=(p,n)=>(p==='/'?'':p)+'/'+n;
let directory='/Workspace/notes', selected='/Workspace/notes/reading-plan.md', saved=null;
const base='/Workspace/notes/reading-plan.md';
function button(label,action,cls=''){const b=document.createElement('button');b.textContent=label;b.className=cls;b.onclick=action;return b;}
function navigate(dir){directory=dir;app.classList.remove('previewing','expanded');draw();}
function listing(id,dir){
 const node=$(id);node.replaceChildren();const title=document.createElement('div');title.className='folder-title';title.textContent=dir.split('/').pop()||'Folders';node.append(title);
 for(const name of folders[dir]||[]){const isDir=name.endsWith('/'), path=join(dir,name.replace(/\/$/,''));
 const b=button('',()=>isDir?navigate(path):preview(path),(path===selected||path===directory?'selected':''));
 b.dataset.path=path;const icon=document.createElement('span');icon.className='icon';icon.textContent=isDir?'▱':name.endsWith('.md')?'≡':name.endsWith('.svg')?'▧':'◧';const label=document.createElement('span');label.className='name';label.textContent=name.replace(/\/$/,'');b.append(icon,label);node.append(b);}
}
function draw(){
 const crumbs=$('path');crumbs.replaceChildren(button('⌂',()=>navigate('/')));let part='';
 for(const name of directory.split('/').filter(Boolean)){part+='/'+name;const dest=part;const sep=document.createElement('span');sep.textContent='/';crumbs.append(sep,button(name,()=>navigate(dest)));}
 listing('parent',parent(directory));listing('current',directory);
 $('return').hidden=selected===base;$('filename').textContent=selected.split('/').pop();
 $('back').hidden=!app.classList.contains('browsing')||!app.classList.contains('previewing');
 $('read').hidden=!app.classList.contains('browsing');
 $('status').textContent=(selected===base?'Shown by workspace-main':'Preview · '+selected)+' · '+(selected.endsWith('.md')?'Markdown':selected.endsWith('.svg')?'Image':'HTML');
}
function snapshot(){const s=window.getSelection(),r=s.rangeCount?s.getRangeAt(0):null;return {top:$('viewport').scrollTop,range:r&&!r.collapsed?{start:r.startContainer,startOffset:r.startOffset,end:r.endContainer,endOffset:r.endOffset}:null};}
function browse(on){if(on&&selected===base&&!saved)saved=snapshot();app.classList.toggle('browsing',on);app.classList.remove('expanded');$('browse').setAttribute('aria-expanded',String(on));for(const id of ['parent','current','path'])$(id).hidden=!on;if(on)app.classList.remove('previewing');draw();}
function preview(path){
 if(selected===base&&path!==base&&!saved)saved=snapshot();
 if(path===base){restore();return;}
 selected=path;const article=document.createElement('article');article.className='paper';
 if(path.endsWith('.svg')) article.innerHTML='<p class="eyebrow">IMAGE · SVG SAMPLE</p><h1>Field study</h1><figure><img src="field-study.svg" alt="Three layered green hills under a pale sun"><figcaption>A small image preview, without leaving the folder.</figcaption></figure>';
 else if(path.endsWith('.html')) article.innerHTML='<p class="eyebrow">HTML · SAMPLE</p><h1>Reading room</h1><div class="html-sample"><small>THE READING ROOM</small><h2>Space to think.</h2><p>Different formats, the same place to browse and return.</p><hr><p>A clear path back to your reading plan.</p></div>';
 else article.innerHTML='<p class="eyebrow">MARKDOWN · SAMPLE PREVIEW</p><h1>'+path.split('/').pop().replace('.md','').replaceAll('-',' ')+'</h1><p class="lead">A nearby document, one click away.</p><p>The current folder stays visible beside this preview. Choose another file, move up through the path, or return to the reading plan.</p><h2>Notes from the session</h2><p>Leave enough room for the content. Keep the path visible. Make returning feel easy.</p>';
 $('viewport').replaceChildren(article);$('viewport').scrollTop=0;app.classList.add('previewing');draw();
}
function restore(){selected=base;$('viewport').replaceChildren(original);app.classList.add('previewing');draw();if(saved){$('viewport').scrollTop=saved.top;if(saved.range){const s=window.getSelection();s.removeAllRanges();const r=document.createRange();r.setStart(saved.range.start,saved.range.startOffset);r.setEnd(saved.range.end,saved.range.endOffset);s.addRange(r);}saved=null;}}
$('browse').onclick=()=>browse(!app.classList.contains('browsing'));
$('return').onclick=restore;$('back').onclick=()=>{app.classList.remove('previewing','expanded');draw();};
$('read').onclick=()=>{app.classList.toggle('expanded');$('read').textContent=app.classList.contains('expanded')?'Show folders':'Expand preview';};
$('theme').onclick=()=>{document.body.classList.toggle('dark');$('theme').textContent=document.body.classList.contains('dark')?'Light':'Dark';};
app.addEventListener('pointerdown',e=>{if(e.target.closest('button'))e.preventDefault();});
if(new URLSearchParams(location.search).get('entry')==='browse')browse(true);else draw();
