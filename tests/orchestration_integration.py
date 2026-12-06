#!/usr/bin/env python3
"""Two-project synthetic team acceptance against an isolated, private tmux server.
No real models, account access, arbitrary message execution, or preexisting servers.
doors: child-stop cli
"""
from suite_harness import stop_tmux, mkdtemp, wait_for
import argparse, concurrent.futures, hashlib, json, os, pathlib, subprocess, tempfile, time
import suite_harness
os.environ['PCTL_STANDALONE'] = '1'  # Only disposable test servers start themselves.
p=argparse.ArgumentParser();p.add_argument('--bin',required=True);p.add_argument('--tmux',required=True);p.add_argument('--report',default='test-results/v06-orchestration.json');args=p.parse_args()
B=str(pathlib.Path(args.bin).resolve());T=str(pathlib.Path(args.tmux).resolve());root=pathlib.Path(mkdtemp(prefix='pctl-team-',dir=os.path.realpath('/tmp'), tmux=T));state=root/'s';results=[]
baseenv={k:v for k,v in os.environ.items() if not k.startswith('PCTL_') or k == 'PCTL_STANDALONE'}
def pid_cwd(pid):
 if os.path.exists(f'/proc/{pid}/cwd'): return pathlib.Path(os.readlink(f'/proc/{pid}/cwd')).resolve()  # Linux: no lsof needed
 out=subprocess.run(['lsof','-a','-d','cwd','-Fn','-p',str(pid)],text=True,capture_output=True).stdout
 return pathlib.Path(next((l[1:] for l in out.splitlines() if l.startswith('n')),'/nonexistent')).resolve()
def cli(*a,env=None,ok=True):
 argv = [B,'--state',str(state),'--tmux',T,*map(str,a)]
 call_env = env or baseenv
 q=suite_harness.run_in_session(argv, call_env, timeout=25) or subprocess.run(argv, text=True, capture_output=True, timeout=25, env=call_env)
 if ok: assert q.returncode==0,(a,q.stderr,q.stdout)
 else: assert q.returncode!=0,(a,q.stdout)
 try:return json.loads(q.stdout if ok else q.stderr)
 except json.JSONDecodeError:return {'error':q.stderr,'returncode':q.returncode}
def tm(*a):
 q=subprocess.run([T,'-S',str(state/'tmux.sock'),*map(str,a)],text=True,capture_output=True,timeout=10);assert q.returncode==0,(a,q.stderr);return q.stdout.strip()
def case(name,fn):
 start=time.monotonic();fn();results.append({'test':name,'passed':True,'seconds':round(time.monotonic()-start,4)});print('PASS',name,flush=True)
def context(a,r):
 return {**baseenv,'PCTL_BIN':B,'PCTL_STATE':str(state),'PCTL_TMUX':T,'PCTL_PROJECT_ID':a['project_id'],'PCTL_AGENT_ID':a['id'],'PCTL_RUN_ID':r['id']}
def reg(project,name,worker=True,cwd=None,caller=False):
 cwd=cwd or pathlib.Path(project['root'])/name;pathlib.Path(cwd).mkdir(exist_ok=True)
 command=[B,'worker','--label',name] if worker else ['/bin/sleep','600']
 native=worker and not caller
 if not native:command=suite_harness.session_fixture(*command)
 a=cli('agent','add','--project',project['id'],'--name',name,'--cwd',cwd,'--adapter','synthetic' if native else 'generic','--',*command)
 return a
def grant(a,r,targets,allow=None,live=2,budget=8,ttl=3600,replace=None):
 flags=[]
 for target in targets: flags+=['--target',target['id']]
 for cap in allow or ['launch','focus','pair','unpair','zoom','stage','interrupt','stop','restart']:flags+=['--allow',cap]
 if replace: flags+=['--replace-grant',replace]
 return cli('team','grant','--controller',a['id'],'--controller-run',r['id'],'--max-live',live,'--max-launches',budget,'--ttl-seconds',ttl,*flags)['grant']
