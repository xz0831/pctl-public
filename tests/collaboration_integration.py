#!/usr/bin/env python3
"""Isolated real-tmux status reporting and skill installation regression."""
from suite_harness import stop_tmux, mkdtemp, wait_for
import argparse, concurrent.futures, json, os, pathlib, subprocess, tempfile, time, uuid
import suite_harness
os.environ['PCTL_STANDALONE'] = '1'  # Only disposable test servers start themselves.
p=argparse.ArgumentParser();p.add_argument('--bin',required=True);p.add_argument('--tmux',required=True);p.add_argument('--report',default='test-results/v03-collaboration-integration.json');args=p.parse_args()
B=str(pathlib.Path(args.bin).resolve());T=str(pathlib.Path(args.tmux).resolve());root=pathlib.Path(mkdtemp(prefix='pctl-msg-',dir=os.path.realpath('/tmp'), tmux=T));state=root/'s';results=[]
def cli(*a,ok=True):
 q=subprocess.run([B,'--state',str(state),'--tmux',T,*map(str,a)],text=True,capture_output=True,timeout=20)
 if ok: assert q.returncode==0,(a,q.stderr,q.stdout)
 else: assert q.returncode!=0,(a,q.stdout)
 return json.loads(q.stdout if ok else q.stderr)
def tm(*a):
 return subprocess.run([T,'-S',str(state/'tmux.sock'),*map(str,a)],text=True,capture_output=True,timeout=10).stdout
def case(name,fn):
 started=time.monotonic();fn();results.append({'test':name,'passed':True,'seconds':round(time.monotonic()-started,4)});print('PASS',name,flush=True)
def create(project,name):
 a=cli('agent','add','--project',project['id'],'--name',name,'--cwd',root,'--','/bin/sleep','300')
 return a,cli('agent','start','--agent',a['id'])
try:
 pr=cli('project','add','--name','reports','--root',root)
 b=create(pr,'reporter')
 def status():
  report=cli('agent','report','--agent',b[0]['id'],'--expected-run',b[1]['id'],'--status','completed','--summary','Synthetic claim, still requires verification','--ttl-seconds','5')  # 5 s: a busy machine can take over 1 s between report and inspect
  v=cli('agent','inspect','--agent',b[0]['id']);assert v['task']=='unknown';assert v['report']['fresh'];assert v['report']['report']['status']=='completed'
  wait_for(lambda: not cli('agent','inspect','--agent',b[0]['id'])['report']['fresh'], 10, 'collaboration report TTL to expire');v=cli('agent','inspect','--agent',b[0]['id']);assert not v['report']['fresh'];assert v['task']=='unknown'
 case('self-reported completed never changes observed task and expires',status)
 def skill():
  result=cli('skill','install','--project',pr['id']);assert pathlib.Path(result['skill_path']).read_text().startswith('---\nname: pctl\n');assert result['skill_path'].endswith('.opencode/skills/pctl-prototype/SKILL.md')
  cli('skill','install','--project',pr['id']);assert pathlib.Path(result['runtime_path']).is_file()
  d=pathlib.Path(result['skill_path']).parent;assert not (d/'CLI.md').exists(),'the whole reference (165 KB) is not copied unless asked';assert len(pathlib.Path(result['skill_path']).read_bytes())<=2048,'the skill core stays small'
  cli('skill','install','--project',pr['id'],'--reference');assert (d/'CLI.md').stat().st_size>100000,'--reference copies CLI.md'
 case('project-only native skill install is explicit and idempotent',skill)
 def restart():
  new=cli('agent','restart','--agent',b[0]['id'],'--expected-run',b[1]['id'])
  assert new['id'] != b[1]['id']
  assert cli('agent','inspect','--agent',b[0]['id'])['report'] is None
 case('restart does not inherit prior run status',restart)
 report={'passed':True,'tests':results,'binary':B,'scope':'isolated real tmux and generic sleep fixtures; no model claims; terminal scraping only asserts absence of delivery','temporary_root':str(root)}
 pathlib.Path(args.report).parent.mkdir(parents=True,exist_ok=True);pathlib.Path(args.report).write_text(json.dumps(report,indent=2)+'\n')
finally:
 stop_tmux(T, str(state/'tmux.sock'), capture_output=True)
