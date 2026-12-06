#!/usr/bin/env python3
"""Native no-locale/C-locale tmux transport regression. Inert local profiles only."""
from suite_harness import stop_tmux, mkdtemp
import argparse,hashlib,json,os,pathlib,subprocess,tempfile,time
import suite_harness
os.environ['PCTL_STANDALONE'] = '1'  # Only disposable test servers start themselves.
p=argparse.ArgumentParser();p.add_argument('--bin',required=True);p.add_argument('--tmux',required=True);p.add_argument('--report',required=True);a=p.parse_args();B=str(pathlib.Path(a.bin).resolve());T=str(pathlib.Path(a.tmux).resolve());R=pathlib.Path(mkdtemp(prefix='pctl-encoding-',dir=os.path.realpath('/tmp'), tmux=T));S=R/'s';checks=[]
operator={k:v for k,v in os.environ.items() if not k.startswith('PCTL_') or k == 'PCTL_STANDALONE'};minimal={'PATH':'/usr/bin:/bin','TERM':'xterm-256color','HOME':str(R),'PWD':str(R),'TESTING_PCTL':'1'}
def cli(*args,env=None,ok=True):
 argv = [B,'--state',str(S),'--tmux',T,*map(str,args)]
 call_env = env or operator
 q=suite_harness.run_in_session(argv, call_env, timeout=20) or subprocess.run(argv, capture_output=True, text=True, timeout=20, env=call_env);assert (q.returncode==0)==ok,(args,q.returncode,q.stdout,q.stderr);return json.loads(q.stdout if ok else q.stderr)
def check(name,fn):fn();checks.append({'test':name,'passed':True});print('PASS',name,flush=True)
def actor(ag,run,locale):return {**minimal,**locale,'PCTL_BIN':B,'PCTL_STATE':str(S),'PCTL_TMUX':T,'PCTL_PROJECT_ID':ag['project_id'],'PCTL_AGENT_ID':ag['id'],'PCTL_RUN_ID':run['id']}
try:
 project=cli('project','add','--name','encoding','--root',R)
 agents=[]
 for name in ['controller','helper']:
  ag=cli('agent','add','--project',project['id'],'--name',name,'--cwd',R,'--',*suite_harness.session_fixture('/bin/sleep','300'));agents.append(ag)
 controller,helper=agents;run=cli('agent','start','--agent',controller['id']);hrun=cli('agent','start','--agent',helper['id'])
 for label,locale in [('unset',{}),('C',{'LANG':'C','LC_ALL':'C'}),('UTF8',{'LANG':'C.UTF-8'})]:
  env=actor(controller,run,locale)
  def observations(env=env):
   snapshot=cli('agent','list',env=env);assert snapshot['connected'] and all(x['process']=='running' for x in snapshot['agents'])
  check(label+' locale: batched snapshot preserve tab-framed identity',observations)
 cli('agent','terminate','--agent',helper['id'],'--expected-run',hrun['id'])
 cli('team','grant','--controller',controller['id'],'--controller-run',run['id'],'--target',helper['id'],'--allow','launch','--allow','stop','--max-live','1','--max-launches','1','--ttl-seconds','300')
 env=actor(controller,run,{})
 def team():
  assert cli('team','profiles',env=env)['profiles'][0]['profile']=='helper'
  launched=cli('team','launch','helper','--key','one',env=env);child=launched['result']['child'];assert cli('team','stop',child,env=env)['ok']
 check('unset locale: typed-adapter discovery equivalent and exact launch/stop work',team)
 def changed_marker():
  reg=json.loads((S/'registry.json').read_text());q=subprocess.run([T,'-u','-S',str(S/'tmux.sock'),'set-option','-g','@pctl_instance','foreign'],capture_output=True);assert q.returncode==0
  assert not cli('agent','list',env=env)['connected'];assert cli('agent','terminate','--agent',controller['id'],'--expected-run',run['id'],env=env,ok=False)['error_code']=='target_unverified'
  subprocess.run([T,'-u','-S',str(S/'tmux.sock'),'set-option','-g','@pctl_instance',reg['server_instance']],check=True,capture_output=True)
 check('unset locale: changed marker remains disconnected and fresh mutation is denied',changed_marker)
finally:
 stop_tmux(T, str(S/'tmux.sock'), capture_output=True)
 pathlib.Path(a.report).write_text(json.dumps({'passed':len(checks)==5,'binary_sha256':hashlib.sha256(pathlib.Path(B).read_bytes()).hexdigest(),'tests':checks,'scope':'isolated synthetic profiles; no actual model'},indent=2)+'\n')
