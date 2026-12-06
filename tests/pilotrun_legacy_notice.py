#!/usr/bin/env python3
"""Deferred task notices use the ledger at legacy transport delivery, beside unbound messages."""
import suite_harness
import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys

p = argparse.ArgumentParser()
p.add_argument('--bin', required=True)
p.add_argument('--old-bin')
p.add_argument('--follow-failures', action='store_true')
p.add_argument('--ledger-error', action='store_true')
p.add_argument('--tmux')
p.add_argument('--report', required=True)
a = p.parse_args()
binary = str(pathlib.Path(a.bin).resolve())
tmux = a.tmux or shutil.which('tmux')
root = pathlib.Path(suite_harness.mkdtemp(prefix='pn-', dir='/tmp', tmux=tmux)).resolve()
state = root/'s'
project = root/'my-project'
project.mkdir()
home = root/'home'
home.mkdir()
bindir = root/'bin'
bindir.mkdir()
editor = root/'claude'
editor.write_text((pathlib.Path(__file__).parent/'fixtures/tell-editor.py').read_text())
editor.chmod(0o755)
worker = bindir/'codex'
worker.write_text('#!'+sys.executable+'\n'+r'''
import json,pathlib,re,sys
prompt=sys.argv[-1]
identity=json.loads(re.search(r'Exact identity and schema: (.+)\. Use exactly',prompt)[1])
target=pathlib.Path(re.search(r'write a JSON object to (.+) before ending',prompt)[1])
print(json.dumps({'type':'thread.started','thread_id':'private-conversation'}),flush=True)
identity.update(status='needs_input' if 'ASK_' in prompt else 'done',summary='private done',paths=[],question='QUESTION_'+str(identity['n']) if 'ASK_' in prompt else None)
target.write_text(json.dumps(identity))
if 'ASK_MOVE_CWD' in prompt:
    cwd=pathlib.Path.cwd();cwd.rename(cwd.with_name(cwd.name+'-moved'))
print(json.dumps({'type':'turn.completed'}),flush=True)
''')
worker.chmod(0o755)
env = {k:v for k,v in os.environ.items() if not k.startswith(('PCTL_','HERDR_','MSG_HERDR_','TMUX','XDG_','CODEX_','CLAUDE_'))}
env.update(HOME=str(home), PATH=str(bindir)+':'+env['PATH'], PCTL_RUNTIME='tmux',
           PCTL_STATE=str(state), PCTL_TMUX=tmux, PCTL_STANDALONE='1', TESTING_PCTL='1',
           XDG_STATE_HOME=str(root/'state'), XDG_CONFIG_HOME=str(root/'config'), TERM='xterm-256color')
report = dict(checks=[], root=str(root))


