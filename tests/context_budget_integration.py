#!/usr/bin/env python3
"""The context budget: what each command an agent typically calls puts into its context, in bytes,
on a private state with a realistic project (19 sessions in one project, one in another, 10 shown
documents, 12 memory notes). A table holds the cap per item; the test fails when an item passes its
cap, the way doors_meta fails a missing door. The caps are the size of the lean output + 10 %: a
change that grows one must say so here, in review. `--table` prints the sizes without judging.

An agent is the caller when PCTL_AGENT_ID is set. For it `session list` names each session by
name, project, harness and status; `show --list` gives id, path, title, kind and `new`;
`session read`, `tell --wait` and the default `find` are short; `--full`, `--lines N` and
`--limit N` give more. A person (no PCTL_AGENT_ID) gets the whole output as before."""
from suite_harness import stop_tmux, mkdtemp
import argparse, json, os, pathlib, subprocess, tempfile, time
import suite_harness
p = argparse.ArgumentParser(); p.add_argument('--bin', required=True); p.add_argument('--tmux', required=True); p.add_argument('--report', required=True)
p.add_argument('--table', action='store_true', help='print the sizes and judge nothing'); a = p.parse_args()
B = str(pathlib.Path(a.bin).resolve()); T = str(pathlib.Path(a.tmux).resolve())
ROOT = pathlib.Path(__file__).resolve().parent.parent

TOPIC_CAP = 1500  # each `pctl help <topic>`: a hard cap
# The commands whose --help must carry every --flag a topic names (the topics cannot drift unseen).
TOPIC_COMMANDS = {
    'start': ['session add', 'session restart', 'session start', 'session restore'],
    'wait': ['msg', 'session prompt', 'session wait', 'session read', 'session keys'],
    'close': ['session close', 'agent terminate'],
    'notes': ['note', 'recall', 'find', 'session close'],
    'show': ['show', 'place'],
    'worktree': ['session add', 'worktree list', 'worktree remove'],
    'machines': ['machine', 'msg', 'attach'],
    'status': ['session list', 'session explain', 'context', 'feedback'],
    'msg': ['msg'],
    'team': ['team profiles', 'team launch', 'team pair', 'team focus', 'team stage', 'team restart', 'team interrupt'],
}
BEFORE_THE_PARSER = {'--machine', '--host'}  # handled before the command line is parsed (see CLI.md)

# Immutable Artifact origin: ,"agents":["<36-byte UUID>"] adds exactly 50 JSON bytes per document.
ORIGIN_BYTES = 50

# item -> cap in bytes. "agent" items are run with PCTL_AGENT_ID set, "person" ones without.
CAPS = {
    # the agent's view: every call an agent makes often
    'agent: session list': 1500,
    'agent: session list --project demo': 1400,
    'agent: session list --status idle': 1500,
    'agent: session get': 1700,
    'agent: session whoami': 100,
    'agent: session read': 1300,
    'agent: session read --lines 40': 2600,
    'agent: msg': 150,
    'agent: session wait': 270,
    'agent: session prompt': 150,
    'agent: find': 1330,
    'agent: find --limit 5': 830,
    'agent: note': 200,
    'agent: recall': 2200,
    'agent: show <file>': 430,  # 380 + 50 origin bytes
    'agent: show --list': 1750,
    'agent: project list': 240,
    'agent: machine list': 130,
    'agent: session add --host auto (its placement line)': 90,
    'agent: session add --memory': 1900,
    'agent: pctl --help': 2620,
    'agent: pctl session --help': 2650,
    'agent: pctl session list --help': 800,
    'agent: pctl session add --help': 1980,
    'agent: pctl msg --help': 1220,
    'agent: pctl find --help': 1210,
    'agent: pctl show --help': 1970,
    'agent: SKILL.md (shipped)': 2048,  # the core of the skill: a hard cap, not a measured one
    'agent: pctl help': 700,
    # what the Claude Code hooks put in a session's context (`pctl hooks run`), and a task's first prompt
    'hook: session start': 300,
    'hook: after compaction': 600,
    'hook: nudge': 160,
    'agent: first prompt (--task)': 270,
    # the person's view keeps today's output
    'person: session list': 5300,
    'person: session list --full': 33600,
    'person: session read': 2600,
    'person: find': 3300,
    'person: show --list': 4350,  # 3850 + 10 * 50 origin bytes
}

