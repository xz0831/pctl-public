#!/usr/bin/env python3
"""Synthetic official-schema Claude hooks, private fake editor, no real harness/settings/daemon."""
from suite_harness import stop_tmux, Popen, mkdtemp, wait_for
import argparse, fcntl, json, os, pathlib, shlex, subprocess, tempfile, time
import suite_harness
p=argparse.ArgumentParser();p.add_argument('--bin',required=True);p.add_argument('--tmux',required=True);p.add_argument('--report',required=True);a=p.parse_args()
B=str(pathlib.Path(a.bin).resolve());T=str(pathlib.Path(a.tmux).resolve());root=pathlib.Path(mkdtemp(prefix='pctl-hs-',dir=os.path.realpath('/tmp'), tmux=T));state=root/'s';results=[]
env={k:v for k,v in os.environ.items() if not k.startswith(('PCTL_','TMUX','XDG_','CODEX_','NO_COLOR','SSH_'))};env.update(PCTL_STANDALONE='1',XDG_CONFIG_HOME=str(root/'cfg'),TERM='xterm-256color',CLAUDE_CONFIG_DIR=str(root/'claude-home'))  # never the person's ~/.claude
fixtures=pathlib.Path(__file__).parent/'fixtures';data=json.loads((fixtures/'hook-status/events.json').read_text());assert data['synthetic']
agent=root/'claude';agent.write_bytes((fixtures/'tell-editor.py').read_bytes());agent.chmod(0o700)
other_agent=root/'plain-editor';other_agent.write_bytes(agent.read_bytes());other_agent.chmod(0o700);other_root=root/'other';other_root.mkdir()
replacement=root/'replacement';replacement.write_bytes(agent.read_bytes()+b'\n# synthetic replacement\n');replacement.chmod(0o700)
wrapper=root/'tmux';wrapper.write_text('#!/usr/bin/env python3\nimport os,sys,pathlib\nif "capture-pane" in sys.argv and pathlib.Path('+repr(str(root/'fail-capture'))+').exists(): sys.exit(1)\nos.execv('+repr(T)+', ['+repr(T)+']+sys.argv[1:])\n');wrapper.chmod(0o700)
W=str(wrapper);outer=root/'v.sock';target='fixture-main';negative_evidence={}
def run(*args,extra=None,stdin=None):
 argv = [B,'--state',str(state),'--tmux',W,*map(str,args)]
 call_env = dict(env,**(extra or {}))
 return suite_harness.run_in_session(argv, call_env, input=stdin, timeout=25) or subprocess.run(argv, input=stdin, text=True, capture_output=True, timeout=25, env=call_env)
def cli(*args,**kw):
 q=run(*args,**kw);assert q.returncode==0,(args,q.stdout,q.stderr);return json.loads(q.stdout) if q.stdout.strip() else None
def until(fn,seconds=8):
 end=time.monotonic()+seconds
 while time.monotonic()<end:
  if fn():return True
  time.sleep(.03)
 return fn()
def tm(*args):return subprocess.run([T,'-S',str(state/'tmux.sock'),*map(str,args)],env=env,capture_output=True,text=True,check=True).stdout
def vt(*args):return subprocess.run([T,'-S',str(outer),*map(str,args)],env=env,capture_output=True,text=True).stdout
def screen(kind):
 (root/'editor.json').write_text(json.dumps({'prompt':'❯ 1. Allow' if kind=='blocked' else '❯ '}));(root/'phase').write_text('working' if kind=='working' else kind)
 tm('send-keys','-t',s['pane'],'C-u')
 # Wait for the fake's draw, independently of the status under test.
 assert until(lambda:('esc to interrupt' in tm('capture-pane','-p','-t',s['pane'])) if kind=='working' else (('❯ 1.' in tm('capture-pane','-p','-t',s['pane'])) if kind=='blocked' else ('esc to interrupt' not in tm('capture-pane','-p','-t',s['pane']) and '❯ 1.' not in tm('capture-pane','-p','-t',s['pane']))))