def team(env,*a,ok=True):return cli('team',*a,env=env,ok=ok)
def launch(env,profile,key):return team(env,'launch',profile,'--key',key)['result']
def livewin(ch):return tm('display-message','-p','-t',ch['binding']['pane'],'#{window_id}')
def inspect(a):return cli('agent','inspect','--agent',a['id'])
try:
 projects=[]
 for name in ['alpha','beta']:
  d=root/name;d.mkdir();projects.append(cli('project','add','--name',name,'--root',d))
 pa,pb=projects
 aa=reg(pa,'main',False);ab=reg(pb,'main',False);ra=cli('agent','start','--agent',aa['id']);rb=cli('agent','start','--agent',ab['id']);ea=context(aa,ra);eb=context(ab,rb)
 wa=reg(pa,'worker',caller=True);qa=reg(pa,'reviewer');sa=reg(pa,'spare');wb=reg(pb,'worker')
 def default_denied():
  assert 'no operator grant' in team(ea,'launch','worker','--key','no-grant',ok=False)['error']
  assert not inspect(wa)['run']; assert 'policy' in team(ea,'policy')
 case('launch needs an explicit grant; a session can inspect grants',default_denied)
 def invalid_grants():
  common=['team','grant','--controller',aa['id'],'--controller-run',ra['id'],'--allow','launch']
  assert 'itself' in cli(*common,'--target',aa['id'],ok=False)['error']
  outside=reg(pa,'outside',False,cwd=root/'outside')
  assert 'outside registered project' in cli(*common,'--target',outside['id'],ok=False)['error']
 case('grant rejects self-child and outside-root workdir',invalid_grants)
 ga=grant(aa,ra,[wa,qa,sa]);gb=grant(ab,rb,[wb],live=1,budget=2)
 def profiles():
  v=team(ea,'profiles');assert {a['profile'] for a in v['profiles']}=={'worker','reviewer','spare'};assert v['limits']['attempts']==0
  assert all(str(pathlib.Path(a['cwd'])).startswith(pa['root']+'/') for a in v['profiles'])
 case('profile discovery returns only granted exact same-project workdirs',profiles)
 ca=launch(ea,'worker','worker-1');cb=launch(eb,'worker','worker-1')
 def two_projects():
  assert ca['binding']['project_id']==pa['id'];assert cb['binding']['project_id']==pb['id'];assert ca['binding']['id']!=cb['binding']['id']
  for c,a in [(ca,wa),(cb,wb)]:
   for _ in range(100):
    if pid_cwd(c['binding']['pid'])==pathlib.Path(a['cwd']):break
    time.sleep(.02)
   assert pid_cwd(c['binding']['pid'])==pathlib.Path(a['cwd'])
   assert c['task']=='unknown'
 case('two projects launch distinct registered native processes in role workdirs',two_projects)
 def dedup():
  with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
   replies=list(pool.map(lambda _:team(ea,'launch','worker','--key','worker-1'),range(3)))
  assert all(v['deduplicated'] and v['result']['binding']['id']==ca['binding']['id'] for v in replies)
  assert team(ea,'profiles')['limits']['attempts']==1
  assert 'idempotency_conflict' in team(ea,'launch','reviewer','--key','worker-1',ok=False)['error']
 case('concurrent launch retries preserve one child and one budget debit',dedup)
 cq=launch(ea,'reviewer','reviewer-1')
 def live_limit():
  assert 'launch_limit' in team(ea,'launch','spare','--key','spare-1',ok=False)['error'];assert not inspect(sa)['run']
 case('bounded live children limit rejects a third process without starting it',live_limit)
 def isolation():
  assert 'ownership_denied' in team(ea,'stop',cb['child'],ok=False)['error']
  assert 'ownership_denied' in team(eb,'focus',ca['child'],ok=False)['error']
  assert 'ownership_denied' in team(ea,'pair',ca['child'],'--with',cb['child'],ok=False)['error']
  assert inspect(wb)['run']['id']==cb['binding']['id']
 case('foreign controller/run handles cannot be focused, paired or stopped',isolation)
 def layout():
  team(ea,'pair',ca['child'],'--with','self');assert livewin(ca)==tm('display-message','-p','-t',ra['pane'],'#{window_id}')
  team(ea,'unpair',ca['child']);assert livewin(ca)!=tm('display-message','-p','-t',ra['pane'],'#{window_id}')
  team(ea,'pair',ca['child'],'--with',cq['child']);assert livewin(ca)==livewin(cq)
  team(ea,'focus',ca['child']);assert tm('display-message','-p','-t',ca['binding']['pane'],'#{pane_active}')=='1'
  team(ea,'zoom',ca['child']);assert tm('display-message','-p','-t',ca['binding']['pane'],'#{window_zoomed_flag}')=='1';team(ea,'zoom',ca['child'])
  team(ea,'unpair',ca['child']);assert livewin(ca)!=livewin(cq)
  assert inspect(wa)['run']['id']==ca['binding']['id'];assert inspect(qa)['run']['pid']==cq['binding']['pid']
 case('focus, controller split view, peer pair, unpair and zoom preserve exact processes',layout)
 def staging_mail():
  token='NO_EXECUTE_OR_APPROVE_7491'
  out=team(ea,'stage',ca['child'],'--text',token);assert 'nothing transmitted' in out['result']
  draft=cli('input','read-draft','--agent',wa['id'],'--expected-run',ca['binding']['id']);assert draft['text']==token
  assert token not in tm('capture-pane','-p','-t',ca['binding']['pane'])
  assert team(ea,'submit',ca['child'],ok=False)['returncode']!=0
 case('stage stays local without terminal execution',staging_mail)
 def restart():
  global ca
  old=ca;team(ea,'interrupt',old['child']);time.sleep(.15)
  suite_harness.stop_session_fixture(state,old['binding']['id'])
  new=team(ea,'restart',old['child'],'--key','restart-1');ca=new['result'];assert ca['child']!=old['child'];assert ca['binding']['id']!=old['binding']['id']
  again=team(ea,'restart',old['child'],'--key','restart-1');assert again['deduplicated'];assert again['result']['binding']['id']==ca['binding']['id']
  stale=team(ea,'focus',old['child'],ok=False)
  assert 'stale_run' in stale['error'],stale
  team(ea,'focus',ca['child'])
  assert tm('display-message','-p','-t',ca['binding']['pane'],'#{pane_active}')=='1'
  assert cli('input','read-draft','--agent',wa['id'],'--expected-run',ca['binding']['id'])['text'] is None
 case('interrupt is explicit; restart returns new exact handle and replay cannot restart twice',restart)
 def stopped_history():
  team(ea,'stop',cq['child']);assert inspect(qa)['run'] is None
  replay=team(ea,'launch','reviewer','--key','reviewer-1');assert replay['deduplicated'];assert not replay['result']['current'];assert not inspect(qa)['run']
  assert any(c['child']==cq['child'] and not c['current'] for c in team(ea,'children')['children'])
 case('stopped child handle and launch key remain historical and cannot silently relaunch',stopped_history)
 def frozen_profile():
  cli('agent','edit','--agent',qa['id'],'--name','reviewer','--cwd',qa['cwd'],'--adapter','generic','--','/bin/sleep','600')
  assert 'profile changed' in team(ea,'launch','reviewer','--key','changed-profile',ok=False)['error'];assert not inspect(qa)['run']
 case('editing a stopped target invalidates its frozen grant before another start',frozen_profile)
 def capability_revoke():
  cli('team','revoke','--grant',ga['id'])
  assert 'no operator grant' in team(ea,'stage',ca['child'],'--text','not-staged',ok=False)['error']
  assert 'no operator grant' in team(ea,'stop',ca['child'],ok=False)['error']
  assert team(ea,'children')['children'];assert inspect(wa)['run']['id']==ca['binding']['id']
 case('revocation blocks all mutations while children remain visible and running',capability_revoke)
 ga2=grant(aa,ra,[wa,qa,sa],allow=['launch','stop'],replace=ga['id'],budget=3)
 def capabilities_budget():
  assert 'not granted' in team(ea,'focus',ca['child'],ok=False)['error']
  assert team(ea,'profiles')['limits']['attempts']==3
  assert 'launch_limit' in team(ea,'launch','spare','--key','after-regrant',ok=False)['error']
 case('specific capabilities and per-run launch budget persist across grant replacement',capabilities_budget)
 def no_adoption():
  direct=cli('agent','start','--agent',sa['id'])
  assert 'no implicit adoption' in team(ea,'launch','spare','--key','operator-existing',ok=False)['error']
  assert inspect(sa)['run']['id']==direct['id']
 case('operator-started existing peer is never implicitly adopted by controller',no_adoption)
 def expired():
  expires = grant(ab,rb,[wb],allow=['stop'],live=1,budget=2,ttl=1,replace=gb['id']);wait_for(lambda: int(time.time()) >= expires['expires_at'], 3, 'operator grant TTL to expire')
  assert 'expired' in team(eb,'stop',cb['child'],ok=False)['error'];assert team(eb,'children')['children']
 case('grant TTL expires mutation rights without hiding or stopping existing children',expired)
 def actor_restart():
  suite_harness.stop_session_fixture(state,ra['id'])
  new=cli('agent','restart','--agent',aa['id'],'--expected-run',ra['id']);enew=context(aa,new)
  assert 'stale_run' in team(ea,'stop',ca['child'],ok=False)['error']
  assert 'no operator grant' in team(enew,'stop',ca['child'],ok=False)['error']
  assert team(enew,'children')['children']==[];old=team(ea,'children');assert not old['controller_current'];assert old['children']
  assert inspect(wa)['run']['id']==ca['binding']['id'];assert cli('team','policy')['policy']['attempts']
 case('controller restart loses grants and ownership; orphaned child remains operator-visible',actor_restart)
 def harness_bookkeeping():
  controller=reg(pa,'harness-main',False);run=cli('agent','start','--agent',controller['id']);env=context(controller,run);children=[]
  for harness in ['claude','opencode']:
   stub=root/harness;stub.write_text('#!/bin/sh\nexec /bin/sleep 600\n');stub.chmod(0o700)
   cwd=pathlib.Path(pa['root'])/harness;cwd.mkdir()
   children.append(cli('agent','add','--project',pa['id'],'--name',harness,'--cwd',cwd,'--adapter','generic','--',stub))
  grant(controller,run,children)
  for child in children:
   assert child.get('conversation') is None
   first=launch(env,child['name'],child['name']+'-first')
   saved=inspect(child)['agent'];assert saved['conversation'];assert saved['conversation_harness']==child['name']
   team(env,'focus',first['child'])
   team(env,'interrupt',first['child']);time.sleep(.15)
   second=team(env,'restart',first['child'],'--key',child['name']+'-restart')['result']
   assert second['binding']['id']!=first['binding']['id']
   assert inspect(child)['agent']['conversation']==saved['conversation']
   assert 'stale_run' in team(env,'focus',first['child'],ok=False)['error']
   team(env,'focus',second['child'])
   cli('session','protect',child['name'])
   assert 'profile changed' in team(env,'focus',second['child'],ok=False)['error']
 case('harness conversation bookkeeping preserves grants through first launch and restart; protection still revokes',harness_bookkeeping)
 def cross_project():
  controller=reg(pa,'cross-controller',False); run=cli('agent','start','--agent',controller['id']); ctx=context(controller,run)
  target=reg(pb,'foreign-worker')
  common=['team','grant','--controller',controller['id'],'--controller-run',run['id'],'--target',target['id'],'--allow','launch','--allow','pair','--allow','unpair','--allow','stop','--max-live','1','--max-launches','2','--ttl-seconds','600']
  configured=cli(*common,env=ctx)
  child=launch(ctx,'foreign-worker','cross-first')
  assert child['binding']['project_id']==pb['id']
  team(ctx,'pair',child['child'],'--with','self')
  assert livewin(child)==tm('display-message','-p','-t',run['pane'],'#{window_id}')
  team(ctx,'unpair',child['child'])
  team(ctx,'stop',child['child'])
  assert not inspect(target)['run']
  team(ctx,'policy')
  cli('team','revoke','--grant',configured['grant']['id'],env=ctx)
 case('an ordinary session configures grants and launches, pairs and stops an explicitly granted cross-project child',cross_project)
 report={'passed':True,'tests':results,'binary':B,'sha256':hashlib.sha256(pathlib.Path(B).read_bytes()).hexdigest(),'scope':'isolated two-project real tmux, registered synthetic workers and generic sleep controllers; no actual model claim','temporary_root':str(root)}
 pathlib.Path(args.report).parent.mkdir(parents=True,exist_ok=True);pathlib.Path(args.report).write_text(json.dumps(report,indent=2)+'\n')
finally:
 stop_tmux(T, str(state/'tmux.sock'), capture_output=True)