root = pathlib.Path(mkdtemp(prefix='pctl-ctx-', dir=os.path.realpath('/tmp'), tmux=T)); state = root / 's'
home = root / 'home'; cfg = root / 'cfg'; mem = root / 'mem'; bindir = root / 'bin'
for d in (home, cfg / 'pctl', mem, bindir, root / 'proj' / 'AGENTS.docs'): d.mkdir(parents=True, exist_ok=True)
(cfg / 'pctl' / 'config.toml').write_text('[memory]\ndir=' + json.dumps(str(mem)) + '\n')
for i in range(12):
    (mem / f'note{i}.md').write_text(f'# Note {i}\n\nrelease checklist item {i}: run the suite, tag the build, tell the main.\nrelease risk {i}: the migration needs a backup first.\n')
(root / 'proj' / 'AGENTS.docs' / 'STATE.md').write_text('# State\n\n' + ''.join(f'- task {i} | done | release step {i} | w{i:02d}\n' for i in range(30)))
FAKE = r'''#!/bin/bash
echo "ready in $(basename "$PWD")"
for i in $(seq 1 60); do echo "line $i of the agent's work: compiled module $i, 0 warnings"; done
echo "> "
while IFS= read -r line; do
  case "$line" in
    __pctl_test_call__\ *) printf '\033[2J\033[H> \n'; python3 "${line#__pctl_test_call__ }" ;;
    *) echo "got: $line" ;;
  esac
  echo "> "
done
'''
(bindir / 'claude').write_text(FAKE); (bindir / 'claude').chmod(0o755)
ENV = {k: v for k, v in os.environ.items() if not k.startswith(('PCTL_', 'TMUX', 'XDG_CONFIG', 'GIT_'))}
ENV.update(HOME=str(home), XDG_CONFIG_HOME=str(cfg), PCTL_STANDALONE='1')

def run(*args, env=None, ok=True, stdin=None):
    argv = [B, '--state', str(state), '--tmux', T, *map(str, args)]
    q = suite_harness.run_in_session(argv, env or ENV, input=stdin) or subprocess.run(argv, text=True, capture_output=True, timeout=60, env=env or ENV, input=stdin)
    assert (q.returncode == 0) == ok, (args, q.returncode, q.stderr)
    return q.stdout
def until(fn, seconds=30):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if fn(): return True
        time.sleep(0.2)
    return fn()
sizes = {}; results = []
def measure(label, text): sizes[label] = len(text.encode()); return text
def case(name, fn):
    t = time.monotonic(); fn(); results.append({'test': name, 'passed': True, 'seconds': round(time.monotonic() - t, 3)}); print('PASS', name, flush=True)