def run(argv, data=None, extra=None):
    child = suite_harness.Popen(list(map(str,argv)), env=dict(env,**(extra or {})), cwd=root, text=True,
                                stdin=subprocess.PIPE if data else subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    out, err = child.communicate(data, timeout=30)
    assert child.returncode == 0, (argv,out,err)
    return out


def cli(*args, executable=binary, extra=None):
    return json.loads(run([executable,*args],extra=extra))


def keys(text, literal):
    request = dict(id=1,op='keys',agent='proj-main',run=main['run_id'],keys=[dict(literal=literal,key=text)])
    run([binary,'bridge'],json.dumps(request)+'\n')


def queue():
    return [json.loads(path.read_text()) for path in (state/'tell/queue/proj-main').glob('*.json')]


def start(text='# Deferred task notice'):
    brief = root/'brief'
    brief.write_text(text)
    task = cli('task','start','--brief',brief,'--worker','codex:synthetic:low','--access','open','--cwd',project)['id']
    suite_harness.own_pid(cli('task','get',task)['record']['runs'][-1]['runner_pid'])
    suite_harness.wait_for(lambda:cli('task','get',task)['record']['turns'][-1].get('ended'),15,'private worker ended')
    if not a.follow_failures:
        suite_harness.wait_for(lambda:any(task[:8] in item['text'] for item in queue()),10,'notice held behind draft')
    return task


def submitted(executable=binary):
    cli('session','get','proj-main',executable=executable)
    return (root/'submitted').read_text() if (root/'submitted').exists() else ''


try:
    cli('session','add','--name','proj-main','--cwd',project,'--project','my-project','--',editor,root)
    suite_harness.wait_for(lambda:(root/'draft').exists() and cli('session','get','proj-main')['status']=='idle',10,'private editor ready')
    main = cli('session','get','proj-main')
    cli('project','main','my-project','proj-main')
    if a.follow_failures:
        task = start('# Ask first\nASK_FIRST')
        suite_harness.wait_for(lambda:'QUESTION_1' in submitted(),20,'first needs_input notice')
        cli('task','follow',task,'ASK_MOVE_CWD')
        def turn(n):
            record=cli('task','get',task)['record']
            return record if record['turns'][-1]['n']==n and record['turns'][-1].get('ended') else None
        second=suite_harness.wait_for(lambda:turn(2),15,'second needs_input result after cwd move')
        assert second['results'][-1]['status']=='needs_input'
        assert [entry['transition'] for entry in second['told']]==['1/1/needs_input','1/2/needs_input'],second['told']
        suite_harness.wait_for(lambda:'QUESTION_2' in submitted(),20,'second needs_input notice after cwd moved')
        cli('task','follow',task,'Cannot start in the old folder')
        failed=suite_harness.wait_for(lambda:turn(3),15,'missing-cwd terminal report')
        assert failed['turns'][-1]['terminal']=='failed' and failed['results'][-1]['status']=='failed',failed
        assert 'No such file or directory' in failed['results'][-1]['summary'],failed
        suite_harness.wait_for(lambda:' failed:' in submitted(),20,'missing-cwd failure notice')
        replacement=root/'replacement'
        replacement.mkdir()
        reply=root/'reply.md'
        reply.write_text('FILE_ONLY_RECOVERY')
        cli('task','follow',task,'--cwd',replacement,'--file',reply)
        recovered=suite_harness.wait_for(lambda:turn(4),15,'file-only follow in replacement folder')
        assert recovered['turns'][-1]['cwd']==str(replacement) and recovered['results'][-1]['status']=='done',recovered
        report.update(task=task,told=recovered['told'],results=recovered['results'],turns=recovered['turns'])
        report['checks'].append(dict(test='distinct needs_input transitions deliver after cwd move; failed cwd reports and file-only cwd recovery works',passed=True))
    elif a.ledger_error:
        keys('OWNED PRIVATE DRAFT',True)
        suite_harness.wait_for(lambda:(root/'draft').read_text()=='OWNED PRIVATE DRAFT',5,'owned draft')
        bound = start()
        ordinary = 'ordinary message behind unreadable task notice'
        cli('msg','proj-main',ordinary)
        ledger = root/'state/pctl/poh/roster.jsonl'
        good = ledger.read_bytes()
        try:
            with ledger.open('ab') as stream: stream.write(b'{invalid ledger record}\n')
            keys('C-u',False)
            suite_harness.wait_for(lambda:ordinary in submitted(),10,'ordinary message passes deferred task notice')
            deferred = next(item for item in queue() if item.get('task_binding',{}).get('task')==bound)
            assert deferred['task_notice_error']['reason'], deferred
            assert '\tdeferred_task_notice:' in (state/'tell.log').read_text()
            assert bound[:8] not in submitted()
            report['checks'].append(dict(test='unreadable task ledger defers only bound notice with logged reason',passed=True))
        finally:
            ledger.write_bytes(good)
        suite_harness.wait_for(lambda:bound[:8] in submitted(),10,'notice resumes when ledger recovers')
    else:
        keys('OWNED PRIVATE DRAFT',True)
        suite_harness.wait_for(lambda:(root/'draft').read_text()=='OWNED PRIVATE DRAFT',5,'owned draft')
        closed = start()
        cli('task','close',closed,'--outcome','abandoned','--checked','closed before queued notice delivery')
        positive = start()
        ordinary = 'ordinary unbound message about task:'+closed
        originating = next(item for item in queue() if closed[:8] in item['text'])
        inherited = json.dumps(dict(task=closed,transition='1/1/done',text=originating['text']))
        cli('msg','proj-main',ordinary,executable=str(pathlib.Path(a.old_bin).resolve()) if a.old_bin else binary,
            extra=dict(PCTL_TASK_NOTICE=inherited))
        before = queue()
        report.update(task=closed,positive=positive,queue_before=before)
        binding = next(item for item in before if closed[:8] in item['text'] and ordinary not in item['text'])
        assert binding['task_binding']==dict(task=closed,transition='1/1/done'), binding
        unbound = next(item for item in before if ordinary in item['text'])
        assert 'task_binding' not in unbound or unbound['task_binding'] is None, unbound
        keys('C-u',False)
        suite_harness.wait_for(lambda:positive[:8] in submitted() and ordinary in submitted(),20,'open and unbound positive messages reach editor')
        text = submitted()
        assert not any(closed[:8] in json.loads(line) and ordinary not in json.loads(line) for line in text.splitlines()), text
        dropped = [json.loads(path.read_text()) for path in (state/'tell/dropped/proj-main').glob('*.json')]
        receipts = [item for item in dropped if item.get('reason')=='task closed']
        assert len(receipts)==1 and receipts[0]['task_binding']==dict(task=closed,transition='1/1/done'), receipts
        for _ in range(3): submitted()
        assert len([path for path in (state/'tell/dropped/proj-main').glob('*.json') if json.loads(path.read_text()).get('reason')=='task closed'])==1
        report.update(submitted=text,drops=dropped)
        tell_log = (state/'tell.log').read_text()
        receipt = binding['log_origin']['receipt']
        assert sum('\tdropped\t' in line and line.endswith('\t'+receipt) for line in tell_log.splitlines())==1, tell_log
        report['tell_log']=tell_log
        report['checks'].append(dict(test='closed bound notice drops once; open and unbound positives deliver',passed=True))
        if a.old_bin:
            keys('SECOND OWNED DRAFT',True)
            suite_harness.wait_for(lambda:(root/'draft').read_text()=='SECOND OWNED DRAFT',5,'second owned draft')
            compatible = start()
            assert any(item.get('task_binding',{}).get('task')==compatible for item in queue())
            keys('C-u',False)
            old = str(pathlib.Path(a.old_bin).resolve())
            suite_harness.wait_for(lambda:compatible[:8] in submitted(old),20,'old binary reads new optional queue field')
            report['checks'].append(dict(test='previous binary delivers new bound queue file without parse failure',passed=True))
finally:
    if (root/'submitted').exists(): report['submitted']=(root/'submitted').read_text()
    target = pathlib.Path(a.report)
    target.parent.mkdir(parents=True,exist_ok=True)
    target.write_text(json.dumps(report,indent=2)+'\n')
    suite_harness.stop_tmux(tmux,str(state/'tmux.sock'),capture_output=True,timeout=10)