def hook(label,extra=None,body=None):
 payload=dict(data['events'][label] if body is None else body,session_id=s['conversation'],transcript_path='/tmp/synthetic/session.jsonl')
 return cli('session','hook','--refresh-observe',extra=dict({'PCTL_AGENT_ID':s['agent_id'],'PCTL_RUN_ID':s['run_id']},**(extra or {})),stdin=json.dumps(payload))
def get():return cli('session','get',target)
def explain():return cli('session','explain',target)
def observed():return json.loads((state/'refresh-observe.json').read_text())['sessions'][s['agent_id']]
def keys(parts,typing=None):
 req={'id':1,'op':'keys','agent':target,'run':s['run_id'],'keys':parts}
 if typing is not None:req['typing']=typing
 q=run('bridge',stdin=json.dumps(req)+'\n');assert q.returncode==0,(q.stdout,q.stderr);v=next(v for v in map(json.loads,q.stdout.splitlines()) if v.get('id')==1);assert v['ok'],v
 return v

def audit():return [json.loads(x) for x in (state/'audit.jsonl').read_text().splitlines() if json.loads(x)['action']=='status_disagreement'] if (state/'audit.jsonl').exists() else []
def case(name,fn):fn();results.append({'test':name,'passed':True});print('PASS',name,flush=True)
try:
 cli('session','add','--name','fixture-main','--cwd',root,'--project','fixture','--',agent,root);s=get();assert until(lambda:(root/'draft').exists())
 cli('session','add','--name','fixture-other','--cwd',root,'--project','fixture','--',other_agent,other_root);other=cli('session','get','fixture-other')
 def primary():
  screen('idle');hook('start');assert explain().get('source','screen')=='screen'
  hook('submit');assert get()['status']=='working',get()
  assert next(x for x in cli('session','list') if x['name']=='fixture-main')['status']=='working'
  e=explain();assert e['source']=='claude_hook' and 'UserPromptSubmit' in e['rule'],e
  assert 'status_source' not in get() and 'status_reason' not in get()
  screen('working');hook('stop');assert get()['status']=='idle' and explain()['source']=='claude_hook'
  hook('child_stop');hook('idle_notice');assert get()['status']=='idle'
 case('synthetic hooks decide foreground status over stale screen; irrelevant notices/child stop preserve witness',primary)
 def native_child_wait():
  # Replay the live waiting cue in the existing private editor; hook payloads are synthetic.
  (root/'editor.json').write_text(json.dumps({'prompt':'❯ ','claude_title':True,'claude_wait':True}))
  (root/'phase').write_text('idle');tm('send-keys','-t',s['pane'],'C-u')
  assert until(lambda:'Waiting for 1 background agent' in tm('capture-pane','-p','-t',s['pane']))
  hook('start')
  assert get()['status']=='working' and explain()['source']=='screen',explain()
  hook('submit');hook('unknown',body={'hook_event_name':'SubagentStart','agent_id':'child'})
  hook('stop',body={'hook_event_name':'Stop','stop_hook_active':False,'background_tasks':[{}],'session_crons':[]})
  assert get()['status']=='working' and explain()['source']=='screen',explain()
  assert next(x for x in cli('session','list') if x['name']==target)['status']=='working'
  assert not observed()['ready']
  hook('permission');assert get()['status']=='blocked'
  hook('stop',body={'hook_event_name':'Stop','stop_hook_active':False,'background_tasks':[{}],'session_crons':[]})
  assert get()['status']=='working'
  screen('blocked');assert get()['status']=='blocked'
  hook('unknown',body={'hook_event_name':'SubagentStop','agent_id':'child'})
  screen('idle');assert get()['status']=='idle' and explain()['source']=='screen'
  hook('submit');hook('stop');assert get()['status']=='idle' and observed()['ready']
 case('native child wait survives parent Stop, preserves decisions, and completes idle',native_child_wait)
 def log_once():
  screen('idle');hook('submit');before=len(audit())
  for _ in range(5):get();cli('session','list');explain()
  assert len(audit())==before+1,(before,audit())
  saved=(state/'refresh-observe.json').read_bytes()
  for _ in range(3):get()
  assert (state/'refresh-observe.json').read_bytes()==saved, 'steady disagreement must not rewrite metadata'
  assert all(not any(x in json.dumps(v) for x in ('SYNTHETIC_PROMPT','SYNTHETIC_ANSWER','SYNTHETIC_NOTIFICATION')) for v in audit())
 case('disagreement recorded once per hook/status pair, no poll writes or payload bodies',log_once)
 def absent_capture():
  (root/'fail-capture').touch()
  try:assert get()['status']=='working' and explain()['source']=='claude_hook'
  finally:(root/'fail-capture').unlink()
 case('valid native status works even when screen capture cannot be read',absent_capture)
 def permission():
  hook('permission');assert get()['status']=='blocked' and explain()['source']=='claude_hook'
  q=run('msg','fixture-main','synthetic held message');v=json.loads(q.stdout);assert q.returncode==0 and v['result']=='queued_blocked',(v,q.stderr)
  assert not (root/'submitted').exists()
  for _ in range(3):
   assert get()['status']=='blocked' and explain()['source']=='claude_hook', 'enqueuing is not person input and must not revoke the permission witness'
   assert not (root/'submitted').exists(), 'an observer must not flush a blocked tell without an answer'
  before=observed().get('last_person_input');keys([{'literal':False,'key':'Up'},{'literal':False,'key':'Down'}],False)
  assert observed().get('last_person_input')==before
  assert explain()['source']=='screen' and get()['status']=='idle'
  assert until(lambda:(get(),(root/'submitted').exists())[1]);rows=[json.loads(x) for x in (root/'submitted').read_text().splitlines()];assert len(rows)==1 and rows[0].endswith('synthetic held message'),rows
  hook('permission');keys([{'literal':False,'key':'Escape'}]);assert explain()['source']=='screen',explain()
 case('permission notification blocks tell; pointer/keyboard answer invalidates latch without making pointer typing',permission)
 def owned_blocked():
  wait_for(lambda: not get()['recent_person_input'], 10, 'hook fixture person-input hold to expire');hook('start');hook('submit')
  text='synthetic-owned-pending';tm('send-keys','-t',s['pane'],'-l','xx');tm('send-keys','-t',s['pane'],'C-u');tm('send-keys','-t',s['pane'],'-l',text)
  assert until(lambda:(root/'draft').read_text()==text)
  record={'run':s['run_id'],'text':text,'person_input':observed().get('last_person_input'),'delivery_id':'synthetic-native-veto'}
  for folder,value in [('typed',record),('mixed',dict(record,state='unsent'))]:
   f=state/'tell'/folder/'fixture-main.json';f.parent.mkdir(parents=True,exist_ok=True,mode=0o700);f.write_text(json.dumps(value));f.chmod(0o600)
  hook('permission');before=len((root/'submitted').read_text().splitlines())
  for _ in range(2):
   assert get()['status']=='blocked'
   assert len((root/'submitted').read_text().splitlines())==before and (root/'draft').read_text()==text, 'known native blocked must veto recovery Enter'
  hook('stop');assert until(lambda:(get(),len((root/'submitted').read_text().splitlines())==before+1)[1])
  assert json.loads((root/'submitted').read_text().splitlines()[-1])==text
 case('native permission hold vetoes seeded own-recovery Enter until a fresh stop',owned_blocked)
 def permission_after_paste():
  tm('send-keys','-t',s['pane'],'-l','xx');tm('send-keys','-t',s['pane'],'C-u')
  hook('start');hook('submit');hook('stop');before=len((root/'submitted').read_text().splitlines());text='synthetic-native-after-paste'
  proc=Popen([B,'--state',str(state),'--tmux',W,'msg','fixture-main',text],env=env,text=True,stdout=subprocess.PIPE,stderr=subprocess.PIPE)
  assert until(lambda:(root/'draft').read_text().endswith(text),3)
  hook('permission');out,err=proc.communicate(timeout=20);v=json.loads(out)
  assert proc.returncode==5 and v['result']=='not_sent',(v,err)
  assert (root/'draft').read_text()=='' and len((root/'submitted').read_text().splitlines())==before
  assert get()['status']=='blocked'
  negative_evidence.update(reply=v, run=s['run_id'], dropped={f.name:json.loads(f.read_text()) for f in (state/'tell/dropped'/target).glob('*.json')})
  assert any(row['text'].endswith(text) for row in negative_evidence['dropped'].values()),negative_evidence
  pathlib.Path(a.report+'.not-sent.json').write_text(json.dumps(negative_evidence,indent=2))
 case('permission arriving after paste prevents Enter and clears only the verified own text',permission_after_paste)
 def visible_decision():
  screen('blocked');hook('submit');assert get()['status']=='blocked'
  assert explain()['source']=='screen',explain()
  screen('idle')
 case('explicit visible human decision vetoes stale native working/idle',visible_decision)
 def invalid():
  screen('working');hook('start');hook('submit');hook('continued_stop');assert explain()['source']=='screen'
  hook('submit');hook('failure');assert explain()['source']=='screen'
  hook('submit');hook('end');assert explain()['source']=='screen'
  hook('start');hook('submit');hook('unknown');assert explain()['source']=='screen'
  hook('start');hook('submit');hook('permission',extra={'PCTL_RUN_ID':'old-run'});assert get()['status']=='working'
  q=cli('session','hook','--refresh-observe',extra={'PCTL_AGENT_ID':s['agent_id'],'PCTL_RUN_ID':s['run_id']},stdin=json.dumps({'session_id':'wrong-conversation','hook_event_name':'Notification','notification_type':'permission_prompt'}));assert get()['status']=='working'
  screen('idle');hook('submit');keys([{'literal':True,'key':'human draft'}]);assert explain()['source']=='screen' and get()['draft']
  tm('send-keys','-t',s['pane'],'C-u');wait_for(lambda: not get()['recent_person_input'], 10, 'hook fixture person-input hold to expire')
 case('continued/error/end/unsupported or changed input falls back; stale run/conversation cannot rebind',invalid)
 def readiness():
  hook('start');hook('submit');hook('stop',body={'hook_event_name':'Stop','stop_hook_active':False})
  assert get()['status']=='idle' and observed()['ready'] is False,observed()
  raw=(state/'refresh-observe.json').read_text();assert not any(x in raw for x in ('SYNTHETIC_PROMPT','SYNTHETIC_ANSWER','SYNTHETIC_NOTIFICATION','/tmp/synthetic/session.jsonl'))
  with (state/'registry.lock').open('a') as lock:
   fcntl.flock(lock,fcntl.LOCK_EX);f=state/'refresh-observe.json';v=json.loads(f.read_text());v['sessions'][s['agent_id']].pop('foreground',None);tmp=f.with_suffix('.tmp');tmp.write_text(json.dumps(v));tmp.replace(f)
  assert explain()['source']=='screen'
 case('foreground idle does not grant refresh readiness; payloads absent; old metadata falls back',readiness)
 def attachment():
  hook('submit');assert get()['status']=='working'
  vt('new-session','-d','-s','raw','-x','100','-y','25',shlex.join([T,'-S',str(state/'tmux.sock'),'attach-session']))
  try:
   assert until(lambda:any(row.split('\t')[-1]=='0' for row in tm('list-clients','-F','#{pane_id}\t#{client_control_mode}').splitlines()))
   assert get()['status']=='idle' and explain()['source']=='screen'
   vt('send-keys','-t','raw','Escape');assert explain()['source']=='screen'
  finally:
   vt('kill-session','-t','raw')
   assert until(lambda:not any(row.split('\t')[-1]=='0' for row in tm('list-clients','-F','#{pane_id}\t#{client_control_mode}').splitlines()))
  assert explain()['source']=='screen', 'a witness exposed to untracked input cannot revive just because the raw client detached'
  hook('stop');assert observed()['ready'] is True and explain()['source']=='claude_hook'
  vt('new-session','-d','-s','raw','-x','100','-y','25',shlex.join([T,'-S',str(state/'tmux.sock'),'attach-session']))
  try:
   assert until(lambda:any(row.split('\t')[-1]=='0' for row in tm('list-clients','-F','#{pane_id}\t#{client_control_mode}').splitlines()))
   assert explain()['source']=='screen' and observed()['ready'] is True, 'retiring status evidence must not change refresh readiness'
  finally:
   vt('kill-session','-t','raw')
   assert until(lambda:not any(row.split('\t')[-1]=='0' for row in tm('list-clients','-F','#{pane_id}\t#{client_control_mode}').splitlines()))
 case('raw attached client uses screen fallback rather than untracked hook authority',attachment)
 def app():
  hook('submit');vt('new-session','-d','-s','app','-x','120','-y','30',shlex.join([B,'--state',str(state),'--tmux',W]))
  try:
   assert until(lambda:'fixture-main working' in vt('capture-pane','-p','-t','app')),vt('capture-pane','-p','-t','app')
   hook('permission');assert until(lambda:'fixture-main blocked' in vt('capture-pane','-p','-t','app')),vt('capture-pane','-p','-t','app')
   hook('stop');assert until(lambda:'fixture-main idle' in vt('capture-pane','-p','-t','app')),vt('capture-pane','-p','-t','app')
   (root/'editor.json').write_text(json.dumps({'prompt':'❯ ','claude_title':True,'claude_wait':True}))
   tm('send-keys','-t',s['pane'],'C-u');hook('start')
   assert until(lambda:'fixture-main working' in vt('capture-pane','-p','-t','app')),vt('capture-pane','-p','-t','app')
   assert get()['status']=='working' and explain()['source']=='screen'
   hook('submit');hook('unknown',body={'hook_event_name':'SubagentStart','agent_id':'child'})
   hook('stop',body={'hook_event_name':'Stop','stop_hook_active':False,'background_tasks':[{}],'session_crons':[]})
   assert get()['status']=='working' and explain()['source']=='screen'
   hook('permission');assert until(lambda:'fixture-main blocked' in vt('capture-pane','-p','-t','app'))
   hook('stop',body={'hook_event_name':'Stop','stop_hook_active':False,'background_tasks':[{}],'session_crons':[]})
   assert until(lambda:'fixture-main working' in vt('capture-pane','-p','-t','app'))
   screen('blocked');before=len((root/'submitted').read_text().splitlines())
   q=run('msg',target,'synthetic child completion message');assert q.returncode==0 and json.loads(q.stdout)['result']=='queued_blocked',(q.stdout,q.stderr)
   hook('unknown',body={'hook_event_name':'SubagentStop','agent_id':'child'})
   assert observed()['ready'] is False
   assert len((root/'submitted').read_text().splitlines())==before
   screen('idle')
   assert until(lambda:(get(),len((root/'submitted').read_text().splitlines())==before+1)[1])
   assert json.loads((root/'submitted').read_text().splitlines()[-1]).endswith('synthetic child completion message')
   assert observed()['ready'] is False, 'message delivery must not require another parent Stop'
   assert until(lambda:'fixture-main idle' in vt('capture-pane','-p','-t','app')),vt('capture-pane','-p','-t','app')
  finally:vt('kill-session','-t','app')
 case('private app status uses the same native foreground resolver',app)
 negative_evidence['closed']=cli('session','close',target)
 target='fixture-refresh'
 cli('session','add','--name',target,'--cwd',root,'--project','fixture','--',agent,root);s=get();screen('idle');hook('start')
 negative_evidence['fresh']=s
 pathlib.Path(a.report+'.not-sent.json').write_text(json.dumps(negative_evidence,indent=2))
 def refresh_guard():
  clean=get();assert clean['tell_queue']==0 and clean['tell_dropped']==0 and not clean['tell_mixed'],clean
  replacement.replace(agent);screen('working');hook('submit');hook('stop')
  assert get()['status']=='idle', 'native foreground idle can disagree with stale screen'
  old=s['run_id'];q=run('session','refresh',target)
  assert q.returncode!=0 and 'status:working' in q.stderr,(q.stdout,q.stderr)
  assert get()['run_id']==old, 'manual refresh keeps the existing screen stop guard'
  screen('idle')
 case('native foreground idle does not loosen the manual refresh stop guard',refresh_guard)
 def refresh_no_transcript():
  # A Claude store that has no transcript for the session's conversation: refresh says so, at once,
  # instead of waiting on the registry lock it already holds.
  store=root/'claude-store';(store/'projects').mkdir(parents=True,exist_ok=True)
  old=get()['run_id'];t=time.monotonic();q=run('session','refresh',target,extra={'CLAUDE_CONFIG_DIR':str(store)})
  assert q.returncode!=0 and 'registry lock timeout' not in q.stderr and 'conversation_unknown' in q.stderr,(q.stdout,q.stderr)
  assert time.monotonic()-t<4 and get()['run_id']==old,'refused at once, nothing restarted'
 case('refresh of a Claude session with no transcript answers conversation_unknown, not a registry lock timeout',refresh_no_transcript)
 def isolation_restart():
  global s
  cli('session','hook','--refresh-observe',extra={'PCTL_AGENT_ID':other['agent_id'],'PCTL_RUN_ID':other['run_id']},stdin=json.dumps(dict(data['events']['permission'],session_id=s['conversation'])))
  assert cli('session','explain','fixture-other')['source']=='screen'
  old=dict(s);cli('session','restart',target);s=get();assert s['run_id']!=old['run_id'] and s['conversation']==old['conversation']
  screen('idle');assert explain()['source']=='screen'
  hook('permission',extra={'PCTL_RUN_ID':old['run_id']});assert get()['status']=='idle'
  hook('submit');assert explain()['source']=='screen', 'new run needs its own SessionStart'
  hook('start');hook('submit');assert get()['status']=='working'
 case('non-Claude hook rejected; restart keeps conversation but requires a new run witness',isolation_restart)
 def lifecycle():
  cli('agent','terminate','--agent',s['agent_id'],'--expected-run',s['run_id']);assert get()['status']=='stopped' and explain()['source']=='lifecycle'
 case('lifecycle beats hook authority',lifecycle)
 def refresh_adopts():
  # Claude's store has no transcript for the saved conversation but exactly one written by this run:
  # refresh adopts it and runs the session again in it, the run it saw and no other.
  global s
  cli('session','start',target);s=get();screen('idle');assert until(lambda:get()['status']=='idle')
  agent.write_bytes(agent.read_bytes()+b'\n# installed again\n')
  store=root/'claude-adopt';d=store/'projects'/''.join(c if c.isascii() and c.isalnum() else '-' for c in s['cwd']);d.mkdir(parents=True)
  import uuid;new=str(uuid.uuid4());(d/f'{new}.jsonl').write_text('{}\n')
  q=run('session','refresh',target,extra={'CLAUDE_CONFIG_DIR':str(store)})
  assert q.returncode==0,(q.stdout,q.stderr)
  receipt=json.loads(q.stdout);assert receipt['before']['run_id']==s['run_id'] and receipt['before']['conversation']==new,receipt['before']
  after=get();assert after['conversation']==new and after['run_id']!=s['run_id'],after
 case('refresh adopts the one transcript this run wrote and runs the session again in it, from the run it saw',refresh_adopts)
 pathlib.Path(a.report).write_text(json.dumps(results,indent=2))
except BaseException as error:
 pathlib.Path(a.report+'.failure.json').write_text(json.dumps({'error':repr(error),'results':results,'screen':subprocess.run([T,'-S',str(state/'tmux.sock'),'capture-pane','-e','-p','-t',s['pane']],env=env,text=True,capture_output=True).stdout if 's' in globals() else None,'app':vt('capture-pane','-p','-t','app'),'refresh':json.loads((state/'refresh-observe.json').read_text()) if (state/'refresh-observe.json').exists() else None},indent=2));raise
finally:
 stop_tmux(T, outer);stop_tmux(T, str(state/'tmux.sock'), env=env, capture_output=True)
 trash=pathlib.Path.home()/'.Trash';trash.mkdir(exist_ok=True);root.rename(trash/(root.name+'-'+str(time.time_ns())))