try:
    run('project', 'add', '--name', 'demo', '--root', root / 'proj')
    run('project', 'add', '--name', 'other', '--root', root / 'proj')
    names = [f'w{i:02d}' for i in range(18)] + ['demo-main']
    for n in names:
        d = root / 'proj' / n; d.mkdir(exist_ok=True)
        run('session', 'add', '--name', n, '--cwd', d, '--project', 'demo', '--', bindir / 'claude')
    d = root / 'proj' / 'o-main'; d.mkdir(exist_ok=True)
    run('session', 'add', '--name', 'o-main', '--cwd', d, '--project', 'other', '--', bindir / 'claude')
    assert until(lambda: all('ready in' in run('session', 'read', n, '--lines', 100) for n in names + ['o-main']))
    s = json.loads(run('session', 'get', 'w00')); me = {**ENV, 'PCTL_AGENT_ID': s['agent_id'], 'PCTL_RUN_ID': s['run_id']}
    registrations = {}
    for i in range(10):
        f = root / 'proj' / 'w00' / f'doc{i}.md'; f.write_text(f'# Document {i}\n\nrelease notes {i}\n')
        out = run('show', f, '--title', f'Release notes {i}', env=me)
        doc = json.loads(out)
        assert doc['agents'] == [s['agent_id']], doc
        origin = '"agents":' + json.dumps(doc['agents'], separators=(',', ':'))
        assert 1 + len(origin.encode()) == ORIGIN_BYTES and origin in out, out
        registrations[doc['id']] = doc['agents']
        if i == 0: measure('agent: show <file>', out)
    agent = lambda label, *args, **kw: measure('agent: ' + label, run(*args, env=me, **kw))
    person = lambda label, *args: measure('person: ' + label, run(*args))

    listed = agent('session list', 'session', 'list')
    agent('session list --project demo', 'session', 'list', '--project', 'demo')
    agent('session list --status idle', 'session', 'list', '--status', 'idle')
    agent('session get', 'session', 'get', 'w01')
    agent('session whoami', 'session', 'whoami')
    read = agent('session read', 'session', 'read', 'w01')
    agent('session read --lines 40', 'session', 'read', 'w01', '--lines', 40)
    agent('msg', 'msg', 'w01', 'please run the release checklist')
    agent('session wait', 'session', 'wait', 'w01', '--timeout-ms', 8000)
    agent('session prompt', 'session', 'prompt', 'w02', 'hello')
    found = agent('find', 'find', 'release', '--project', 'demo')
    agent('find --limit 5', 'find', 'release', '--project', 'demo', '--limit', 5)
    agent('note', 'note', 'checked the release plan with the main', '--project', 'demo')
    agent('recall', 'recall', 'release', '--project', 'demo')
    shown = agent('show --list', 'show', '--list')
    agent('project list', 'project', 'list')
    agent('machine list', 'machine', 'list')
    for c in (['--help'], ['session', '--help'], ['session', 'list', '--help'], ['session', 'add', '--help'], ['msg', '--help'], ['find', '--help'], ['show', '--help']):
        agent('pctl ' + ' '.join(c), *c)
    measure('agent: SKILL.md (shipped)', (ROOT / 'SKILL.md').read_text())
    helplist = agent('pctl help', 'help')
    topics = [l.split()[0] for l in helplist.splitlines() if l.startswith('  ')]
    topic_text = {}
    for t in topics:
        topic_text[t] = agent(f'pctl help {t}', 'help', t)
        CAPS[f'agent: pctl help {t}'] = TOPIC_CAP
    full = person('session list --full', 'session', 'list', '--full')
    plist = person('session list', 'session', 'list')
    pread = person('session read', 'session', 'read', 'w01')
    pfind = person('find', 'find', 'release', '--project', 'demo')
    pshow = person('show --list', 'show', '--list')
    def artifact_origins():
        for documents in (json.loads(pshow), json.loads(run('show', '--list', '--full', env=me)),
                          json.loads((state / 'docs.json').read_text())['docs']):
            assert {d['id']: d['agents'] for d in documents} == registrations
        compact = lambda value: json.dumps(value, separators=(',', ':'), ensure_ascii=False).encode()
        documents = json.loads(pshow)
        without_origins = [{k: v for k, v in d.items() if k != 'agents'} for d in documents]
        assert len(compact(documents)) - len(compact(without_origins)) == 10 * ORIGIN_BYTES
    case('Artifact origins match every registered showing session and add exactly 50 bytes per document', artifact_origins)

    # The hooks: a pointer at start, the thread after a compaction, a nudge after quiet work.
    for i, kind in enumerate(['result', 'decision', 'fact', 'result', 'decision']):
        run('note', f'release step {i}: the suite passed on the build and the tag is ready for the main to check', '--kind', kind, '--project', 'demo', env=me)
    measure('hook: session start', run('hooks', 'run', 'start', env=me, stdin=json.dumps({'source': 'startup'})))
    measure('hook: after compaction', run('hooks', 'run', 'start', env=me, stdin=json.dumps({'source': 'compact'})))
    reg = json.loads((state / 'registry.json').read_text())
    other = next(x for x in reg['agents'] if x['name'] == 'w03')
    for x in reg['runs']:
        if x['agent_id'] == other['id']: x['started_at'] -= 20 * 60
    (state / 'registry.json').write_text(json.dumps(reg))
    transcript = root / 'transcript.jsonl'
    now = time.strftime('%Y-%m-%dT%H:%M:%S.000Z', time.gmtime())
    transcript.write_text(''.join(json.dumps({'timestamp': now, 'message': {'content': [{'type': 'tool_use', 'name': 'Bash'}]}}) + '\n' for _ in range(25)))
    w03 = {**ENV, 'PCTL_AGENT_ID': other['id']}
    measure('hook: nudge', run('hooks', 'run', 'prompt', env=w03, stdin=json.dumps({'transcript_path': str(transcript)})))
    task = root / 'proj' / 'task.md'; task.write_text('Run the release checklist.\n')
    d = root / 'proj' / 'w-task'; d.mkdir(exist_ok=True)
    (bindir / 'echoer').write_text('#!/bin/bash\necho ready\nwhile IFS= read -r l; do echo "got: $l"; done\n'); (bindir / 'echoer').chmod(0o755)
    run('session', 'add', '--name', 'w-task', '--cwd', d, '--project', 'demo', '--task', task, '--', bindir / 'echoer', env=me)
    assert until(lambda: 'got: Task:' in run('session', 'read', 'w-task', '--lines', 200))
    first = next(l for l in run('session', 'read', 'w-task', '--lines', 200).splitlines() if l.startswith('got: Task:'))
    measure('agent: first prompt (--task)', first.removeprefix('got: '))

    d = root / 'proj' / 'w-mem'; d.mkdir(exist_ok=True)
    agent('session add --memory', 'session', 'add', '--name', 'w-mem', '--cwd', d, '--project', 'demo', '--memory', 'release checklist', '--', bindir / 'claude')
    d = root / 'proj' / 'w-auto'; d.mkdir(exist_ok=True)
    argv = [B, '--state', str(state), '--tmux', T, 'session', 'add', '--name', 'w-auto', '--cwd', str(d), '--project', 'demo', '--host', 'auto', '--', str(bindir / 'claude')]
    q = suite_harness.run_in_session(argv, me)
    assert q.returncode == 0 and q.stderr.startswith('placed on '), q.stderr
    measure('agent: session add --host auto (its placement line)', q.stderr)
    def under_the_caps():
        if a.table:
            w = max(map(len, sizes))
            for k, v in sizes.items(): print(f'{k:{w}}  {v:6d}  cap {CAPS.get(k, "-")}')
            return
        over = {k: (v, CAPS[k]) for k, v in sizes.items() if k in CAPS and v > CAPS[k]}
        assert not over, 'over the context budget (bytes, cap): ' + json.dumps(over)
        missing = [k for k in sizes if k not in CAPS]
        assert not missing, f'no cap for {missing}'
    case('every command an agent calls stays under its byte cap', under_the_caps)

    def help_topics():
        import re
        assert sorted(topics) == sorted(TOPIC_COMMANDS), (topics, 'every topic needs its commands in TOPIC_COMMANDS')
        files = sorted(f.stem for f in (ROOT / 'help').glob('*.md'))
        assert files == sorted(topics), ('a file in help/ that `pctl help` does not list', files, topics)
        core = (ROOT / 'SKILL.md').read_text()
        assert all(t in core for t in topics), 'the skill core names every topic'
        for t in topics:
            helps = run('--help') + ''.join(run(*c.split(), '--help') for c in TOPIC_COMMANDS[t])
            flags = set(re.findall(r'(?<![\w-])(--[a-z][a-z-]+)', topic_text[t])) - BEFORE_THE_PARSER
            missing = sorted(f for f in flags if f not in helps)
            assert not missing, f'topic {t} names flags no --help of {TOPIC_COMMANDS[t]} shows: {missing}'
    case('help topics: every topic is listed, in the skill core, within its cap, and names only flags that exist', help_topics)

    def agent_door():
        rows = json.loads(listed)
        assert len(rows) == 20 and all(set(r) == {'name', 'project', 'harness', 'status'} for r in rows), rows[0]
        assert len(read.splitlines()) == 20, 'an agent reads the last 20 lines by default'
        assert len(json.loads(found)) == 8, 'an agent gets 8 hits by default'
        docs = json.loads(shown)
        assert len(docs) == 10 and all(set(d) <= {'id', 'path', 'title', 'kind', 'new'} for d in docs), docs[0]
        assert len(json.loads(run('find', 'release', '--project', 'demo', '--limit', 20, env=me))) == 20, '--limit asks for more'
        assert len(run('session', 'read', 'w01', '--lines', 40, env=me).splitlines()) == 40, '--lines asks for more'
        everything = json.loads(run('session', 'list', '--full', env=me))
        assert 'agent_id' in everything[0] and 'cwd' in everything[0], '--full gives every field'
        assert 'run' in json.loads(run('show', '--list', '--full', env=me))[0], 'show --list --full gives every field'
    case('agent door: the lean forms are what they say, and --full, --lines and --limit give more', agent_door)

    def person_door():
        rows = json.loads(plist)
        assert len(rows) == 20 and {'name', 'project', 'cwd', 'harness', 'conversation', 'process', 'status', 'run_id'} <= set(rows[0]), rows[0]
        assert len(pread.splitlines()) == 40, 'a person reads 40 lines by default'
        assert len(json.loads(pfind)) == 20, 'a person gets 20 hits by default'
        assert 'run' in json.loads(pshow)[0], 'a person gets every field of a document'
        assert json.loads(full)[0].keys() >= json.loads(plist)[0].keys()
    case('person door: without PCTL_AGENT_ID the output is as before', person_door)

    def seam():
        # The lean list names the sessions the full list (and so the app) shows, in the same order.
        assert [r['name'] for r in json.loads(listed)] == [r['name'] for r in json.loads(full)]
        assert [r['status'] for r in json.loads(listed)] == [r['status'] for r in json.loads(full)]
        assert [d['id'] for d in json.loads(shown)] == [d['id'] for d in json.loads(run('show', '--list', '--full', env=me))]
    case('seam: an agent\'s lean list names the same sessions and documents, in the same order, as the full one', seam)
finally:
    stop_tmux(T, state / 'tmux.sock', capture_output=True)
    pathlib.Path(a.report).parent.mkdir(parents=True, exist_ok=True)
    pathlib.Path(a.report).write_text(json.dumps({'suite': 'context_budget', 'sizes': sizes, 'results': results}, indent=1))
